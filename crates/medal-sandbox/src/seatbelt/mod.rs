//! macOS 原生 Seatbelt（`/usr/bin/sandbox-exec`）OS 级最小权限安全沙箱实现。
//!
//! 采用 `(deny default)` 最小授权 SBPL 白名单基线：
//! - 仅放行常规开发者工具链必需的 `process-exec`、`process-fork`、`sysctl-read`、
//!   沙箱内进程信号（`(target same-sandbox)`）、受控最小 `mach-lookup` 与受限文件读写；
//! - 默认彻底封堵 `appleevent-send`（`osascript`）、`user-preference-write`（`defaults write`）、
//!   高危 Mach 服务（剪贴板 `com.apple.pasteboard*`、`LaunchServices`、`cfprefsd`）及跨进程信号；
//! - 对 `.git`（含 APFS 大小写不敏感变体 `.GIT`/`HOOKS`/`CONFIG` 与 worktree `.git` 文件）与
//!   敏感凭据路径强制只读/拒读，对非 UTF-8 路径 fail-closed 报错拒绝执行。

mod profile;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(any(target_os = "macos", test))]
use std::sync::OnceLock;

use async_trait::async_trait;
use medal_core::{
    CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProcessIoOptions, SandboxError,
};
use tokio_util::sync::CancellationToken;

use crate::env::{
    PROTECTED_GIT_SUBPATH_RELS, SandboxEnvPolicy, canonicalize_or_parent,
    default_denied_read_paths, default_protected_workspace_subpaths, expand_allow_read_paths,
    expand_host_socket_paths, expand_protected_path, is_symlink, resolve_git_worktree_info,
};
#[cfg(any(target_os = "macos", test))]
use crate::env::{normalize_extra_writable_path, protected_git_subpaths};
use crate::path_guard::WorkspacePathGuard;
use crate::process::ResourceLimits;

use profile::ensure_utf8_path;

pub use profile::{
    SeatbeltProfileSpec, build_seatbelt_profile, build_seatbelt_profile_full,
    build_seatbelt_profile_with_options, try_build_seatbelt_profile,
    try_build_seatbelt_profile_spec, try_build_seatbelt_profile_with_overrides,
};

/// macOS 内置 Seatbelt 执行器路径。
pub const SEATBELT_BINARY_PATH: &str = "/usr/bin/sandbox-exec";

/// 对 macOS Seatbelt (`/usr/bin/sandbox-exec`) 执行运行态冒烟探测后的健康状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SeatbeltHealth {
    /// `/usr/bin/sandbox-exec` 存在且实测可正常施加 SBPL 策略并执行子进程。
    Ready {
        /// Seatbelt 二进制路径（`/usr/bin/sandbox-exec`）。
        binary: PathBuf,
    },
    /// `/usr/bin/sandbox-exec` 缺失。
    Missing,
    /// 处于嵌套沙箱或内核拒绝施加 Seatbelt 策略（常见于 `sandbox_apply: Operation not permitted`）。
    NestedOrRestricted {
        /// Seatbelt 二进制路径。
        binary: PathBuf,
        /// 探测子进程返回的错误输出。
        stderr: String,
    },
    /// 探测执行失败或当前非 macOS 平台。
    ExecutionFailed {
        /// 失败原因详情。
        detail: String,
    },
}

