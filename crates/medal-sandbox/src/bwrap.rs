//! Linux 原生 Bubblewrap（`bwrap`）OS 级进程沙箱实现（100% 安全 Rust，零 `unsafe`）。
//!
//! # 加固设计要点
//! - **整根只读 + 隔离 `/tmp` tmpfs + 工作区受控挂载 + `.git` 只读/挂载点防重命名**：
//!   先用 `--ro-bind / /` 锁死整个宿主文件系统，再用带 `--size` 限额的 `--tmpfs /tmp` 隔离临时目录
//!   （不再把宿主 `/tmp` 直接 `--bind` 进沙箱），随后按 `read_only_workspace` 决定对工作区使用
//!   `--ro-bind` 或 `--bind`，并对 `.git`（含 worktree/submodule `.git` 文件及指向的 `gitdir`/`commondir`）
//!   叠加只读与挂载点固定保护（防止 Linux VFS 下 `mv .git .git_bak` 绕过 `.git/hooks` 只读挂载）；
//!   注：若非 Git 工作区尚不存在 `.git`，Linux mount namespace 无法在不向宿主工作区落盘占位节点的前提下
//!   挂载覆盖不存在的路径，因此非 Git 工作区的 `.git` 预植入由 `ProtectedPathPolicy` 在策略层纵深拦截；
//! - **命名空间与能力收紧**：默认启用 `--unshare-pid` + `--proc /proc`、`--unshare-ipc`、`--unshare-uts`、
//!   `--cap-drop ALL`、`--die-with-parent`、`--new-session`，且在 `allow_network == false` 时启用 `--unshare-net`；
//! - **宿主控制面与凭据遮蔽**：遮蔽 `/run/user/$UID` / `$XDG_RUNTIME_DIR`、Docker/Podman/containerd/D-Bus
//!   Unix 套接字（使用 `--ro-bind /dev/null`，不漏掉 socket 类型节点）与用户凭据目录（所有 `--tmpfs` 遮蔽均带 `--size` 限额）；
//! - **环境变量防 `/proc/<pid>/cmdline` 泄露**：通过 `Command::env_clear().envs(&scrubbed)` 向 `bwrap` 继承传递
//!   清洗后的环境与显式变量，避免用 `--setenv K V` 将敏感值暴露在命令行参数中。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{
    CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProcessIoOptions, SandboxError,
};
use tokio_util::sync::CancellationToken;

use crate::env::{
    PROTECTED_GIT_SUBPATH_RELS, SandboxEnvPolicy, canonicalize_or_parent,
    default_denied_read_paths, expand_protected_path, is_symlink, resolve_git_worktree_info,
};
use crate::path_guard::WorkspacePathGuard;
use crate::process::ResourceLimits;

/// 显式覆盖 Linux `bwrap` / `medal-bwrap` 二进制路径的环境变量名。
pub const BWRAP_PATH_ENV: &str = "MEDAL_BWRAP_PATH";

/// 由 `medal` 安装脚本或 `medal sandbox install` 托管的静态 Bubblewrap 文件名。
pub const MANAGED_BWRAP_FILENAME: &str = "medal-bwrap";

/// 默认沙箱隔离 `/tmp` tmpfs 大小上限（256 MiB）。
pub const DEFAULT_TMPFS_SIZE_BYTES: u64 = 256 * 1024 * 1024;

/// 默认敏感目录遮蔽 `--tmpfs` 大小上限（64 KiB，防止向遮蔽目录狂写耗尽宿主内存）。
pub const DEFAULT_MASK_TMPFS_SIZE_BYTES: u64 = 64 * 1024;

/// 默认需要遮蔽的常见 Linux 宿主控制面 Unix Socket（只读绑定挂载的 socket 仍允许 `connect()`，必须以 `/dev/null` 覆盖）。
const DEFAULT_HOST_CONTROL_SOCKETS: &[&str] = &[
    "/var/run/docker.sock",
    "/run/docker.sock",
    "/run/podman/podman.sock",
    "/var/run/dbus/system_bus_socket",
    "/run/dbus/system_bus_socket",
    "/run/containerd/containerd.sock",
    "/var/run/containerd/containerd.sock",
];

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
    /// 是否将工作区以只读方式（`--ro-bind`）挂载进沙箱（对应 `--sandbox read-only`）。
    pub read_only_workspace: bool,
    /// 是否使用隔离的 `--size <tmpfs_size_bytes> --tmpfs /tmp` 替代宿主 `/tmp` 绑定挂载（默认 `true`）。
    pub isolate_tmp: bool,
    /// 当前 `bwrap` 二进制是否支持 `--size` 选项（`bwrap >= 0.7.0`；默认 `true`，在 [`BubblewrapSandbox::new`] 中自动探测降级）。
    pub supports_tmpfs_size: bool,
    /// 隔离 `/tmp` tmpfs 的字节大小上限（默认 256 MiB）。
    pub tmpfs_size_bytes: u64,
    /// 敏感目录 `--tmpfs` 遮蔽的字节大小上限（默认 64 KiB）。
    pub mask_tmpfs_size_bytes: u64,
    /// 除工作区与隔离 `/tmp` 外额外开放挂载为可写的宿主机目录（默认为空）。
    pub extra_writable_paths: Vec<PathBuf>,
    /// 工作区外允许工具只读访问的额外根目录（如会话工具截断输出落盘目录 `spill_dir`）。
    pub extra_read_only_paths: Vec<PathBuf>,
    /// 工作区内部重新以只读覆盖的敏感子路径（默认保护 `.git`）。
    pub protected_read_only_subpaths: Vec<PathBuf>,
    /// 需要先用 `--bind` 固定为独立挂载点以阻止 `mv` 重命名绕过的目录（如 `allow_git_write = true` 时的 `.git`）。
    pub protected_mountpoint_pins: Vec<PathBuf>,
    /// 拒绝子进程读取的宿主机敏感路径（目录通过带 `--size` 的 `--tmpfs` 遮蔽，文件与 socket 通过 `--ro-bind /dev/null` 遮蔽）。
    pub denied_read_paths: Vec<PathBuf>,
    /// 是否自动附加默认敏感凭据目录、`/run/user/$UID` 及宿主控制 socket 遮蔽清单（默认 `true`）。
    pub deny_default_secret_reads: bool,
    /// 子进程环境变量脱敏策略（默认移除常见 API Key 与凭据环境变量）。
    pub env_policy: SandboxEnvPolicy,
    /// 子进程资源限额配置（Unix 上通过零 `unsafe` 的 POSIX `ulimit` 包装施加）。
    pub resource_limits: ResourceLimits,
    /// 是否隔离 PID 命名空间并挂载独立 `/proc`。
    pub unshare_pid: bool,
    /// 是否隔离 IPC 命名空间（`--unshare-ipc`，默认 `true`）。
    pub unshare_ipc: bool,
    /// 是否隔离 UTS 主机名命名空间（`--unshare-uts`，默认 `true`）。
    pub unshare_uts: bool,
    /// 是否丢弃全部 Linux Capabilities（`--cap-drop ALL`，默认 `true`）。
    pub cap_drop_all: bool,
    /// 是否随父进程退出自动销毁沙箱子进程树。
    pub die_with_parent: bool,
    /// 是否创建独立终端会话（隔离 TIOCSTI 等终端控制注入）。
    pub new_session: bool,
    /// 若设置为 `Some(bool)`，将强制覆盖单次命令请求的网络开关。
    pub allow_network_override: Option<bool>,
}

