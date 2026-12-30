//! Linux 原生 Bubblewrap（`bwrap`）OS 级进程沙箱实现（100% 安全 Rust，零 `unsafe`）。
//!
//! # 参考 `openai/codex`（`codex-rs/linux-sandbox`）的设计取舍
//! - **整根只读 + 工作区可写 + 敏感子路径只读叠加**：先用 `--ro-bind / /` 锁死整个宿主
//!   文件系统，再用 `--bind <ws> <ws>` 放开工作区写入，随后对工作区内部的 `.git` 等敏感
//!   目录叠加 `--ro-bind`，防止子进程在可写工作区内篡改 Git hooks 或配置；
//! - **彻底的命名空间隔离**：默认开启 PID 隔离（`--unshare-pid` + `--proc /proc`）、
//!   父进程随葬（`--die-with-parent`）、新会话（`--new-session`），且在 `allow_network == false`
//!   时通过 `--unshare-net` 创建孤立空网络命名空间，从内核层切断一切外连；
//! - **为什么不直接使用 `CommandExt::pre_exec` 调 Landlock/Seccomp**：后者不仅引入 `unsafe`，
//!   还要求严格 async-signal-safe，且 Landlock 无法在已授权可写目录内对 `.git` 单独“挖洞只读”。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{
    CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProcessIoOptions, SandboxError,
};
use tokio_util::sync::CancellationToken;

use crate::env::{SandboxEnvPolicy, canonicalize_or_parent, default_denied_read_paths};
use crate::path_guard::WorkspacePathGuard;

/// 显式覆盖 Linux `bwrap` / `medal-bwrap` 二进制路径的环境变量名。
pub const BWRAP_PATH_ENV: &str = "MEDAL_BWRAP_PATH";

/// 由 `medal` 安装脚本或 `medal sandbox install` 托管的静态 Bubblewrap 文件名。
pub const MANAGED_BWRAP_FILENAME: &str = "medal-bwrap";

/// 解析到的 Linux Bubblewrap 可执行文件来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BwrapSource {
    /// 通过 `MEDAL_BWRAP_PATH` 环境变量显式指定。
    EnvOverride,
    /// 系统标准路径（`/usr/bin/bwrap` 或 `/bin/bwrap`）。
    System,
    /// 在 `PATH` 中发现的绝对目录二进制。
    Path,
    /// 与当前 `medal` 可执行文件同目录的托管静态二进制（`medal-bwrap` / `bwrap`）。
    BundledSibling,
    /// 用户状态目录 `<medal_home>/bin/medal-bwrap` 下的托管二进制。
    ManagedHome,
}

impl BwrapSource {
    /// 返回简短的人类可读来源标识。
    pub const fn label(self) -> &'static str {
        match self {
            Self::EnvOverride => "env:MEDAL_BWRAP_PATH",
            Self::System => "system",
            Self::Path => "PATH",
            Self::BundledSibling => "bundled sibling",
            Self::ManagedHome => "managed ~/.medal/bin",
        }
    }
}

/// 探测到的 Bubblewrap 可执行文件位置及其来源分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBwrap {
    /// 可执行文件完整路径。
    pub path: PathBuf,
    /// 解析命中的来源位置。
    pub source: BwrapSource,
}

/// 对已解析 Bubblewrap 二进制执行运行态自检后的健康状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BwrapHealth {
    /// 沙箱后端可正常创建挂载/PID/网络命名空间。
    Ready {
        /// 被检测的二进制信息。
        resolved: ResolvedBwrap,
        /// `bwrap --version` 输出（若可用）。
        version: Option<String>,
    },
    /// 二进制可执行，但内核限制了非特权 user namespace（例如 Ubuntu `AppArmor` 限制）。
    UsernsRestricted {
        /// 被检测的二进制信息。
        resolved: ResolvedBwrap,
        /// 沙箱探测子进程返回的错误输出。
        stderr: String,
        /// 内核 `apparmor_restrict_unprivileged_userns` 是否开启（为 `1`）。
        apparmor_restricted: bool,
    },
    /// 沙箱二进制执行失败或不支持当前平台。
    ExecutionFailed {
        /// 被检测的二进制信息。
        resolved: ResolvedBwrap,
        /// 失败原因详情。
        detail: String,
    },
}

/// 返回指定 `medal_home` 下托管静态 `medal-bwrap` 的默认安装路径。
pub fn managed_bwrap_path(medal_home: &Path) -> PathBuf {
    medal_home.join("bin").join(MANAGED_BWRAP_FILENAME)
}