/// [`SeatbeltSandbox`] 的可定制策略参数。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SeatbeltConfig {
    /// 是否将工作区以 OS 级只读模式保护（对应 `--sandbox read-only`，禁止一切工作区写入）。
    pub read_only_workspace: bool,
    /// 除工作区与 `/dev/null` 外允许写入的额外目录（默认包含 `/tmp` 等系统临时目录）。
    pub extra_writable_paths: Vec<PathBuf>,
    /// 工作区外允许工具只读访问的额外根目录（如会话工具截断输出落盘目录 `spill_dir`）。
    pub extra_read_only_paths: Vec<PathBuf>,
    /// 工作区内部强制保持只读的子路径（默认保护 `.git` 目录防止子进程篡改 Git 元数据或 hooks）。
    pub protected_read_only_subpaths: Vec<PathBuf>,
    /// 禁止重命名/删除/重建/篡改内容的字面量路径（例如开启 `allow_git_write` 时锁定 `.git`）。
    pub protected_no_unlink_paths: Vec<PathBuf>,
    /// 拒绝子进程读取与写入的宿主机敏感路径（如 `~/.ssh`、`~/.aws`、`~/.medal/auth.json`）。
    pub denied_read_paths: Vec<PathBuf>,
    /// 从默认敏感拒读清单中显式豁免允许只读访问的路径（如 `~/.kube`、`~/.docker/config.json`）。
    pub allow_read_paths: Vec<PathBuf>,
    /// 显式允许出站连接的宿主机 Unix Domain Socket 路径（如 `/var/run/docker.sock`、`/tmp/.s.PGSQL.5432`；只读工作区模式下忽略）。
    pub allow_unix_sockets: Vec<PathBuf>,
    /// 是否自动附加默认敏感凭据目录拒读清单（默认 `true`）。
    pub deny_default_secret_reads: bool,
    /// 在阻断外网（`allow_network == false`）时是否允许访问本地回环地址 `localhost:*`（默认 `false`）。
    pub allow_loopback: bool,
    /// 子进程环境变量脱敏策略（默认移除常见 API Key 与凭据环境变量）。
    pub env_policy: SandboxEnvPolicy,
    /// 子进程资源限额配置（Unix 上通过零 `unsafe` 的 POSIX `ulimit` 包装施加）。
    pub resource_limits: ResourceLimits,
    /// 若设置为 `Some(bool)`，将强制覆盖单次命令请求的网络开关。
    pub allow_network_override: Option<bool>,
}

impl Default for SeatbeltConfig {
    fn default() -> Self {
        let mut paths = vec![PathBuf::from("/tmp"), PathBuf::from("/private/tmp")];
        let env_tmp = std::env::temp_dir();
        if let Ok(canon) = std::fs::canonicalize(&env_tmp) {
            if !paths.contains(&canon) {
                paths.push(canon);
            }
        } else if !paths.contains(&env_tmp) {
            paths.push(env_tmp);
        }
        Self {
            read_only_workspace: false,
            extra_writable_paths: paths,
            extra_read_only_paths: Vec::new(),
            protected_read_only_subpaths: default_protected_workspace_subpaths(false),
            protected_no_unlink_paths: Vec::new(),
            denied_read_paths: Vec::new(),
            allow_read_paths: Vec::new(),
            allow_unix_sockets: Vec::new(),
            deny_default_secret_reads: true,
            allow_loopback: false,
            env_policy: SandboxEnvPolicy::default(),
            resource_limits: ResourceLimits::default(),
            allow_network_override: None,
        }
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug)]
struct CachedSeatbeltProfile {
    spec: SeatbeltProfileSpec,
    #[cfg(target_os = "macos")]
    param_args: Vec<String>,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Default)]
struct SeatbeltProfileCache {
    no_network: OnceLock<CachedSeatbeltProfile>,
    allow_network: OnceLock<CachedSeatbeltProfile>,
}

/// 基于 macOS Seatbelt 的进程沙箱（非 macOS 平台调用 `exec` 将明确返回 `Unsupported`）。
#[derive(Debug, Clone)]
pub struct SeatbeltSandbox {
    guard: WorkspacePathGuard,
    config: SeatbeltConfig,
    #[cfg(any(target_os = "macos", test))]
    profile_cache: Arc<SeatbeltProfileCache>,
}