impl Default for BubblewrapConfig {
    fn default() -> Self {
        Self {
            bwrap_path: PathBuf::from("bwrap"),
            read_only_workspace: false,
            isolate_tmp: true,
            supports_tmpfs_size: true,
            tmpfs_size_bytes: DEFAULT_TMPFS_SIZE_BYTES,
            mask_tmpfs_size_bytes: DEFAULT_MASK_TMPFS_SIZE_BYTES,
            extra_writable_paths: Vec::new(),
            extra_read_only_paths: Vec::new(),
            protected_read_only_subpaths: vec![PathBuf::from(".git")],
            protected_mountpoint_pins: Vec::new(),
            denied_read_paths: Vec::new(),
            deny_default_secret_reads: true,
            env_policy: SandboxEnvPolicy::default(),
            resource_limits: ResourceLimits::default(),
            unshare_pid: true,
            unshare_ipc: true,
            unshare_uts: true,
            cap_drop_all: true,
            die_with_parent: true,
            new_session: true,
            allow_network_override: None,
        }
    }
}

/// 纯函数：生成 Linux 宿主运行时目录（`/run/user/$UID` / `$XDG_RUNTIME_DIR`）与控制面 Unix Socket 遮蔽清单，
/// 自动跳过与 `workspace_root` 重叠的路径。
pub fn default_linux_runtime_and_socket_masks(
    workspace_root: &Path,
    uid: Option<u32>,
    xdg_runtime_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let canon_ws =
        std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut candidates: Vec<PathBuf> = DEFAULT_HOST_CONTROL_SOCKETS
        .iter()
        .map(PathBuf::from)
        .collect();
    if let Some(u) = uid {
        candidates.push(PathBuf::from(format!("/run/user/{u}")));
    }
    if let Some(xdg) = xdg_runtime_dir
        && xdg.is_absolute()
    {
        candidates.push(xdg.to_path_buf());
    }

    let mut out = Vec::new();
    for raw in candidates {
        let resolved = canonicalize_or_parent(&raw);
        if resolved.starts_with(&canon_ws) || canon_ws.starts_with(&resolved) {
            continue;
        }
        if !out.contains(&resolved) {
            out.push(resolved);
        }
    }
    out
}

/// 基于 Linux Bubblewrap（`bwrap`）的进程隔离沙箱（非 Linux 平台调用 `exec` 将返回 `Unsupported`）。
#[derive(Debug, Clone)]
pub struct BubblewrapSandbox {
    guard: WorkspacePathGuard,
    config: BubblewrapConfig,
}