/// [`BubblewrapSandbox`] 的策略配置。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct BubblewrapConfig {
    /// `bwrap` 可执行文件路径（默认 `"bwrap"`，由 `PATH` 解析或手动指定绝对路径）。
    pub bwrap_path: PathBuf,
    /// 除工作区外额外开放挂载为可写的宿主机目录（默认包含 `/tmp` 等系统临时目录）。
    pub extra_writable_paths: Vec<PathBuf>,
    /// 工作区外允许工具只读访问的额外根目录（如会话工具截断输出落盘目录 `spill_dir`）。
    pub extra_read_only_paths: Vec<PathBuf>,
    /// 工作区内部重新以只读覆盖的敏感子路径（默认保护 `.git`）。
    pub protected_read_only_subpaths: Vec<PathBuf>,
    /// 拒绝子进程读取的宿主机敏感路径（目录通过 `--tmpfs` 遮蔽，文件通过 `--ro-bind /dev/null` 遮蔽）。
    pub denied_read_paths: Vec<PathBuf>,
    /// 是否自动附加默认敏感凭据目录遮蔽清单（默认 `true`）。
    pub deny_default_secret_reads: bool,
    /// 子进程环境变量脱敏策略（默认移除常见 API Key 与凭据环境变量）。
    pub env_policy: SandboxEnvPolicy,
    /// 是否隔离 PID 命名空间并挂载独立 `/proc`。
    pub unshare_pid: bool,
    /// 是否随父进程退出自动销毁沙箱子进程树。
    pub die_with_parent: bool,
    /// 是否创建独立终端会话（隔离 TIOCSTI 等终端控制注入）。
    pub new_session: bool,
    /// 若设置为 `Some(bool)`，将强制覆盖单次命令请求的网络开关。
    pub allow_network_override: Option<bool>,
}

impl Default for BubblewrapConfig {
    fn default() -> Self {
        let mut paths = vec![PathBuf::from("/tmp")];
        let env_tmp = std::env::temp_dir();
        if let Ok(canon) = std::fs::canonicalize(&env_tmp) {
            if !paths.contains(&canon) {
                paths.push(canon);
            }
        } else if !paths.contains(&env_tmp) {
            paths.push(env_tmp);
        }
        Self {
            bwrap_path: PathBuf::from("bwrap"),
            extra_writable_paths: paths,
            extra_read_only_paths: Vec::new(),
            protected_read_only_subpaths: vec![PathBuf::from(".git")],
            denied_read_paths: Vec::new(),
            deny_default_secret_reads: true,
            env_policy: SandboxEnvPolicy::default(),
            unshare_pid: true,
            die_with_parent: true,
            new_session: true,
            allow_network_override: None,
        }
    }
}

/// 基于 Linux Bubblewrap（`bwrap`）的进程隔离沙箱（非 Linux 平台调用 `exec` 将返回 `Unsupported`）。
#[derive(Debug, Clone)]
pub struct BubblewrapSandbox {
    guard: WorkspacePathGuard,
    config: BubblewrapConfig,
}

impl BubblewrapSandbox {
    /// 构造绑定到指定工作区与配置的 [`BubblewrapSandbox`]。
    pub fn new(
        workspace_root: impl AsRef<Path>,
        mut config: BubblewrapConfig,
    ) -> Result<Self, SandboxError> {
        let guard = WorkspacePathGuard::new(workspace_root)?
            .with_read_only_roots(config.extra_read_only_paths.clone());
        config.extra_writable_paths = config
            .extra_writable_paths
            .into_iter()
            .map(|p| canonicalize_or_parent(&p))
            .collect();
        config.protected_read_only_subpaths = config
            .protected_read_only_subpaths
            .into_iter()
            .map(|p| {
                let joined = if p.is_absolute() {
                    p
                } else {
                    guard.canonical_root().join(p)
                };
                canonicalize_or_parent(&joined)
            })
            .collect();
        // 额外只读根目录（如位于 `/tmp` 下的 spill_dir）同步叠加 `--ro-bind`，
        // 覆盖 `extra_writable_paths` 中的父级临时目录写权限。
        for ro_root in guard.extra_read_only_roots() {
            if !config.protected_read_only_subpaths.contains(ro_root) {
                config.protected_read_only_subpaths.push(ro_root.clone());
            }
        }
        let canon_ws = guard.canonical_root();
        let mut denied_reads = Vec::new();
        let extra_denied = std::mem::take(&mut config.denied_read_paths);
        let default_denied = if config.deny_default_secret_reads {
            default_denied_read_paths(canon_ws)
        } else {
            Vec::new()
        };
        for raw in default_denied.into_iter().chain(extra_denied) {
            let resolved = canonicalize_or_parent(&raw);
            if resolved.starts_with(canon_ws) || canon_ws.starts_with(&resolved) {
                continue;
            }
            if !denied_reads.contains(&resolved) {
                denied_reads.push(resolved);
            }
        }
        config.denied_read_paths = denied_reads;
        Ok(Self { guard, config })
    }

    /// 返回绑定到当前沙箱的配置只读引用。
    pub const fn config(&self) -> &BubblewrapConfig {
        &self.config
    }
}