impl SeatbeltSandbox {
    /// 构造绑定到指定工作区与配置的 [`SeatbeltSandbox`]（遇非 UTF-8 路径 fail-closed 报错）。
    #[allow(clippy::too_many_lines)]
    pub fn new(
        workspace_root: impl AsRef<Path>,
        mut config: SeatbeltConfig,
    ) -> Result<Self, SandboxError> {
        let base_guard = WorkspacePathGuard::new(workspace_root)?;
        let canon_ws = base_guard.canonical_root().to_path_buf();
        ensure_utf8_path(&canon_ws)?;

        // 规范化用户显式放行的只读路径与 Unix Socket 路径（只读工作区模式禁用 Unix Socket 放行）
        let mut normalized_allow_reads = Vec::new();
        for raw in std::mem::take(&mut config.allow_read_paths) {
            for resolved in expand_allow_read_paths(&raw, &canon_ws) {
                if !normalized_allow_reads.contains(&resolved) {
                    normalized_allow_reads.push(resolved);
                }
            }
        }
        config.allow_read_paths = normalized_allow_reads;

        let mut normalized_sockets = Vec::new();
        if config.read_only_workspace {
            config.allow_unix_sockets.clear();
        } else {
            for raw in std::mem::take(&mut config.allow_unix_sockets) {
                for sock in expand_host_socket_paths(&raw, &canon_ws) {
                    if !normalized_sockets.contains(&sock) {
                        normalized_sockets.push(sock);
                    }
                }
            }
        }
        config.allow_unix_sockets = normalized_sockets;

        // 合并默认与自定义的敏感凭据拒读路径，排除与工作区重叠或被 allow_read_paths 显式豁免的条目。
        let mut denied_reads = Vec::new();
        let extra_denied = std::mem::take(&mut config.denied_read_paths);
        let default_denied = if config.deny_default_secret_reads {
            default_denied_read_paths(&canon_ws)
        } else {
            Vec::new()
        };
        for (is_explicit, raw) in default_denied
            .into_iter()
            .map(|p| (false, p))
            .chain(extra_denied.into_iter().map(|p| (true, p)))
        {
            let resolved = canonicalize_or_parent(&raw);
            if canon_ws.starts_with(&resolved) || (!is_explicit && resolved.starts_with(&canon_ws))
            {
                continue;
            }
            if config
                .allow_read_paths
                .iter()
                .any(|allowed| resolved == *allowed || resolved.starts_with(allowed))
            {
                continue;
            }
            if !denied_reads.contains(&resolved) {
                denied_reads.push(resolved);
            }
        }

        // 仅将不包裹工作区且不等于/包裹任何敏感拒读目录的额外只读根加入 WorkspacePathGuard
        // （例如 `~/.claude/skills/<name>` 仍可被进程内只读访问，而 `$HOME`/`~/.claude`/`~/.medal`/`~/.ssh` 均被拦截）。
        let safe_extra_ro: Vec<PathBuf> = config
            .extra_read_only_paths
            .iter()
            .filter(|raw| {
                let resolved = canonicalize_or_parent(raw);
                !canon_ws.starts_with(&resolved)
                    && !denied_reads
                        .iter()
                        .any(|denied| denied == &resolved || denied.starts_with(&resolved))
            })
            .cloned()
            .collect();
        let guard = base_guard.with_read_only_roots(safe_extra_ro);

        // 只读工作区模式下不默认开放宿主机 /tmp / /private/tmp / $TMPDIR 写入；
        // 可写模式下规范化并去重 extra_writable_paths（消除 /tmp 与 /private/tmp 重复条目）。
        config.extra_writable_paths = if config.read_only_workspace {
            Vec::new()
        } else {
            let mut deduped = Vec::new();
            for p in config.extra_writable_paths {
                let resolved = canonicalize_or_parent(&p);
                if !deduped.contains(&resolved) {
                    deduped.push(resolved);
                }
            }
            deduped
        };

        let dot_git = canon_ws.join(".git");
        let dot_git_is_symlink = is_symlink(&dot_git);

        let mut expanded_no_unlink = Vec::new();
        for p in config.protected_no_unlink_paths {
            for path in expand_protected_path(&canon_ws, p) {
                if !expanded_no_unlink.contains(&path) {
                    expanded_no_unlink.push(path);
                }
            }
        }

        let mut expanded_subpaths = Vec::new();
        for p in config.protected_read_only_subpaths {
            let expanded = expand_protected_path(&canon_ws, p);
            if expanded.len() > 1 && !expanded_no_unlink.contains(&expanded[0]) {
                // 存在符号链接（如 .git/hooks -> target）：同时锁定未解引用路径防 unlink/重建绕过
                expanded_no_unlink.push(expanded[0].clone());
            }
            for path in expanded {
                if !expanded_subpaths.contains(&path) {
                    expanded_subpaths.push(path);
                }
            }
        }

        let whole_git_protected =
            dot_git_is_symlink || expanded_subpaths.iter().any(|p| p == &dot_git);
        let partial_git_protected = !dot_git_is_symlink
            && expanded_subpaths
                .iter()
                .any(|p| p.starts_with(&dot_git) && p != &dot_git);

        // 若 `.git` 本身是符号链接，一律 fail-closed：同时保护未解引用 `.git` 及其解析目标，
        // 并禁止 unlink/重建/改写，忽略局部放宽（allow_git_write）。
        if dot_git_is_symlink {
            for path in expand_protected_path(&canon_ws, PathBuf::from(".git")) {
                if !expanded_subpaths.contains(&path) {
                    expanded_subpaths.push(path.clone());
                }
                if !expanded_no_unlink.contains(&path) {
                    expanded_no_unlink.push(path);
                }
            }
        }

        config.protected_read_only_subpaths = expanded_subpaths;
        config.protected_no_unlink_paths = expanded_no_unlink;

        // 处理 Git worktree / submodule 的 `.git` 文件：
        // 1. 始终加入只读与禁止写入/删除保护（含未解引用路径与规范路径，阻断原地改写 `gitdir:`）；
        // 2. 保护指向的真实 `gitdir` 与 `commondir`。
        if let Some(wt) = resolve_git_worktree_info(&canon_ws) {
            for dot_git_variant in [dot_git.clone(), wt.dot_git_file] {
                if !config
                    .protected_read_only_subpaths
                    .contains(&dot_git_variant)
                {
                    config
                        .protected_read_only_subpaths
                        .push(dot_git_variant.clone());
                }
                if !config.protected_no_unlink_paths.contains(&dot_git_variant) {
                    config.protected_no_unlink_paths.push(dot_git_variant);
                }
            }
            for git_target in std::iter::once(wt.gitdir).chain(wt.commondir) {
                if whole_git_protected || !partial_git_protected {
                    if !config.protected_read_only_subpaths.contains(&git_target) {
                        config.protected_read_only_subpaths.push(git_target);
                    }
                } else {
                    if !config.protected_no_unlink_paths.contains(&git_target) {
                        config.protected_no_unlink_paths.push(git_target.clone());
                    }
                    for rel in PROTECTED_GIT_SUBPATH_RELS {
                        let expanded = expand_protected_path(&canon_ws, git_target.join(rel));
                        if expanded.len() > 1
                            && !config.protected_no_unlink_paths.contains(&expanded[0])
                        {
                            config.protected_no_unlink_paths.push(expanded[0].clone());
                        }
                        for sub in expanded {
                            if !config.protected_read_only_subpaths.contains(&sub) {
                                config.protected_read_only_subpaths.push(sub);
                            }
                        }
                    }
                }
            }
        }

        // 额外只读根目录（如位于系统临时目录下的 spill_dir 或外部 skill 目录）同步加入 OS 级只读保护，
        // 覆盖 extra_writable_paths 中的父级临时目录写权限；
        // 若落入敏感拒读目录内（如 `~/.claude/skills/<name>`）或包裹工作区/可写根目录（如 `/tmp` 本身），
        // 则仅保留在 `WorkspacePathGuard` 中供进程内只读打开，不追加到 SBPL 只读覆盖列表。
        for ro_root in guard.extra_read_only_roots() {
            if canon_ws.starts_with(ro_root)
                || config
                    .extra_writable_paths
                    .iter()
                    .any(|writable| writable.starts_with(ro_root))
                || denied_reads
                    .iter()
                    .any(|denied| ro_root.starts_with(denied) || denied.starts_with(ro_root))
            {
                continue;
            }
            if !config.protected_read_only_subpaths.contains(ro_root) {
                config.protected_read_only_subpaths.push(ro_root.clone());
            }
        }
        config.denied_read_paths = denied_reads;

        // 构造期立即校验所有将进入 SBPL 的路径均为合法 UTF-8，确保 fail-closed
        for path in config
            .extra_writable_paths
            .iter()
            .chain(config.protected_read_only_subpaths.iter())
            .chain(config.protected_no_unlink_paths.iter())
            .chain(config.denied_read_paths.iter())
            .chain(config.allow_read_paths.iter())
            .chain(config.allow_unix_sockets.iter())
        {
            ensure_utf8_path(path)?;
        }

        Ok(Self {
            guard,
            config,
            #[cfg(any(target_os = "macos", test))]
            profile_cache: Arc::new(SeatbeltProfileCache::default()),
        })
    }