impl BubblewrapSandbox {
    /// 构造绑定到指定工作区与配置的 [`BubblewrapSandbox`]。
    #[allow(clippy::too_many_lines)]
    pub fn new(
        workspace_root: impl AsRef<Path>,
        mut config: BubblewrapConfig,
    ) -> Result<Self, SandboxError> {
        let guard = WorkspacePathGuard::new(workspace_root)?
            .with_read_only_roots(config.extra_read_only_paths.clone());
        let canon_ws = guard.canonical_root().to_path_buf();

        // 自动探测旧版 bwrap（如 Ubuntu 22.04 的 bwrap 0.6.1，无 `--size` 选项），
        // 避免所有命令因 `Unknown option --size` 失败。
        if config.supports_tmpfs_size
            && probe_bwrap_tmpfs_size_support(&config.bwrap_path) == Some(false)
        {
            tracing::warn!(
                bwrap = %config.bwrap_path.display(),
                "detected bubblewrap < 0.7.0 without --size support; omitting --size on --tmpfs mounts (consider running `medal sandbox install` for a newer medal-bwrap)"
            );
            config.supports_tmpfs_size = false;
        }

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

        let mut expanded_subpaths = Vec::new();
        for p in config.protected_read_only_subpaths {
            for path in expand_protected_path(&canon_ws, p) {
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

        // 若 `.git` 本身是符号链接，一律 fail-closed 保护未解引用 `.git` 与规范化目标，绝不放行局部写入。
        if dot_git_is_symlink {
            for path in expand_protected_path(&canon_ws, PathBuf::from(".git")) {
                if !expanded_subpaths.contains(&path) {
                    expanded_subpaths.push(path);
                }
            }
        }
        config.protected_read_only_subpaths = expanded_subpaths;

        let mut pins = Vec::new();
        if !config.read_only_workspace {
            for p in config.protected_mountpoint_pins {
                let joined = if p.is_absolute() { p } else { canon_ws.join(p) };
                let resolved = canonicalize_or_parent(&joined);
                // 安全不变量：mountpoint pin 使用 `--bind`（可写挂载），严禁对工作区与额外可写目录之外的外部路径建 pin！
                let within_writable = is_strictly_within_any_writable(
                    &resolved,
                    &canon_ws,
                    &config.extra_writable_paths,
                    config.isolate_tmp,
                );
                if within_writable
                    && !(dot_git_is_symlink && (joined == dot_git || resolved == dot_git))
                    && !pins.contains(&resolved)
                {
                    pins.push(resolved);
                }
            }
            // 当仅保护 `.git` 子路径（`allow_git_write = true`）且 `.git` 不是符号链接时，
            // 自动将 `.git` 加入挂载点固定清单，防止 `mv .git .git_bak` 绕过 `.git/hooks` 只读挂载。
            if partial_git_protected
                && !whole_git_protected
                && !dot_git_is_symlink
                && !pins.contains(&dot_git)
            {
                pins.push(dot_git.clone());
            }
        }
        config.protected_mountpoint_pins = pins;

        // 处理 Git worktree / submodule 的 `.git` 普通文件：
        // 1. 始终将 `.git` 文件本身（含未解引用与规范路径）加入只读保护，禁止篡改 `gitdir:` 指向；
        // 2. 位于工作区之外的 `gitdir` 与 `commondir` 必须始终保持整目录只读（绝不加入
        //    `protected_mountpoint_pins`，防止 `--bind` 意外授予工作区外写权限！）；
        // 3. 仅当 `git_target` 位于工作区内部且 `allow_git_write = true` 时才按子路径只读 + pin。
        if let Some(wt) = resolve_git_worktree_info(&canon_ws) {
            for dot_git_variant in [dot_git.clone(), wt.dot_git_file] {
                if !config
                    .protected_read_only_subpaths
                    .contains(&dot_git_variant)
                {
                    config.protected_read_only_subpaths.push(dot_git_variant);
                }
            }
            for git_target in std::iter::once(wt.gitdir).chain(wt.commondir) {
                let is_external = !git_target.starts_with(&canon_ws);
                if is_external
                    || whole_git_protected
                    || !partial_git_protected
                    || is_symlink(&git_target)
                {
                    for path in expand_protected_path(&canon_ws, git_target) {
                        if !config.protected_read_only_subpaths.contains(&path) {
                            config.protected_read_only_subpaths.push(path);
                        }
                    }
                } else {
                    if !config.read_only_workspace
                        && !config.protected_mountpoint_pins.contains(&git_target)
                    {
                        config.protected_mountpoint_pins.push(git_target.clone());
                    }
                    for rel in PROTECTED_GIT_SUBPATH_RELS {
                        for sub in expand_protected_path(&canon_ws, git_target.join(rel)) {
                            if !config.protected_read_only_subpaths.contains(&sub) {
                                config.protected_read_only_subpaths.push(sub);
                            }
                        }
                    }
                }
            }
        }

        // 额外只读根目录（如位于 `/tmp` 下的 spill_dir）同步叠加 `--ro-bind`，
        // 使其在隔离 `/tmp` tmpfs 或可写目录之上仍清晰只读可见。
        for ro_root in guard.extra_read_only_roots() {
            if !config.protected_read_only_subpaths.contains(ro_root) {
                config.protected_read_only_subpaths.push(ro_root.clone());
            }
        }

        let mut denied_reads = Vec::new();
        let extra_denied = std::mem::take(&mut config.denied_read_paths);
        let mut default_denied = if config.deny_default_secret_reads {
            default_denied_read_paths(&canon_ws)
        } else {
            Vec::new()
        };
        if config.deny_default_secret_reads {
            #[cfg(unix)]
            let uid = Some(rustix::process::getuid().as_raw());
            #[cfg(not(unix))]
            let uid = None;
            let xdg_runtime = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            default_denied.extend(default_linux_runtime_and_socket_masks(
                &canon_ws,
                uid,
                xdg_runtime.as_deref(),
            ));
        }
        for raw in default_denied.into_iter().chain(extra_denied) {
            let resolved = canonicalize_or_parent(&raw);
            if resolved.starts_with(&canon_ws) || canon_ws.starts_with(&resolved) {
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

/// 纯函数：解析 `bwrap --version` 输出，判断是否支持 `--size`（Bubblewrap >= 0.7.0）。
pub fn bwrap_version_supports_tmpfs_size(version_output: &str) -> Option<bool> {
    for token in version_output.split_whitespace() {
        let trimmed = token.trim_start_matches('v');
        let mut parts = trimmed.split('.');
        let major_str = parts.next()?;
        let Some(minor_raw) = parts.next() else {
            continue;
        };
        let minor_str: String = minor_raw.chars().take_while(char::is_ascii_digit).collect();
        if major_str.is_empty() || minor_str.is_empty() {
            continue;
        }
        if let (Ok(major), Ok(minor)) = (major_str.parse::<u32>(), minor_str.parse::<u32>()) {
            return Some((major, minor) >= (0, 7));
        }
    }
    None
}

/// 探测指定 `bwrap` 二进制是否支持 `--size` 选项（先解析 `--version`，无法解析时回退检查 `--help`）。
pub(crate) fn probe_bwrap_tmpfs_size_support(bwrap_path: &Path) -> Option<bool> {
    let version_out = std::process::Command::new(bwrap_path)
        .arg("--version")
        .output()
        .ok()?;
    if version_out.status.success() {
        let stdout = String::from_utf8_lossy(&version_out.stdout);
        if let Some(supported) = bwrap_version_supports_tmpfs_size(&stdout) {
            return Some(supported);
        }
        let stderr = String::from_utf8_lossy(&version_out.stderr);
        if let Some(supported) = bwrap_version_supports_tmpfs_size(&stderr) {
            return Some(supported);
        }
    }
    let help_out = std::process::Command::new(bwrap_path)
        .arg("--help")
        .output()
        .ok()?;
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&help_out.stdout),
        String::from_utf8_lossy(&help_out.stderr)
    );
    if combined.trim().is_empty() {
        return None;
    }
    Some(combined.contains("--size"))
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

        let try_size = version
            .as_deref()
            .and_then(bwrap_version_supports_tmpfs_size)
            .unwrap_or(true);

        let run_probe = |with_size: bool| {
            let mut cmd = std::process::Command::new(&resolved.path);
            cmd.args(["--ro-bind", "/", "/", "--dev", "/dev"]);
            if with_size {
                cmd.args(["--size", "65536", "--tmpfs", "/tmp"]);
            } else {
                cmd.args(["--tmpfs", "/tmp"]);
            }
            cmd.args([
                "--unshare-pid",
                "--proc",
                "/proc",
                "--unshare-ipc",
                "--unshare-uts",
                "--cap-drop",
                "ALL",
                "--die-with-parent",
                "--new-session",
                "--",
                "/bin/sh",
                "-c",
                "true",
            ]);
            cmd.output()
        };

        match run_probe(try_size) {
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
                if try_size
                    && !out.status.success()
                    && stderr.to_ascii_lowercase().contains("unknown option")
                    && stderr.contains("--size")
                {
                    match run_probe(false) {
                        Ok(retry_out) => classify_bwrap_probe_output(
                            resolved,
                            version,
                            retry_out.status.success(),
                            &String::from_utf8_lossy(&retry_out.stderr),
                            apparmor_restricted,
                        ),
                        Err(err) => BwrapHealth::ExecutionFailed {
                            resolved: resolved.clone(),
                            detail: format!(
                                "failed to invoke '{}': {err}",
                                resolved.path.display()
                            ),
                        },
                    }
                } else {
                    classify_bwrap_probe_output(
                        resolved,
                        version,
                        out.status.success(),
                        &stderr,
                        apparmor_restricted,
                    )
                }
            }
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
/// 设计意图：挂载顺序即安全契约——先整根 `--ro-bind / /`，再挂带 `--size` 限额的隔离 `--tmpfs /tmp`，
/// 接着按 `read_only_workspace` 以 `--ro-bind` 或 `--bind` 挂载工作区，固定防重命名挂载点，
/// 再对 `.git` 与只读白名单叠加 `--ro-bind`，最后叠加敏感目录/控制 socket 遮蔽。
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

/// 纯函数：在 [`build_bwrap_args`] 基础上叠加敏感目录 `--size ... --tmpfs` 遮蔽、
/// 敏感文件/socket `/dev/null` 遮蔽与 `--unsetenv` 脱敏（不再使用 `--setenv` 暴露敏感值于 `/proc/<pid>/cmdline`）。
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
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
        48 + spec.args.len()
            + denied_read_dirs.len() * 4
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
    if config.unshare_ipc {
        args.push(OsString::from("--unshare-ipc"));
    }
    if config.unshare_uts {
        args.push(OsString::from("--unshare-uts"));
    }
    if config.cap_drop_all {
        args.extend([OsString::from("--cap-drop"), OsString::from("ALL")]);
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

    // 隔离 `/tmp` tmpfs 置于工作区与 `spill_dir` 之前，使位于 `/tmp` 下的工作区或只读 spill_dir 仍可叠加可见，
    // 同时彻底隐藏宿主机 `/tmp` 中的其他文件。
    if config.isolate_tmp {
        if config.supports_tmpfs_size {
            args.extend([
                OsString::from("--size"),
                OsString::from(config.tmpfs_size_bytes.to_string()),
            ]);
        }
        args.extend([OsString::from("--tmpfs"), OsString::from("/tmp")]);
    }

    let ws_mount_flag = if config.read_only_workspace {
        "--ro-bind"
    } else {
        "--bind"
    };
    args.extend([
        OsString::from(ws_mount_flag),
        workspace_root.as_os_str().to_os_string(),
        workspace_root.as_os_str().to_os_string(),
    ]);

    if !config.read_only_workspace {
        for path in extra_writable {
            if config.isolate_tmp && path == Path::new("/tmp") {
                continue;
            }
            let os = path.as_os_str().to_os_string();
            args.extend([OsString::from("--bind"), os.clone(), os]);
        }

        // 在只读子路径叠加之前固定所有位于可写根目录内的父级挂载点（由浅入深排序）：
        // 1. 仅允许严格位于工作区或 extra_writable 内的路径作为 pin，绝不把外部只读路径升级为可写 `--bind`；
        // 2. 自动为每个受保护子路径（如 `.git/hooks`、`.git/info` 或更深层目录）固定所有可写祖先目录，
        //    确保 Linux VFS 对中间父目录执行 `rename` 返回 EBUSY，封堵重命名绕过。
        let mut effective_pins: Vec<PathBuf> = Vec::new();
        for pin in &config.protected_mountpoint_pins {
            if is_strictly_within_any_writable(
                pin,
                workspace_root,
                extra_writable,
                config.isolate_tmp,
            ) && !protected_read_only.contains(pin)
                && !effective_pins.contains(pin)
            {
                effective_pins.push(pin.clone());
            }
        }
        for ro_path in protected_read_only {
            let mut ancestor = ro_path.parent();
            while let Some(parent) = ancestor {
                if is_strictly_within_any_writable(
                    parent,
                    workspace_root,
                    extra_writable,
                    config.isolate_tmp,
                ) {
                    let parent_buf = parent.to_path_buf();
                    if !protected_read_only.contains(&parent_buf)
                        && !effective_pins.contains(&parent_buf)
                    {
                        effective_pins.push(parent_buf);
                    }
                    ancestor = parent.parent();
                } else {
                    break;
                }
            }
        }
        effective_pins.sort_by(|a, b| {
            a.components()
                .count()
                .cmp(&b.components().count())
                .then_with(|| a.cmp(b))
        });

        for pin in effective_pins {
            let os = pin.as_os_str().to_os_string();
            args.extend([OsString::from("--bind"), os.clone(), os]);
        }
    }

    for ro_path in protected_read_only {
        let os = ro_path.as_os_str().to_os_string();
        args.extend([OsString::from("--ro-bind"), os.clone(), os]);
    }

    // 敏感凭据与宿主运行时目录遮蔽放在所有读写/只读挂载之后，支持 `--size` 时附加内存限额。
    let mask_size_str = config.mask_tmpfs_size_bytes.to_string();
    for dir in denied_read_dirs {
        if config.supports_tmpfs_size {
            args.extend([OsString::from("--size"), OsString::from(&mask_size_str)]);
        }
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

    // 安全设计：不再通过 `--setenv K V` 传入 `spec.env`，避免敏感值出现在 `/proc/<pid>/cmdline`；
    // 环境变量在 `build_bwrap_command` 中经 `Command::env_clear().envs(&scrubbed)` 由 `bwrap` 直接继承。
    let (program, prog_args) = config
        .resource_limits
        .wrap_command(&spec.program, &spec.args);

    args.push(OsString::from("--"));
    args.push(OsString::from(program));
    for arg in prog_args {
        args.push(OsString::from(arg));
    }

    args
}

#[async_trait]
impl ExecutionSandbox for BubblewrapSandbox {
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

fn is_strictly_within_any_writable(
    path: &Path,
    workspace_root: &Path,
    extra_writable: &[PathBuf],
    isolate_tmp: bool,
) -> bool {
    if path.starts_with(workspace_root) && path != workspace_root {
        return true;
    }
    extra_writable.iter().any(|root| {
        if isolate_tmp && root == Path::new("/tmp") {
            return false;
        }
        path.starts_with(root) && path != root
    })
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug)]
struct PreparedBwrapMounts {
    existing_extra: Vec<PathBuf>,
    existing_protected: Vec<PathBuf>,
    effective_cfg: BubblewrapConfig,
}

#[cfg(any(target_os = "linux", test))]
impl BubblewrapSandbox {
    #[allow(clippy::too_many_lines)]
    fn prepare_bwrap_mounts(&self) -> Result<PreparedBwrapMounts, SandboxError> {
        let canon_ws = self.guard.canonical_root();
        let dot_git = canon_ws.join(".git");

        // Fail-Closed：在可写工作区下若 `.git` 本身是符号链接，Linux `bwrap` 挂载会跟随符号链接
        // 而无法阻止在工作区目录内 `unlink .git` 后重建伪造 `.git`，因此直接拒绝执行。
        if !self.config.read_only_workspace && is_symlink(&dot_git) {
            return Err(SandboxError::ExecutionFailed {
                message: format!(
                    "refusing writable Bubblewrap execution because '{}' is a symbolic link (fail-closed)",
                    dot_git.display()
                ),
            });
        }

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
        let mut effective_cfg = self.config.clone();
        effective_cfg.protected_mountpoint_pins = self
            .config
            .protected_mountpoint_pins
            .iter()
            .filter(|p| {
                p.is_dir()
                    && !is_symlink(p)
                    && is_strictly_within_any_writable(
                        p,
                        canon_ws,
                        &existing_extra,
                        self.config.isolate_tmp,
                    )
            })
            .cloned()
            .collect();

        // 收集所有需要执行 fail-closed 完整性校验的 Git 目录目标（覆盖标准 `.git` 与所有已 pin 的 Git 目录）。
        let mut git_dir_targets: Vec<PathBuf> = Vec::new();
        if dot_git.is_dir() && !is_symlink(&dot_git) {
            git_dir_targets.push(dot_git.clone());
        } else if dot_git.is_file() {
            if !existing_protected.contains(&dot_git) {
                existing_protected.push(dot_git.clone());
            }
            if let Some(wt) = resolve_git_worktree_info(canon_ws) {
                for git_target in std::iter::once(wt.gitdir).chain(wt.commondir) {
                    if !git_target.starts_with(canon_ws) {
                        // 外部 worktree gitdir/commondir 必须整目录只读且绝不进入 pins
                        effective_cfg
                            .protected_mountpoint_pins
                            .retain(|p| p != &git_target);
                        if git_target.exists() && !existing_protected.contains(&git_target) {
                            existing_protected.push(git_target);
                        }
                    } else if git_target.is_dir() && !git_dir_targets.contains(&git_target) {
                        git_dir_targets.push(git_target);
                    }
                }
            }
        }
        for pin in &effective_cfg.protected_mountpoint_pins {
            let has_protected_children = self
                .config
                .protected_read_only_subpaths
                .iter()
                .any(|p| p.starts_with(pin) && p != pin);
            if has_protected_children && !git_dir_targets.contains(pin) {
                git_dir_targets.push(pin.clone());
            }
        }

        // Fail-Closed：对每一个 Git 目录目标校验其受保护子路径（如 hooks/config/info）：
        // - 若子路径是符号链接（防 unlink + 重建绕过），回退保护整个 Git 目录；
        // - 可选的 `config.worktree` 仅在真实存在或 `.git/config` 启用 `extensions.worktreeConfig` 时
        //   视为必需项，避免标准 Git 仓库在 `--allow-git-write` 下被误锁死整个 `.git`。
        for git_dir in git_dir_targets {
            if is_symlink(&git_dir) {
                effective_cfg
                    .protected_mountpoint_pins
                    .retain(|p| p != &git_dir);
                for variant in expand_protected_path(canon_ws, git_dir) {
                    if variant.exists() && !existing_protected.contains(&variant) {
                        existing_protected.push(variant);
                    }
                }
                continue;
            }
            let worktree_cfg_path = git_dir.join("config.worktree");
            let worktree_cfg_required = crate::env::git_config_enables_worktree_config(&git_dir);
            let fail_closed_needed = self
                .config
                .protected_read_only_subpaths
                .iter()
                .filter(|p| p.starts_with(&git_dir) && *p != &git_dir)
                .any(|p| {
                    if is_symlink(p) {
                        return true;
                    }
                    if p.exists() {
                        return false;
                    }
                    if *p == worktree_cfg_path && !worktree_cfg_required {
                        return false;
                    }
                    true
                });
            if fail_closed_needed {
                effective_cfg
                    .protected_mountpoint_pins
                    .retain(|p| p != &git_dir);
                if !existing_protected.contains(&git_dir) {
                    existing_protected.push(git_dir);
                }
            }
        }

        Ok(PreparedBwrapMounts {
            existing_extra,
            existing_protected,
            effective_cfg,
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

        let prepared = self.prepare_bwrap_mounts()?;

        let mut denied_dirs = Vec::new();
        let mut denied_files = Vec::new();
        for path in &self.config.denied_read_paths {
            if let Ok(meta) = std::fs::metadata(path) {
                if meta.is_dir() {
                    denied_dirs.push(path.clone());
                } else {
                    // 涵盖普通文件、Unix Socket（docker.sock / dbus）、FIFO 等非目录节点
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
            &prepared.existing_extra,
            &prepared.existing_protected,
            &denied_dirs,
            &denied_files,
            &unset_env_keys,
            &prepared.effective_cfg,
            spec,
            allow_network,
        );

        let mut cmd = tokio::process::Command::new(&self.config.bwrap_path);
        cmd.args(&args);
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
    fn builds_bwrap_args_with_strict_mount_layering_and_hardening_flags() {
        let ws = Path::new("/workspace/repo");
        let cwd = Path::new("/workspace/repo/src");
        let extra = vec![
            PathBuf::from("/tmp"),
            PathBuf::from("/home/u/.cargo/registry"),
        ];
        let protected = vec![PathBuf::from("/workspace/repo/.git")];
        let mut env = BTreeMap::new();
        env.insert("FOO".to_owned(), "super-secret-value".to_owned());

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
        let tmpfs_pos = find_subsequence(
            &no_net,
            &[
                "--size",
                &DEFAULT_TMPFS_SIZE_BYTES.to_string(),
                "--tmpfs",
                "/tmp",
            ],
        )
        .unwrap();
        let bind_ws_pos =
            find_subsequence(&no_net, &["--bind", "/workspace/repo", "/workspace/repo"]).unwrap();
        let ro_git_pos = find_subsequence(
            &no_net,
            &["--ro-bind", "/workspace/repo/.git", "/workspace/repo/.git"],
        )
        .unwrap();

        assert!(ro_root_pos < tmpfs_pos);
        assert!(tmpfs_pos < bind_ws_pos);
        assert!(bind_ws_pos < ro_git_pos);
        // 隔离 /tmp 启用时，绝不把宿主 /tmp --bind 进沙箱
        assert!(find_subsequence(&no_net, &["--bind", "/tmp", "/tmp"]).is_none());
        assert!(no_net.contains(&"--unshare-net".to_owned()));
        assert!(no_net.contains(&"--unshare-pid".to_owned()));
        assert!(no_net.contains(&"--unshare-ipc".to_owned()));
        assert!(no_net.contains(&"--unshare-uts".to_owned()));
        assert!(find_subsequence(&no_net, &["--cap-drop", "ALL"]).is_some());
        assert!(no_net.contains(&"--proc".to_owned()));
        assert!(no_net.contains(&"--die-with-parent".to_owned()));
        assert!(no_net.contains(&"--new-session".to_owned()));
        assert!(find_subsequence(&no_net, &["--chdir", "/workspace/repo/src"]).is_some());
        // 不再使用 --setenv 泄露敏感环境变量值到 /proc/<pid>/cmdline
        assert!(!no_net.contains(&"--setenv".to_owned()));
        assert!(!no_net.contains(&"super-secret-value".to_owned()));
        assert!(find_subsequence(&no_net, &["--", "/bin/sh", "-c", "cargo test"]).is_some());

        let with_net: Vec<String> =
            build_bwrap_args(ws, cwd, &extra, &protected, &cfg, &spec, true)
                .into_iter()
                .map(|s| s.to_string_lossy().into_owned())
                .collect();
        assert!(!with_net.contains(&"--unshare-net".to_owned()));
    }

    #[test]
    fn read_only_workspace_mounts_workspace_ro_and_blocks_host_writes() {
        let ws = tempdir().unwrap();
        let cfg = BubblewrapConfig {
            read_only_workspace: true,
            ..BubblewrapConfig::default()
        };
        let sb = BubblewrapSandbox::new(ws.path(), cfg).unwrap();

        assert!(sb.write_file_atomic(Path::new("x.txt"), b"nope").is_err());
        assert!(
            sb.validate_path(Path::new("x.txt"), PathAccess::Write)
                .is_err()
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
        let ws_str = sb.guard.canonical_root().to_string_lossy().into_owned();
        assert!(find_subsequence(&args, &["--ro-bind", &ws_str, &ws_str]).is_some());
        assert!(find_subsequence(&args, &["--bind", &ws_str, &ws_str]).is_none());
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn git_worktree_file_and_mountpoint_pin_are_protected_in_bwrap_config() {
        let tmp = tempdir().unwrap();
        let main_git = tmp.path().join("main/.git");
        let wt_gitdir = main_git.join("worktrees/branch1");
        let wt_ws = tmp.path().join("wt_branch1");
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::create_dir_all(&wt_ws).unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            wt_ws.join(".git"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .unwrap();

        // 即使 allow_git_write = true，外部 worktree 的 gitdir/commondir 必须保持整目录只读，
        // 绝不得进入 protected_mountpoint_pins（防止 `--bind` 授予工作区外写权限！）
        let cfg = BubblewrapConfig {
            protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
            ..BubblewrapConfig::default()
        };
        let sb = BubblewrapSandbox::new(&wt_ws, cfg).unwrap();
        let canon_dot_git = std::fs::canonicalize(wt_ws.join(".git")).unwrap();
        let canon_gitdir = std::fs::canonicalize(&wt_gitdir).unwrap();
        let canon_main_git = std::fs::canonicalize(&main_git).unwrap();

        assert!(
            sb.config()
                .protected_read_only_subpaths
                .contains(&canon_dot_git)
        );
        assert!(
            sb.config()
                .protected_read_only_subpaths
                .contains(&canon_gitdir)
        );
        assert!(
            sb.config()
                .protected_read_only_subpaths
                .contains(&canon_main_git)
        );
        assert!(
            !sb.config()
                .protected_mountpoint_pins
                .contains(&canon_gitdir)
        );
        assert!(
            !sb.config()
                .protected_mountpoint_pins
                .contains(&canon_main_git)
        );

        let wt_spec = CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), "true".to_owned()],
            cwd: sb.guard.canonical_root().to_path_buf(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(5),
            allow_network: false,
        };
        let wt_prepared = sb.prepare_bwrap_mounts().unwrap();
        let wt_args: Vec<String> = build_bwrap_args(
            sb.guard.canonical_root(),
            sb.guard.canonical_root(),
            &wt_prepared.existing_extra,
            &wt_prepared.existing_protected,
            &wt_prepared.effective_cfg,
            &wt_spec,
            false,
        )
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
        let gitdir_str = canon_gitdir.to_string_lossy().into_owned();
        let main_git_str = canon_main_git.to_string_lossy().into_owned();
        assert!(find_subsequence(&wt_args, &["--bind", &gitdir_str, &gitdir_str]).is_none());
        assert!(find_subsequence(&wt_args, &["--bind", &main_git_str, &main_git_str]).is_none());
        assert!(find_subsequence(&wt_args, &["--ro-bind", &gitdir_str, &gitdir_str]).is_some());
        assert!(find_subsequence(&wt_args, &["--ro-bind", &main_git_str, &main_git_str]).is_some());

        // 普通标准 Git 仓库（含 hooks/config/info，无可选 config.worktree）在 allow_git_write = true 时：
        // 不得误触发整目录 fail-closed，且 `.git` 固定为独立 `--bind` 挂载点，hooks/config/info 为 `--ro-bind`
        let normal_ws = tempdir().unwrap();
        std::fs::create_dir_all(normal_ws.path().join(".git/hooks")).unwrap();
        std::fs::create_dir_all(normal_ws.path().join(".git/info")).unwrap();
        std::fs::write(normal_ws.path().join(".git/config"), "[core]\n").unwrap();
        let normal_sb = BubblewrapSandbox::new(
            normal_ws.path(),
            BubblewrapConfig {
                protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
                ..BubblewrapConfig::default()
            },
        )
        .unwrap();
        let canon_normal_git = normal_sb.guard.canonical_root().join(".git");
        let normal_prepared = normal_sb.prepare_bwrap_mounts().unwrap();
        assert!(
            !normal_prepared
                .existing_protected
                .contains(&canon_normal_git),
            "standard git repo without optional config.worktree must not fail-closed whole .git"
        );
        assert!(
            normal_prepared
                .effective_cfg
                .protected_mountpoint_pins
                .contains(&canon_normal_git)
        );
        assert!(
            normal_prepared
                .existing_protected
                .contains(&canon_normal_git.join("info"))
        );

        let spec = CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), "true".to_owned()],
            cwd: normal_sb.guard.canonical_root().to_path_buf(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(5),
            allow_network: false,
        };
        let args: Vec<String> = build_bwrap_args(
            normal_sb.guard.canonical_root(),
            normal_sb.guard.canonical_root(),
            &normal_prepared.existing_extra,
            &normal_prepared.existing_protected,
            &normal_prepared.effective_cfg,
            &spec,
            false,
        )
        .into_iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
        let git_str = canon_normal_git.to_string_lossy().into_owned();
        let hooks_str = canon_normal_git
            .join("hooks")
            .to_string_lossy()
            .into_owned();
        let info_str = canon_normal_git.join("info").to_string_lossy().into_owned();
        let pin_pos = find_subsequence(&args, &["--bind", &git_str, &git_str]).unwrap();
        let ro_hooks_pos = find_subsequence(&args, &["--ro-bind", &hooks_str, &hooks_str]).unwrap();
        let ro_info_pos = find_subsequence(&args, &["--ro-bind", &info_str, &info_str]).unwrap();
        assert!(pin_pos < ro_hooks_pos);
        assert!(pin_pos < ro_info_pos);
    }

    #[test]
    fn bwrap_fail_closes_when_worktree_config_extension_enabled_but_file_missing_or_hooks_symlinked()
     {
        // 1. 当 `.git/config` 显式启用 extensions.worktreeConfig 但缺少 config.worktree 时必须 fail-closed
        let ws = tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".git/hooks")).unwrap();
        std::fs::create_dir_all(ws.path().join(".git/info")).unwrap();
        std::fs::write(
            ws.path().join(".git/config"),
            "[core]\n[extensions]\n\tworktreeConfig = true\n",
        )
        .unwrap();
        let sb = BubblewrapSandbox::new(
            ws.path(),
            BubblewrapConfig {
                protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
                ..BubblewrapConfig::default()
            },
        )
        .unwrap();
        let prepared = sb.prepare_bwrap_mounts().unwrap();
        let canon_git = sb.guard.canonical_root().join(".git");
        assert!(prepared.existing_protected.contains(&canon_git));
        assert!(
            !prepared
                .effective_cfg
                .protected_mountpoint_pins
                .contains(&canon_git)
        );

        // 2. `.git/hooks` 为符号链接时必须 fail-closed 保护整个 `.git` 与符号链接目标
        let ws2 = tempdir().unwrap();
        let external_hooks = tempdir().unwrap();
        std::fs::create_dir_all(ws2.path().join(".git/info")).unwrap();
        std::fs::write(ws2.path().join(".git/config"), "[core]\n").unwrap();
        std::os::unix::fs::symlink(external_hooks.path(), ws2.path().join(".git/hooks")).unwrap();
        let sb2 = BubblewrapSandbox::new(
            ws2.path(),
            BubblewrapConfig {
                protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
                ..BubblewrapConfig::default()
            },
        )
        .unwrap();
        let prepared2 = sb2.prepare_bwrap_mounts().unwrap();
        let canon_git2 = sb2.guard.canonical_root().join(".git");
        let canon_ext_hooks = std::fs::canonicalize(external_hooks.path()).unwrap();
        assert!(prepared2.existing_protected.contains(&canon_git2));
        assert!(prepared2.existing_protected.contains(&canon_ext_hooks));

        // 3. `.git` 本身为符号链接时，可写工作区下必须 fail-closed 报错拒绝执行
        let ws3 = tempdir().unwrap();
        let ext_git = tempdir().unwrap();
        std::os::unix::fs::symlink(ext_git.path(), ws3.path().join(".git")).unwrap();
        let sb3 = BubblewrapSandbox::new(
            ws3.path(),
            BubblewrapConfig {
                protected_read_only_subpaths: crate::env::protected_git_subpaths(true),
                ..BubblewrapConfig::default()
            },
        )
        .unwrap();
        assert!(sb3.prepare_bwrap_mounts().is_err());
    }

    #[test]
    fn bwrap_pins_nested_writable_parent_directories_and_detects_old_bwrap_without_size() {
        // 1. 嵌套受保护路径的每个可写祖先目录都必须由浅入深固定为 `--bind` 挂载点
        let ws = Path::new("/workspace/repo");
        let protected = vec![PathBuf::from("/workspace/repo/a/b/secret.txt")];
        let spec = CommandSpec {
            program: "/bin/sh".to_owned(),
            args: vec!["-c".to_owned(), "true".to_owned()],
            cwd: ws.to_path_buf(),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(5),
            allow_network: false,
        };
        let cfg = BubblewrapConfig::default();
        let args: Vec<String> = build_bwrap_args(ws, ws, &[], &protected, &cfg, &spec, false)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let pin_a =
            find_subsequence(&args, &["--bind", "/workspace/repo/a", "/workspace/repo/a"]).unwrap();
        let pin_ab = find_subsequence(
            &args,
            &["--bind", "/workspace/repo/a/b", "/workspace/repo/a/b"],
        )
        .unwrap();
        let ro_secret = find_subsequence(
            &args,
            &[
                "--ro-bind",
                "/workspace/repo/a/b/secret.txt",
                "/workspace/repo/a/b/secret.txt",
            ],
        )
        .unwrap();
        assert!(pin_a < pin_ab);
        assert!(pin_ab < ro_secret);

        // 2. bwrap 版本解析与 `< 0.7.0` 自动禁用 `--size` 选项
        assert_eq!(
            bwrap_version_supports_tmpfs_size("bubblewrap 0.6.1"),
            Some(false)
        );
        assert_eq!(
            bwrap_version_supports_tmpfs_size("bubblewrap 0.7.0"),
            Some(true)
        );
        assert_eq!(
            bwrap_version_supports_tmpfs_size("bubblewrap 0.11.0"),
            Some(true)
        );
        assert_eq!(
            bwrap_version_supports_tmpfs_size("bubblewrap 1.0.0"),
            Some(true)
        );
        assert_eq!(bwrap_version_supports_tmpfs_size("unknown"), None);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let tmp = tempdir().unwrap();
            let ws_dir = tmp.path().join("ws");
            std::fs::create_dir_all(&ws_dir).unwrap();
            let fake_bwrap = tmp.path().join("fake-bwrap-0.6.1");
            std::fs::write(&fake_bwrap, "#!/bin/sh\necho 'bubblewrap 0.6.1'\n").unwrap();
            std::fs::set_permissions(&fake_bwrap, std::fs::Permissions::from_mode(0o755)).unwrap();

            let sb = BubblewrapSandbox::new(
                &ws_dir,
                BubblewrapConfig {
                    bwrap_path: fake_bwrap,
                    ..BubblewrapConfig::default()
                },
            )
            .unwrap();
            assert!(!sb.config().supports_tmpfs_size);

            let old_args: Vec<String> = build_bwrap_args_with_hardening(
                sb.guard.canonical_root(),
                sb.guard.canonical_root(),
                &[],
                &[],
                &[PathBuf::from("/home/u/.ssh")],
                &[],
                &[],
                sb.config(),
                &spec,
                false,
            )
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
            assert!(!old_args.contains(&"--size".to_owned()));
            assert!(find_subsequence(&old_args, &["--tmpfs", "/tmp"]).is_some());
            assert!(find_subsequence(&old_args, &["--tmpfs", "/home/u/.ssh"]).is_some());
        }
    }

    #[test]
    fn default_linux_masks_cover_runtime_dir_and_control_sockets() {
        let ws = Path::new("/workspace/repo");
        let masks = default_linux_runtime_and_socket_masks(
            ws,
            Some(1000),
            Some(Path::new("/run/user/1000")),
        );
        assert!(masks.contains(&PathBuf::from("/run/user/1000")));
        assert!(masks.contains(&PathBuf::from("/run/docker.sock")));
        assert!(masks.contains(&PathBuf::from("/run/podman/podman.sock")));
        assert!(masks.contains(&PathBuf::from("/run/dbus/system_bus_socket")));
    }

    #[test]
    fn extra_read_only_paths_are_mounted_ro_after_isolated_tmp() {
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
    fn bwrap_hardening_masks_secret_dirs_with_size_cap_and_omits_setenv() {
        let ws = Path::new("/workspace/repo");
        let extra = vec![PathBuf::from("/home/u/.cargo/registry")];
        let protected = vec![
            PathBuf::from("/workspace/repo/.git/hooks"),
            PathBuf::from("/workspace/repo/.git/config"),
        ];
        let denied_dirs = vec![
            PathBuf::from("/home/u/.ssh"),
            PathBuf::from("/run/user/1000"),
        ];
        let denied_files = vec![
            PathBuf::from("/home/u/.medal/auth.json"),
            PathBuf::from("/var/run/docker.sock"),
        ];
        let unset_env = vec![
            "ANTHROPIC_API_KEY".to_owned(),
            "AWS_SECRET_ACCESS_KEY".to_owned(),
        ];
        let mut env = BTreeMap::new();
        env.insert("SAFE_VAR".to_owned(), "secret-in-env".to_owned());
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
        let mask_size = DEFAULT_MASK_TMPFS_SIZE_BYTES.to_string();
        let ssh_pos =
            find_subsequence(&args, &["--size", &mask_size, "--tmpfs", "/home/u/.ssh"]).unwrap();
        let run_user_pos =
            find_subsequence(&args, &["--size", &mask_size, "--tmpfs", "/run/user/1000"]).unwrap();
        let auth_pos = find_subsequence(
            &args,
            &["--ro-bind", "/dev/null", "/home/u/.medal/auth.json"],
        )
        .unwrap();
        let docker_pos =
            find_subsequence(&args, &["--ro-bind", "/dev/null", "/var/run/docker.sock"]).unwrap();
        assert!(ssh_pos > rw_pos);
        assert!(run_user_pos > rw_pos);
        assert!(auth_pos > rw_pos);
        assert!(docker_pos > rw_pos);

        assert!(find_subsequence(&args, &["--unsetenv", "ANTHROPIC_API_KEY"]).is_some());
        assert!(!args.contains(&"--setenv".to_owned()));
        assert!(!args.contains(&"secret-in-env".to_owned()));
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