/// 按固定优先级解析 Linux `bwrap` / `medal-bwrap` 可执行文件及来源。
///
/// 优先级顺序：
/// 1. `MEDAL_BWRAP_PATH`（若已设置且非空，必须指向可执行文件，否则立即报错不回退）；
/// 2. 系统路径 `/usr/bin/bwrap`、`/bin/bwrap`（在 Ubuntu 24.04+ `AppArmor` 下优先命中系统受信任白名单）；
/// 3. `PATH` 中绝对目录内的 `bwrap`；
/// 4. 与当前 `medal` 可执行文件同目录下的 `medal-bwrap` / `bwrap`；
/// 5. `~/.medal/bin/` 下的 `medal-bwrap` / `bwrap`；
/// 6. `PATH` 中绝对目录内的 `medal-bwrap`。
pub fn resolve_bwrap_binary() -> Result<Option<ResolvedBwrap>, SandboxError> {
    let env_override = std::env::var_os(BWRAP_PATH_ENV)
        .filter(|val| !val.is_empty())
        .map(PathBuf::from);
    let path_dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|raw| std::env::split_paths(&raw).collect())
        .unwrap_or_default();

    let mut sibling_dirs = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent().filter(|p| p.is_absolute()) {
            sibling_dirs.push(dir.to_path_buf());
        }
        if let Ok(canon) = std::fs::canonicalize(&exe)
            && let Some(dir) = canon.parent().filter(|p| p.is_absolute())
            && !sibling_dirs.iter().any(|existing| existing == dir)
        {
            sibling_dirs.push(dir.to_path_buf());
        }
    }

    let managed_home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .filter(|h| h.is_absolute())
        .map(|h| h.join(".medal"));

    resolve_bwrap_binary_from(
        env_override.as_deref(),
        &[Path::new("/usr/bin/bwrap"), Path::new("/bin/bwrap")],
        &path_dirs,
        &sibling_dirs,
        managed_home.as_deref(),
    )
}

/// 在常见系统路径、`PATH`、同级目录与 `~/.medal/bin` 中探测 `bwrap` / `medal-bwrap` 可执行文件。
pub fn find_bwrap_binary() -> Option<PathBuf> {
    resolve_bwrap_binary()
        .ok()
        .flatten()
        .map(|resolved| resolved.path)
}

fn resolve_bwrap_binary_from(
    env_override: Option<&Path>,
    system_candidates: &[&Path],
    path_dirs: &[PathBuf],
    sibling_dirs: &[PathBuf],
    managed_home: Option<&Path>,
) -> Result<Option<ResolvedBwrap>, SandboxError> {
    if let Some(override_path) = env_override
        && !override_path.as_os_str().is_empty()
    {
        if is_executable_file(override_path) {
            return Ok(Some(ResolvedBwrap {
                path: override_path.to_path_buf(),
                source: BwrapSource::EnvOverride,
            }));
        }
        return Err(SandboxError::Unsupported {
            message: format!(
                "{BWRAP_PATH_ENV}='{}' does not point to an executable file",
                override_path.display()
            ),
        });
    }

    for candidate in system_candidates {
        if candidate.is_absolute() && is_executable_file(candidate) {
            return Ok(Some(ResolvedBwrap {
                path: candidate.to_path_buf(),
                source: BwrapSource::System,
            }));
        }
    }

    if let Some(found) = search_dirs_for_names(path_dirs, &["bwrap"]) {
        return Ok(Some(ResolvedBwrap {
            path: found,
            source: BwrapSource::Path,
        }));
    }

    if let Some(found) = search_dirs_for_names(sibling_dirs, &[MANAGED_BWRAP_FILENAME, "bwrap"]) {
        return Ok(Some(ResolvedBwrap {
            path: found,
            source: BwrapSource::BundledSibling,
        }));
    }

    if let Some(home) = managed_home.filter(|h| h.is_absolute()) {
        let managed_dir = [home.join("bin")];
        if let Some(found) = search_dirs_for_names(&managed_dir, &[MANAGED_BWRAP_FILENAME, "bwrap"])
        {
            return Ok(Some(ResolvedBwrap {
                path: found,
                source: BwrapSource::ManagedHome,
            }));
        }
    }

    if let Some(found) = search_dirs_for_names(path_dirs, &[MANAGED_BWRAP_FILENAME]) {
        return Ok(Some(ResolvedBwrap {
            path: found,
            source: BwrapSource::Path,
        }));
    }

    Ok(None)
}

fn search_dirs_for_names(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    for name in names {
        for dir in dirs {
            if !dir.is_absolute() {
                continue;
            }
            let full = dir.join(name);
            if is_executable_file(&full) {
                return Some(full);
            }
        }
    }
    None
}

fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111 != 0))
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// 探测已解析的 Bubblewrap 二进制版本与命名空间运行健康状态。
pub fn probe_bwrap_health(resolved: &ResolvedBwrap) -> BwrapHealth {
    #[cfg(target_os = "linux")]
    {
        let version = std::process::Command::new(&resolved.path)
            .arg("--version")
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| {
                let txt = String::from_utf8_lossy(&out.stdout);
                txt.lines()
                    .map(str::trim)
                    .find(|line| !line.is_empty())
                    .map(str::to_owned)
            });

        let apparmor_restricted =
            std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
                .is_ok_and(|raw| raw.trim() == "1");

        let mut cmd = std::process::Command::new(&resolved.path);
        cmd.args([
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--unshare-pid",
            "--proc",
            "/proc",
            "--die-with-parent",
            "--new-session",
            "--",
            "/bin/sh",
            "-c",
            "true",
        ]);
        match cmd.output() {
            Ok(out) => classify_bwrap_probe_output(
                resolved,
                version,
                out.status.success(),
                &String::from_utf8_lossy(&out.stderr),
                apparmor_restricted,
            ),
            Err(err) => BwrapHealth::ExecutionFailed {
                resolved: resolved.clone(),
                detail: format!("failed to invoke '{}': {err}", resolved.path.display()),
            },
        }
    }

    #[cfg(not(target_os = "linux"))]
    {
        BwrapHealth::ExecutionFailed {
            resolved: resolved.clone(),
            detail: format!(
                "Bubblewrap is only supported on Linux (current OS: {})",
                std::env::consts::OS
            ),
        }
    }
}