    /// 返回绑定到当前沙箱的配置只读引用。
    pub const fn config(&self) -> &SeatbeltConfig {
        &self.config
    }
}

/// 在当前 macOS 宿主上执行真实的 `/usr/bin/sandbox-exec` 冒烟探测（供 `medal doctor` 调用），
/// 可准确识别二进制缺失、嵌套沙箱受限（`Operation not permitted`）与其他执行失败。
pub fn probe_seatbelt_health(workspace_root: &Path) -> SeatbeltHealth {
    #[cfg(target_os = "macos")]
    {
        let binary = PathBuf::from(SEATBELT_BINARY_PATH);
        if !binary.is_file() {
            return SeatbeltHealth::Missing;
        }
        let resolved_ws = canonicalize_or_parent(workspace_root);
        let profile = match try_build_seatbelt_profile(
            &resolved_ws,
            &[],
            &[],
            &[],
            &[],
            false,
            false,
            true,
        ) {
            Ok(p) => p,
            Err(err) => {
                return SeatbeltHealth::ExecutionFailed {
                    detail: format!("failed to build Seatbelt probe profile: {err}"),
                };
            }
        };

        let mut cmd = std::process::Command::new(&binary);
        cmd.arg("-p")
            .arg(&profile)
            .arg("--")
            .arg("/bin/sh")
            .arg("-c")
            .arg("true");
        match cmd.output() {
            Ok(out) => classify_seatbelt_probe_output(
                &binary,
                out.status.success(),
                &String::from_utf8_lossy(&out.stderr),
            ),
            Err(err) => SeatbeltHealth::ExecutionFailed {
                detail: format!("failed to invoke '{}': {err}", binary.display()),
            },
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        let _ = workspace_root;
        SeatbeltHealth::ExecutionFailed {
            detail: format!(
                "Seatbelt is only supported on macOS (current OS: {})",
                std::env::consts::OS
            ),
        }
    }
}

#[cfg(any(target_os = "macos", test))]
fn classify_seatbelt_probe_output(binary: &Path, success: bool, stderr: &str) -> SeatbeltHealth {
    if success {
        return SeatbeltHealth::Ready {
            binary: binary.to_path_buf(),
        };
    }

    let trimmed = stderr.trim();
    let lower = trimmed.to_ascii_lowercase();
    let looks_nested_or_restricted = lower.contains("operation not permitted")
        || lower.contains("sandbox_apply")
        || lower.contains("already sandboxed")
        || lower.contains("not permitted")
        || lower.contains("eperm");
    if looks_nested_or_restricted {
        return SeatbeltHealth::NestedOrRestricted {
            binary: binary.to_path_buf(),
            stderr: if trimmed.is_empty() {
                "sandbox_apply failed: Operation not permitted".to_owned()
            } else {
                trimmed.to_owned()
            },
        };
    }

    SeatbeltHealth::ExecutionFailed {
        detail: if trimmed.is_empty() {
            "sandbox-exec probe exited with non-zero status".to_owned()
        } else {
            trimmed.to_owned()
        },
    }
}

#[async_trait]
impl ExecutionSandbox for SeatbeltSandbox {
    fn review_permissions(&self) -> serde_json::Value {
        let c = &self.config;
        serde_json::json!({
            "read_only_workspace": c.read_only_workspace,
            "protected_paths": c.protected_read_only_subpaths,
            "extra_writable_paths": c.extra_writable_paths,
            "allow_read_paths": c.allow_read_paths,
            "allow_unix_sockets": c.allow_unix_sockets,
            "scrub_secrets": c.env_policy.scrub_secrets,
            "pass_env": c.env_policy.pass_through,
            "network": c.allow_network_override.unwrap_or(false),
            "loopback": c.allow_loopback,
        })
    }

    fn is_os_sandboxed(&self) -> bool {
        true
    }

    fn validate_path(&self, path: &Path, access: PathAccess) -> Result<PathBuf, SandboxError> {
        if self.config.read_only_workspace && access == PathAccess::Write {
            return Err(SandboxError::ExecutionFailed {
                message: "sandbox is configured in read-only workspace mode".to_owned(),
            });
        }
        self.guard.validate(path, access)
    }

    fn open_file_read(&self, path: &Path) -> Result<(PathBuf, std::fs::File), SandboxError> {
        self.guard.open_file_read(path)
    }

    fn write_file_atomic(&self, path: &Path, data: &[u8]) -> Result<PathBuf, SandboxError> {
        if self.config.read_only_workspace {
            return Err(SandboxError::ExecutionFailed {
                message: "sandbox is configured in read-only workspace mode".to_owned(),
            });
        }
        self.guard.write_file_atomic(path, data)
    }

    #[cfg(target_os = "macos")]
    async fn exec(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        let cmd = self.build_seatbelt_command(&spec)?;
        crate::process::run_command(cmd, spec.timeout, cancel).await
    }

    #[cfg(target_os = "macos")]
    async fn exec_streaming(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
        on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        let cmd = self.build_seatbelt_command(&spec)?;
        crate::process::run_command_streaming(cmd, spec.timeout, cancel, Some(on_chunk)).await
    }

    #[cfg(target_os = "macos")]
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
        let cmd = self.build_seatbelt_command(&spec)?;
        crate::process::run_command_with_io(cmd, io, spec.timeout, cancel, on_chunk).await
    }

    #[cfg(not(target_os = "macos"))]
    async fn exec(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        Err(SandboxError::Unsupported {
            message: "SeatbeltSandbox is only supported on macOS".to_owned(),
        })
    }

    #[cfg(not(target_os = "macos"))]
    async fn exec_streaming(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
        _on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        Err(SandboxError::Unsupported {
            message: "SeatbeltSandbox is only supported on macOS".to_owned(),
        })
    }

    #[cfg(not(target_os = "macos"))]
    async fn exec_with_io(
        &self,
        _spec: CommandSpec,
        _io: ProcessIoOptions,
        _cancel: CancellationToken,
        _on_chunk: Option<Arc<dyn Fn(bool, &str) + Send + Sync>>,
    ) -> Result<CommandOutput, SandboxError> {
        Err(SandboxError::Unsupported {
            message: "SeatbeltSandbox is only supported on macOS".to_owned(),
        })
    }
}

#[cfg(any(target_os = "macos", test))]
enum EffectiveSeatbeltProfile<'a> {
    Cached(&'a CachedSeatbeltProfile),
    Dynamic(SeatbeltProfileSpec),
}

#[cfg(any(target_os = "macos", test))]
impl SeatbeltSandbox {
    fn get_or_build_default_profile(
        &self,
        allow_network: bool,
    ) -> Result<&CachedSeatbeltProfile, SandboxError> {
        let slot = if allow_network {
            &self.profile_cache.allow_network
        } else {
            &self.profile_cache.no_network
        };
        if let Some(cached) = slot.get() {
            return Ok(cached);
        }
        let spec = try_build_seatbelt_profile_spec(
            self.guard.canonical_root(),
            &self.config.extra_writable_paths,
            &self.config.protected_read_only_subpaths,
            &self.config.protected_no_unlink_paths,
            &self.config.denied_read_paths,
            &self.config.allow_read_paths,
            &self.config.allow_unix_sockets,
            allow_network,
            self.config.allow_loopback,
            None,
            self.config.read_only_workspace,
        )?;
        #[cfg(target_os = "macos")]
        let param_args = spec
            .params
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        let _ = slot.set(CachedSeatbeltProfile {
            spec,
            #[cfg(target_os = "macos")]
            param_args,
        });
        slot.get().ok_or_else(|| SandboxError::ExecutionFailed {
            message: "failed to initialize Seatbelt profile cache".to_owned(),
        })
    }