#[cfg(any(target_os = "linux", test))]
fn classify_bwrap_probe_output(
    resolved: &ResolvedBwrap,
    version: Option<String>,
    success: bool,
    stderr: &str,
    apparmor_restricted: bool,
) -> BwrapHealth {
    if success {
        return BwrapHealth::Ready {
            resolved: resolved.clone(),
            version,
        };
    }

    let trimmed = stderr.trim();
    let lower = trimmed.to_ascii_lowercase();
    let looks_like_userns = lower.contains("user namespace")
        || lower.contains("userns")
        || lower.contains("namespace")
        || lower.contains("uid map")
        || lower.contains("setgroups")
        || lower.contains("operation not permitted")
        || lower.contains("permission denied")
        || lower.contains("eperm")
        || lower.contains("eacces")
        || (apparmor_restricted && trimmed.is_empty());

    if looks_like_userns {
        return BwrapHealth::UsernsRestricted {
            resolved: resolved.clone(),
            stderr: if trimmed.is_empty() {
                "failed to create unprivileged user namespace".to_owned()
            } else {
                trimmed.to_owned()
            },
            apparmor_restricted,
        };
    }

    BwrapHealth::ExecutionFailed {
        resolved: resolved.clone(),
        detail: if trimmed.is_empty() {
            "sandbox probe exited with non-zero status".to_owned()
        } else {
            trimmed.to_owned()
        },
    }
}

/// 纯函数：按安全分层顺序构造传给 `bwrap` 的 CLI 参数列表。
///
/// 设计意图：挂载顺序即安全契约——必须先整根 `--ro-bind / /`，再 `--bind` 工作区，
/// 最后对 `.git` 等敏感子目录叠加 `--ro-bind`，使内层只读保护覆盖外层工作区写权限。
pub fn build_bwrap_args(
    workspace_root: &Path,
    cwd: &Path,
    extra_writable: &[PathBuf],
    protected_read_only: &[PathBuf],
    config: &BubblewrapConfig,
    spec: &CommandSpec,
    allow_network: bool,
) -> Vec<OsString> {
    build_bwrap_args_with_hardening(
        workspace_root,
        cwd,
        extra_writable,
        protected_read_only,
        &[],
        &[],
        &[],
        config,
        spec,
        allow_network,
    )
}

/// 纯函数：在 [`build_bwrap_args`] 基础上叠加敏感目录 `--tmpfs` 遮蔽、敏感文件 `/dev/null` 遮蔽与 `--unsetenv` 脱敏。
#[allow(clippy::too_many_arguments)]
pub fn build_bwrap_args_with_hardening(
    workspace_root: &Path,
    cwd: &Path,
    extra_writable: &[PathBuf],
    protected_read_only: &[PathBuf],
    denied_read_dirs: &[PathBuf],
    denied_read_files: &[PathBuf],
    unset_env_keys: &[String],
    config: &BubblewrapConfig,
    spec: &CommandSpec,
    allow_network: bool,
) -> Vec<OsString> {
    let mut args = Vec::with_capacity(
        32 + spec.args.len()
            + spec.env.len() * 3
            + denied_read_dirs.len() * 2
            + denied_read_files.len() * 3
            + unset_env_keys.len() * 2,
    );

    args.extend([
        OsString::from("--ro-bind"),
        OsString::from("/"),
        OsString::from("/"),
        OsString::from("--dev"),
        OsString::from("/dev"),
    ]);

    if config.unshare_pid {
        args.extend([
            OsString::from("--unshare-pid"),
            OsString::from("--proc"),
            OsString::from("/proc"),
        ]);
    }
    if !allow_network {
        args.push(OsString::from("--unshare-net"));
    }
    if config.die_with_parent {
        args.push(OsString::from("--die-with-parent"));
    }
    if config.new_session {
        args.push(OsString::from("--new-session"));
    }

    args.extend([
        OsString::from("--bind"),
        workspace_root.as_os_str().to_os_string(),
        workspace_root.as_os_str().to_os_string(),
    ]);

    for path in extra_writable {
        let os = path.as_os_str().to_os_string();
        args.extend([OsString::from("--bind"), os.clone(), os]);
    }

    for ro_path in protected_read_only {
        let os = ro_path.as_os_str().to_os_string();
        args.extend([OsString::from("--ro-bind"), os.clone(), os]);
    }

    // 敏感凭据遮蔽放在所有读写/只读挂载之后，确保即便紧邻缓存目录也绝对不可读。
    for dir in denied_read_dirs {
        args.extend([OsString::from("--tmpfs"), dir.as_os_str().to_os_string()]);
    }
    for file in denied_read_files {
        args.extend([
            OsString::from("--ro-bind"),
            OsString::from("/dev/null"),
            file.as_os_str().to_os_string(),
        ]);
    }

    args.extend([OsString::from("--chdir"), cwd.as_os_str().to_os_string()]);

    for key in unset_env_keys {
        args.extend([OsString::from("--unsetenv"), OsString::from(key)]);
    }

    for (k, v) in &spec.env {
        args.extend([
            OsString::from("--setenv"),
            OsString::from(k),
            OsString::from(v),
        ]);
    }

    args.push(OsString::from("--"));
    args.push(OsString::from(&spec.program));
    for arg in &spec.args {
        args.push(OsString::from(arg));
    }

    args
}

#[async_trait]
impl ExecutionSandbox for BubblewrapSandbox {
    fn validate_path(&self, path: &Path, access: PathAccess) -> Result<PathBuf, SandboxError> {
        self.guard.validate(path, access)
    }

    #[cfg(target_os = "linux")]
    async fn exec(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        let cmd = self.build_bwrap_command(&spec)?;
        crate::process::run_command(cmd, spec.timeout, cancel).await
    }

    #[cfg(target_os = "linux")]
    async fn exec_streaming(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
        on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        let cmd = self.build_bwrap_command(&spec)?;
        crate::process::run_command_streaming(cmd, spec.timeout, cancel, Some(on_chunk)).await
    }

    #[cfg(target_os = "linux")]
    async fn exec_with_io(
        &self,
        mut spec: CommandSpec,
        io: ProcessIoOptions,
        cancel: CancellationToken,
        on_chunk: Option<Arc<dyn Fn(bool, &str) + Send + Sync>>,
    ) -> Result<CommandOutput, SandboxError> {
        if io.use_pty
            && let Some((pty_prog, pty_args)) =
                crate::process::wrap_command_in_pty(&spec.program, &spec.args)
        {
            spec.program = pty_prog;
            spec.args = pty_args;
        }
        let cmd = self.build_bwrap_command(&spec)?;
        crate::process::run_command_with_io(cmd, io, spec.timeout, cancel, on_chunk).await
    }

    #[cfg(not(target_os = "linux"))]
    async fn exec(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        Err(SandboxError::Unsupported {
            message: "BubblewrapSandbox is only supported on Linux".to_owned(),
        })
    }

    #[cfg(not(target_os = "linux"))]
    async fn exec_streaming(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
        _on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        Err(SandboxError::Unsupported {
            message: "BubblewrapSandbox is only supported on Linux".to_owned(),
        })
    }

    #[cfg(not(target_os = "linux"))]
    async fn exec_with_io(
        &self,
        _spec: CommandSpec,
        _io: ProcessIoOptions,
        _cancel: CancellationToken,
        _on_chunk: Option<Arc<dyn Fn(bool, &str) + Send + Sync>>,
    ) -> Result<CommandOutput, SandboxError> {
        Err(SandboxError::Unsupported {
            message: "BubblewrapSandbox is only supported on Linux".to_owned(),
        })
    }
}

#[cfg(target_os = "linux")]
impl BubblewrapSandbox {
    fn build_bwrap_command(
        &self,
        spec: &CommandSpec,
    ) -> Result<tokio::process::Command, SandboxError> {
        let safe_cwd = self.guard.validate(&spec.cwd, PathAccess::Read)?;
        let allow_network = self
            .config
            .allow_network_override
            .unwrap_or(spec.allow_network);

        // bwrap 要求传入的 --bind / --ro-bind 源路径在宿主机真实存在，预先过滤缺失条目避免误失败
        let existing_extra: Vec<PathBuf> = self
            .config
            .extra_writable_paths
            .iter()
            .filter(|p| p.exists())
            .cloned()
            .collect();
        let mut existing_protected: Vec<PathBuf> = self
            .config
            .protected_read_only_subpaths
            .iter()
            .filter(|p| p.exists())
            .cloned()
            .collect();
        // Fail-Closed：若配置了 `.git/hooks` 或 `.git/config` 保护（allow_git_write=true），但宿主机 `.git`
        // 目录中缺少对应挂载点（或为悬空软链接），回退保护整个 `.git` 防止绕过。
        let git_dir = self.guard.canonical_root().join(".git");
        if git_dir.is_dir() {
            let missing_git_guard = self
                .config
                .protected_read_only_subpaths
                .iter()
                .filter(|p| p.starts_with(&git_dir) && *p != &git_dir)
                .any(|p| !p.exists());
            if missing_git_guard && !existing_protected.contains(&git_dir) {
                existing_protected.push(git_dir);
            }
        }
        let mut denied_dirs = Vec::new();
        let mut denied_files = Vec::new();
        for path in &self.config.denied_read_paths {
            if let Ok(meta) = std::fs::metadata(path) {
                if meta.is_dir() {
                    denied_dirs.push(path.clone());
                } else if meta.is_file() {
                    denied_files.push(path.clone());
                }
            }
        }
        let unset_env_keys = crate::env::collect_current_scrubbed_env_keys_for_network(
            &self.config.env_policy,
            &spec.env,
            allow_network,
        );

        let args = build_bwrap_args_with_hardening(
            self.guard.canonical_root(),
            &safe_cwd,
            &existing_extra,
            &existing_protected,
            &denied_dirs,
            &denied_files,
            &unset_env_keys,
            &self.config,
            spec,
            allow_network,
        );

        let mut cmd = tokio::process::Command::new(&self.config.bwrap_path);
        cmd.args(&args);
        for key in &unset_env_keys {
            cmd.env_remove(key);
        }
        Ok(cmd)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use tempfile::tempdir;

    use super::*;

    fn find_subsequence(haystack: &[String], needle: &[&str]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|w| w.iter().map(String::as_str).eq(needle.iter().copied()))
    }