    fn resolve_effective_profile(
        &self,
        spec: &CommandSpec,
        allow_network: bool,
    ) -> Result<EffectiveSeatbeltProfile<'_>, SandboxError> {
        let overrides = &spec.sandbox_overrides;
        if overrides.has_user_overrides() && self.config.read_only_workspace {
            return Err(SandboxError::ExecutionFailed {
                message: "per-command sandbox overrides are disabled in read-only workspace mode"
                    .to_owned(),
            });
        }
        if !overrides.has_user_overrides() && overrides.local_proxy_port.is_none() {
            return Ok(EffectiveSeatbeltProfile::Cached(
                self.get_or_build_default_profile(allow_network)?,
            ));
        }

        let canon_ws = self.guard.canonical_root();
        let mut extra_writable = self.config.extra_writable_paths.clone();
        let mut allow_read = self.config.allow_read_paths.clone();
        let mut allow_sockets = self.config.allow_unix_sockets.clone();
        let mut protected_ro = self.config.protected_read_only_subpaths.clone();
        let mut protected_no_unlink = self.config.protected_no_unlink_paths.clone();
        let mut denied_reads = self.config.denied_read_paths.clone();

        if !self.config.read_only_workspace {
            for raw in &overrides.extra_writable_paths {
                let normalized =
                    normalize_extra_writable_path(raw, canon_ws).ok_or_else(|| {
                        SandboxError::PathResolutionFailed {
                            path: raw.clone(),
                            message: "refusing unsafe per-command writable path (must not be '/', $HOME, or an ancestor of $HOME)".to_owned(),
                        }
                    })?;
                if !extra_writable.contains(&normalized) {
                    extra_writable.push(normalized);
                }
            }
            for raw in &overrides.allow_unix_sockets {
                let expanded = expand_host_socket_paths(raw, canon_ws);
                if expanded.is_empty() {
                    return Err(SandboxError::PathResolutionFailed {
                        path: raw.clone(),
                        message: "refusing unsafe per-command Unix socket path".to_owned(),
                    });
                }
                for sock in expanded {
                    if !allow_sockets.contains(&sock) {
                        allow_sockets.push(sock);
                    }
                }
            }
            if overrides.allow_git_write {
                let dot_git = canon_ws.join(".git");
                // 若 `.git` 不是符号链接，则仅放宽 `.git` 整体锁定并强制保留 hooks/config/info 只读及 `.git` no-unlink
                if !is_symlink(&dot_git) && resolve_git_worktree_info(canon_ws).is_none() {
                    protected_ro.retain(|p| p != &dot_git);
                    if !protected_no_unlink.contains(&dot_git) {
                        protected_no_unlink.push(dot_git);
                    }
                    for rel in protected_git_subpaths(true) {
                        let expanded = expand_protected_path(canon_ws, rel);
                        if expanded.len() > 1 && !protected_no_unlink.contains(&expanded[0]) {
                            protected_no_unlink.push(expanded[0].clone());
                        }
                        for sub in expanded {
                            if !protected_ro.contains(&sub) {
                                protected_ro.push(sub);
                            }
                        }
                    }
                }
            }
        }

        for raw in &overrides.allow_read_paths {
            let expanded = expand_allow_read_paths(raw, canon_ws);
            if expanded.is_empty() {
                return Err(SandboxError::PathResolutionFailed {
                    path: raw.clone(),
                    message: "refusing unsafe per-command allow-read path".to_owned(),
                });
            }
            for resolved in expanded {
                denied_reads
                    .retain(|denied| !(*denied == resolved || denied.starts_with(&resolved)));
                if !allow_read.contains(&resolved) {
                    allow_read.push(resolved);
                }
            }
        }

        let dynamic = try_build_seatbelt_profile_spec(
            canon_ws,
            &extra_writable,
            &protected_ro,
            &protected_no_unlink,
            &denied_reads,
            &allow_read,
            &allow_sockets,
            allow_network,
            self.config.allow_loopback,
            overrides.local_proxy_port,
            self.config.read_only_workspace,
        )?;
        Ok(EffectiveSeatbeltProfile::Dynamic(dynamic))
    }

    /// 将单次 `CommandSpec.sandbox_overrides` 与会话基线安全合并并编译为参数化 [`SeatbeltProfileSpec`]。
    #[cfg(test)]
    pub(crate) fn build_effective_profile_spec(
        &self,
        spec: &CommandSpec,
        allow_network: bool,
    ) -> Result<SeatbeltProfileSpec, SandboxError> {
        match self.resolve_effective_profile(spec, allow_network)? {
            EffectiveSeatbeltProfile::Cached(cached) => Ok(cached.spec.clone()),
            EffectiveSeatbeltProfile::Dynamic(dynamic) => Ok(dynamic),
        }
    }
}

#[cfg(target_os = "macos")]
impl SeatbeltSandbox {
    fn build_seatbelt_command(
        &self,
        spec: &CommandSpec,
    ) -> Result<tokio::process::Command, SandboxError> {
        let safe_cwd = self.guard.validate(&spec.cwd, PathAccess::Read)?;
        let (program, prog_args) = self
            .config
            .resource_limits
            .wrap_command(&spec.program, &spec.args);

        if spec.bypass_sandbox {
            if self.config.read_only_workspace {
                return Err(SandboxError::ExecutionFailed {
                    message: "sandbox bypass is disabled in read-only workspace mode".to_owned(),
                });
            }
            let mut cmd = tokio::process::Command::new(&program);
            cmd.args(&prog_args).current_dir(safe_cwd);
            crate::env::apply_bypass_env_clear(&mut cmd, &self.config.env_policy, &spec.env);
            return Ok(cmd);
        }

        let allow_network = self
            .config
            .allow_network_override
            .unwrap_or(spec.allow_network);
        let profile_ref = self.resolve_effective_profile(spec, allow_network)?;

        let mut cmd = tokio::process::Command::new(SEATBELT_BINARY_PATH);
        match &profile_ref {
            EffectiveSeatbeltProfile::Cached(cached) => {
                for kv in &cached.param_args {
                    cmd.arg("-D").arg(kv);
                }
                cmd.arg("-p").arg(&cached.spec.profile);
            }
            EffectiveSeatbeltProfile::Dynamic(dynamic) => {
                for (key, value) in &dynamic.params {
                    cmd.arg("-D").arg(format!("{key}={value}"));
                }
                cmd.arg("-p").arg(&dynamic.profile);
            }
        }
        cmd.arg("--")
            .arg(&program)
            .args(&prog_args)
            .current_dir(safe_cwd);
        crate::env::apply_scrubbed_env_clear_for_network(
            &mut cmd,
            &self.config.env_policy,
            &spec.env,
            allow_network,
        );
        Ok(cmd)
    }
}