    #[test]
    fn builds_bwrap_args_with_strict_mount_layering_and_network_isolation() {
        let ws = Path::new("/workspace/repo");
        let cwd = Path::new("/workspace/repo/src");
        let extra = vec![PathBuf::from("/tmp")];
        let protected = vec![PathBuf::from("/workspace/repo/.git")];
        let mut env = BTreeMap::new();
        env.insert("FOO".to_owned(), "bar".to_owned());

        let spec = CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), "cargo test".to_owned()],
            cwd: cwd.to_path_buf(),
            env,
            timeout: Duration::from_secs(30),
            allow_network: false,
        };
        let cfg = BubblewrapConfig::default();

        let no_net: Vec<String> = build_bwrap_args(ws, cwd, &extra, &protected, &cfg, &spec, false)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();

        let ro_root_pos = find_subsequence(&no_net, &["--ro-bind", "/", "/"]).unwrap();
        let bind_ws_pos =
            find_subsequence(&no_net, &["--bind", "/workspace/repo", "/workspace/repo"]).unwrap();
        let ro_git_pos = find_subsequence(
            &no_net,
            &["--ro-bind", "/workspace/repo/.git", "/workspace/repo/.git"],
        )
        .unwrap();

        assert!(ro_root_pos < bind_ws_pos);
        assert!(bind_ws_pos < ro_git_pos);
        assert!(no_net.contains(&"--unshare-net".to_owned()));
        assert!(no_net.contains(&"--unshare-pid".to_owned()));
        assert!(no_net.contains(&"--proc".to_owned()));
        assert!(no_net.contains(&"--die-with-parent".to_owned()));
        assert!(no_net.contains(&"--new-session".to_owned()));
        assert!(find_subsequence(&no_net, &["--chdir", "/workspace/repo/src"]).is_some());
        assert!(find_subsequence(&no_net, &["--setenv", "FOO", "bar"]).is_some());
        assert!(find_subsequence(&no_net, &["--", "/bin/sh", "-c", "cargo test"]).is_some());

        let with_net: Vec<String> =
            build_bwrap_args(ws, cwd, &extra, &protected, &cfg, &spec, true)
                .into_iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect();
        assert!(!with_net.contains(&"--unshare-net".to_owned()));
    }

    #[test]
    fn extra_read_only_paths_are_mounted_ro_after_writable_tmp() {
        let ws = tempdir().unwrap();
        let spill = tempdir().unwrap();
        let canon_spill = std::fs::canonicalize(spill.path()).unwrap();

        let sb = BubblewrapSandbox::new(
            ws.path(),
            BubblewrapConfig {
                extra_read_only_paths: vec![spill.path().to_path_buf()],
                ..BubblewrapConfig::default()
            },
        )
        .unwrap();

        assert!(
            sb.config()
                .protected_read_only_subpaths
                .contains(&canon_spill)
        );
        let spec = CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), "true".to_owned()],
            cwd: sb.guard.canonical_root().to_path_buf(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(5),
            allow_network: false,
        };
        let args: Vec<String> = build_bwrap_args(
            sb.guard.canonical_root(),
            sb.guard.canonical_root(),
            &sb.config().extra_writable_paths,
            &sb.config().protected_read_only_subpaths,
            sb.config(),
            &spec,
            false,
        )
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

        let spill_str = canon_spill.to_string_lossy().into_owned();
        let ro_spill_pos = find_subsequence(&args, &["--ro-bind", &spill_str, &spill_str]).unwrap();
        let last_rw_bind_pos = args
            .windows(2)
            .enumerate()
            .filter(|(_, w)| w[0] == "--bind")
            .map(|(i, _)| i)
            .max()
            .unwrap();
        assert!(ro_spill_pos > last_rw_bind_pos);
    }

    #[test]
    fn bubblewrap_sandbox_validates_workspace_paths() {
        let ws = tempdir().unwrap();
        let outside = tempdir().unwrap();
        std::fs::write(outside.path().join("secret.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(outside.path(), ws.path().join("escape")).unwrap();

        let sb = BubblewrapSandbox::new(ws.path(), BubblewrapConfig::default()).unwrap();
        assert!(
            sb.validate_path(Path::new("nested/new.rs"), PathAccess::Write)
                .is_ok()
        );
        assert!(matches!(
            sb.validate_path(Path::new("../escape.txt"), PathAccess::Read),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
        assert!(matches!(
            sb.validate_path(Path::new("escape/secret.txt"), PathAccess::Read),
            Err(SandboxError::PathOutsideWorkspace { .. })
        ));
    }

    #[test]
    fn resolves_bwrap_env_override_and_ignores_relative_dirs() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempdir().unwrap();
        let sys_dir = root.path().join("sys");
        let path_dir = root.path().join("path");
        let override_bin = root.path().join("custom-bwrap");
        std::fs::create_dir_all(&sys_dir).unwrap();
        std::fs::create_dir_all(&path_dir).unwrap();

        let make_exec = |p: &Path| {
            std::fs::write(p, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };

        let sys_bwrap = sys_dir.join("bwrap");
        let path_bwrap = path_dir.join("bwrap");
        make_exec(&sys_bwrap);
        make_exec(&path_bwrap);
        make_exec(&override_bin);

        // 1. Env override beats everything.
        let env_hit = resolve_bwrap_binary_from(
            Some(&override_bin),
            &[&sys_bwrap],
            std::slice::from_ref(&path_dir),
            &[],
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(env_hit.source, BwrapSource::EnvOverride);
        assert_eq!(env_hit.path, override_bin);

        // 2. Invalid env override fails closed without falling back.
        let missing = root.path().join("missing-bwrap");
        assert!(matches!(
            resolve_bwrap_binary_from(
                Some(&missing),
                &[&sys_bwrap],
                std::slice::from_ref(&path_dir),
                &[],
                None,
            ),
            Err(SandboxError::Unsupported { .. })
        ));

        // 3. Non-executable file is skipped/rejected.
        let non_exec = root.path().join("non-exec-bwrap");
        std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            resolve_bwrap_binary_from(Some(&non_exec), &[&sys_bwrap], &[], &[], None),
            Err(SandboxError::Unsupported { .. })
        ));
        let skip_non_exec = resolve_bwrap_binary_from(
            None,
            &[&non_exec],
            std::slice::from_ref(&path_dir),
            &[],
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(skip_non_exec.source, BwrapSource::Path);
        assert_eq!(skip_non_exec.path, path_bwrap);

        // 4. Relative PATH, sibling, and medal_home entries are ignored.
        let rel = resolve_bwrap_binary_from(
            None,
            &[],
            &[PathBuf::from("relative/path")],
            &[PathBuf::from("relative/sibling")],
            Some(Path::new("relative/home")),
        )
        .unwrap();
        assert!(rel.is_none());
    }

    #[test]
    fn resolves_bwrap_fallback_precedence_chain() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempdir().unwrap();
        let sys_dir = root.path().join("sys");
        let path_dir = root.path().join("path");
        let sibling_dir = root.path().join("sibling");
        let home_dir = root.path().join("home");
        let managed_bin = home_dir.join("bin");
        for d in [&sys_dir, &path_dir, &sibling_dir, &managed_bin] {
            std::fs::create_dir_all(d).unwrap();
        }

        let make_exec = |p: &Path| {
            std::fs::write(p, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };

        let sys_bwrap = sys_dir.join("bwrap");
        let path_bwrap = path_dir.join("bwrap");
        let path_managed = path_dir.join(MANAGED_BWRAP_FILENAME);
        let sibling_bwrap = sibling_dir.join("bwrap");
        let sibling_managed = sibling_dir.join(MANAGED_BWRAP_FILENAME);
        let home_managed = managed_bin.join(MANAGED_BWRAP_FILENAME);

        for bin in [
            &path_managed,
            &home_managed,
            &sibling_bwrap,
            &sibling_managed,
            &path_bwrap,
            &sys_bwrap,
        ] {
            make_exec(bin);
        }

        let hit_sys = resolve_bwrap_binary_from(
            None,
            &[&sys_bwrap],
            std::slice::from_ref(&path_dir),
            std::slice::from_ref(&sibling_dir),
            Some(&home_dir),
        )
        .unwrap()
        .unwrap();
        assert_eq!(hit_sys.source, BwrapSource::System);

        let hit_path_bwrap = resolve_bwrap_binary_from(
            None,
            &[],
            std::slice::from_ref(&path_dir),
            std::slice::from_ref(&sibling_dir),
            Some(&home_dir),
        )
        .unwrap()
        .unwrap();
        assert_eq!(hit_path_bwrap.source, BwrapSource::Path);
        assert_eq!(hit_path_bwrap.path, path_bwrap);

        std::fs::remove_file(&path_bwrap).unwrap();
        let hit_sibling = resolve_bwrap_binary_from(
            None,
            &[],
            std::slice::from_ref(&path_dir),
            std::slice::from_ref(&sibling_dir),
            Some(&home_dir),
        )
        .unwrap()
        .unwrap();
        assert_eq!(hit_sibling.source, BwrapSource::BundledSibling);
        assert_eq!(hit_sibling.path, sibling_managed);

        let hit_home = resolve_bwrap_binary_from(
            None,
            &[],
            std::slice::from_ref(&path_dir),
            &[],
            Some(&home_dir),
        )
        .unwrap()
        .unwrap();
        assert_eq!(hit_home.source, BwrapSource::ManagedHome);
        assert_eq!(hit_home.path, home_managed);

        let hit_path_managed =
            resolve_bwrap_binary_from(None, &[], std::slice::from_ref(&path_dir), &[], None)
                .unwrap()
                .unwrap();
        assert_eq!(hit_path_managed.source, BwrapSource::Path);
        assert_eq!(hit_path_managed.path, path_managed);
    }

    #[test]
    fn classifies_bwrap_health_probe_outcomes() {
        let resolved = ResolvedBwrap {
            path: PathBuf::from("/home/user/.medal/bin/medal-bwrap"),
            source: BwrapSource::ManagedHome,
        };

        assert_eq!(
            classify_bwrap_probe_output(
                &resolved,
                Some("bubblewrap 0.11.0".to_owned()),
                true,
                "",
                false,
            ),
            BwrapHealth::Ready {
                resolved: resolved.clone(),
                version: Some("bubblewrap 0.11.0".to_owned()),
            }
        );

        assert_eq!(
            classify_bwrap_probe_output(
                &resolved,
                Some("bubblewrap 0.11.0".to_owned()),
                false,
                "bwrap: setting up uid map: Permission denied\n",
                true,
            ),
            BwrapHealth::UsernsRestricted {
                resolved: resolved.clone(),
                stderr: "bwrap: setting up uid map: Permission denied".to_owned(),
                apparmor_restricted: true,
            }
        );

        assert_eq!(
            classify_bwrap_probe_output(
                &resolved,
                Some("bubblewrap 0.11.0".to_owned()),
                false,
                "bwrap: Creating new namespace failed: Operation not permitted",
                false,
            ),
            BwrapHealth::UsernsRestricted {
                resolved: resolved.clone(),
                stderr: "bwrap: Creating new namespace failed: Operation not permitted".to_owned(),
                apparmor_restricted: false,
            }
        );

        assert_eq!(
            classify_bwrap_probe_output(&resolved, None, false, "Exec format error", true),
            BwrapHealth::ExecutionFailed {
                resolved,
                detail: "Exec format error".to_owned(),
            }
        );
    }

    #[test]
    fn bwrap_hardening_masks_secret_dirs_files_and_unsets_env_after_rw_mounts() {
        let ws = Path::new("/workspace/repo");
        let extra = vec![
            PathBuf::from("/tmp"),
            PathBuf::from("/home/u/.cargo/registry"),
        ];
        let protected = vec![
            PathBuf::from("/workspace/repo/.git/hooks"),
            PathBuf::from("/workspace/repo/.git/config"),
        ];
        let denied_dirs = vec![PathBuf::from("/home/u/.ssh"), PathBuf::from("/home/u/.aws")];
        let denied_files = vec![
            PathBuf::from("/home/u/.medal/auth.json"),
            PathBuf::from("/home/u/.cargo/credentials.toml"),
        ];
        let unset_env = vec![
            "ANTHROPIC_API_KEY".to_owned(),
            "AWS_SECRET_ACCESS_KEY".to_owned(),
        ];
        let mut env = BTreeMap::new();
        env.insert("SAFE_VAR".to_owned(), "1".to_owned());
        let spec = CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), "true".to_owned()],
            cwd: ws.to_path_buf(),
            env,
            timeout: Duration::from_secs(5),
            allow_network: false,
        };
        let cfg = BubblewrapConfig::default();

        let args: Vec<String> = build_bwrap_args_with_hardening(
            ws,
            ws,
            &extra,
            &protected,
            &denied_dirs,
            &denied_files,
            &unset_env,
            &cfg,
            &spec,
            false,
        )
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();

        assert!(args.contains(&"--unshare-net".to_owned()));
        let rw_pos = find_subsequence(
            &args,
            &[
                "--bind",
                "/home/u/.cargo/registry",
                "/home/u/.cargo/registry",
            ],
        )
        .unwrap();
        let ssh_pos = find_subsequence(&args, &["--tmpfs", "/home/u/.ssh"]).unwrap();
        let auth_pos = find_subsequence(
            &args,
            &["--ro-bind", "/dev/null", "/home/u/.medal/auth.json"],
        )
        .unwrap();
        let cargo_cred_pos = find_subsequence(
            &args,
            &["--ro-bind", "/dev/null", "/home/u/.cargo/credentials.toml"],
        )
        .unwrap();
        assert!(ssh_pos > rw_pos);
        assert!(auth_pos > rw_pos);
        assert!(cargo_cred_pos > rw_pos);

        let unset_pos = find_subsequence(&args, &["--unsetenv", "ANTHROPIC_API_KEY"]).unwrap();
        let set_pos = find_subsequence(&args, &["--setenv", "SAFE_VAR", "1"]).unwrap();
        assert!(unset_pos < set_pos);
    }

    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn bubblewrap_exec_returns_unsupported_off_linux() {
        let ws = tempdir().unwrap();
        let sb = BubblewrapSandbox::new(ws.path(), BubblewrapConfig::default()).unwrap();
        let res = sb
            .exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec!["-c".to_owned(), "true".to_owned()],
                    cwd: ws.path().to_path_buf(),
                    env: BTreeMap::new(),
                    timeout: Duration::from_secs(5),
                    allow_network: false,
                },
                CancellationToken::new(),
            )
            .await;
        assert!(matches!(res, Err(SandboxError::Unsupported { .. })));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore = "requires bwrap and unprivileged user namespaces"]
    async fn live_bwrap_blocks_outside_writes_and_protects_git() {
        let ws = tempdir().unwrap();
        let outside = tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".git")).unwrap();

        let mut cfg = BubblewrapConfig {
            extra_writable_paths: vec![],
            ..BubblewrapConfig::default()
        };
        if let Some(bin) = find_bwrap_binary() {
            cfg.bwrap_path = bin;
        }
        let sb = BubblewrapSandbox::new(ws.path(), cfg).unwrap();

        let out = sb
            .exec(
                CommandSpec {
                    program: "/bin/sh".to_owned(),
                    args: vec![
                        "-c".to_owned(),
                        "touch inside.txt && (touch \"$1/blocked.txt\" || touch .git/hook)"
                            .to_owned(),
                        "sh".to_owned(),
                        outside.path().display().to_string(),
                    ],
                    cwd: ws.path().to_path_buf(),
                    env: BTreeMap::new(),
                    timeout: Duration::from_secs(5),
                    allow_network: false,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(ws.path().join("inside.txt").exists(), "{}", out.stderr);
        assert!(!outside.path().join("blocked.txt").exists());
        assert!(!ws.path().join(".git/hook").exists());
        assert_ne!(out.exit_code, Some(0));
    }
}