#[cfg(test)]
mod perf_tests {
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    use medal_core::{CommandSandboxOverrides, CommandSpec};

    use super::*;

    #[test]
    fn cached_default_profile_matches_dynamic_and_overrides_bypass_cache() {
        let ws = tempfile::tempdir().unwrap();
        let sb = SeatbeltSandbox::new(ws.path(), SeatbeltConfig::default()).unwrap();
        let mut spec = CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), "true".to_owned()],
            cwd: ws.path().to_path_buf(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(5),
            allow_network: false,
            bypass_sandbox: false,
            sandbox_overrides: CommandSandboxOverrides::default(),
        };

        for allow_net in [false, true] {
            let expected = try_build_seatbelt_profile_spec(
                sb.guard.canonical_root(),
                &sb.config.extra_writable_paths,
                &sb.config.protected_read_only_subpaths,
                &sb.config.protected_no_unlink_paths,
                &sb.config.denied_read_paths,
                &sb.config.allow_read_paths,
                &sb.config.allow_unix_sockets,
                allow_net,
                sb.config.allow_loopback,
                None,
                sb.config.read_only_workspace,
            )
            .unwrap();
            let first = sb.build_effective_profile_spec(&spec, allow_net).unwrap();
            let second = sb.build_effective_profile_spec(&spec, allow_net).unwrap();
            assert_eq!(first, expected);
            assert_eq!(second, expected);
        }

        // local_proxy_port override must bypass the default cache
        spec.sandbox_overrides.local_proxy_port = Some(18080);
        let proxied = sb.build_effective_profile_spec(&spec, false).unwrap();
        assert!(proxied.profile.contains("localhost:18080"));
    }

    #[test]
    #[ignore = "micro-benchmark for Seatbelt profile & command construction"]
    fn bench_seatbelt_profile_build() {
        let ws = tempfile::tempdir().unwrap();
        let sb = SeatbeltSandbox::new(ws.path(), SeatbeltConfig::default()).unwrap();
        let spec = CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), "echo ok".to_owned()],
            cwd: ws.path().to_path_buf(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(30),
            allow_network: false,
            bypass_sandbox: false,
            sandbox_overrides: CommandSandboxOverrides::default(),
        };

        let mut profile_samples = Vec::new();
        for _ in 0..9 {
            let t = Instant::now();
            let mut acc = 0usize;
            for _ in 0..1_000 {
                let p = sb.build_effective_profile_spec(&spec, false).unwrap();
                acc = acc.wrapping_add(p.profile.len() + p.params.len());
            }
            std::hint::black_box(acc);
            profile_samples.push(t.elapsed().as_secs_f64() * 1000.0);
        }
        profile_samples.sort_by(f64::total_cmp);

        #[cfg(target_os = "macos")]
        {
            let mut cmd_samples = Vec::new();
            for _ in 0..9 {
                let t = Instant::now();
                let mut acc = 0usize;
                for _ in 0..1_000 {
                    let c = sb.build_seatbelt_command(&spec).unwrap();
                    acc = acc.wrapping_add(c.as_std().get_args().len());
                }
                std::hint::black_box(acc);
                cmd_samples.push(t.elapsed().as_secs_f64() * 1000.0);
            }
            cmd_samples.sort_by(f64::total_cmp);
            println!(
                "BENCH_SEATBELT profile_1000x_ms={:.3} build_cmd_1000x_ms={:.3}",
                profile_samples[profile_samples.len() / 2],
                cmd_samples[cmd_samples.len() / 2]
            );
        }
        #[cfg(not(target_os = "macos"))]
        {
            println!(
                "BENCH_SEATBELT profile_1000x_ms={:.3}",
                profile_samples[profile_samples.len() / 2]
            );
        }
    }
}
