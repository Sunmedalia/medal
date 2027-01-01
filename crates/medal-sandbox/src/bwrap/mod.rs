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

mod args;
mod discovery;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::sync::Arc;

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
use crate::landlock::DEFAULT_BLOCKED_SECCOMP_SYSCALLS;
use crate::linux_helper::resolve_builtin_linux_helper;
use crate::path_guard::WorkspacePathGuard;
use crate::process::ResourceLimits;

use args::is_strictly_within_any_writable;

pub use args::{
    build_bwrap_args, build_bwrap_args_with_hardening, default_linux_runtime_and_socket_masks,
};
pub(crate) use discovery::probe_bwrap_tmpfs_size_support;
pub use discovery::{
    BwrapHealth, BwrapSource, ResolvedBwrap, bwrap_version_supports_tmpfs_size, find_bwrap_binary,
    managed_bwrap_path, probe_bwrap_health, resolve_bwrap_binary,
};

/// 显式覆盖 Linux `bwrap` / `medal-bwrap` 二进制路径的环境变量名。
pub const BWRAP_PATH_ENV: &str = "MEDAL_BWRAP_PATH";

/// 由 `medal` 安装脚本或 `medal sandbox install` 托管的静态 Bubblewrap 文件名。
pub const MANAGED_BWRAP_FILENAME: &str = "medal-bwrap";

/// 默认沙箱隔离 `/tmp` tmpfs 大小上限（256 MiB）。
pub const DEFAULT_TMPFS_SIZE_BYTES: u64 = 256 * 1024 * 1024;

/// 默认敏感目录遮蔽 `--tmpfs` 大小上限（64 KiB，防止向遮蔽目录狂写耗尽宿主内存）。
pub const DEFAULT_MASK_TMPFS_SIZE_BYTES: u64 = 64 * 1024;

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
    /// 从默认敏感拒读清单中显式豁免允许只读访问的路径（如 `~/.kube`、`~/.docker/config.json`）。
    pub allow_read_paths: Vec<PathBuf>,
    /// 显式允许挂载并连接的宿主机 Unix Domain Socket 路径（如 `/var/run/docker.sock`；只读工作区模式下忽略）。
    pub allow_unix_sockets: Vec<PathBuf>,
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
    /// 是否在 `bwrap` 命名空间内部叠加内置 Seccomp-BPF 系统调用过滤（默认 `true`，仅当存在内置自派发执行器时启用）。
    pub apply_seccomp: bool,
    /// Seccomp-BPF 阻断的高危系统调用名称列表。
    pub blocked_syscalls: Vec<String>,
    /// 内置单二进制自派发执行器路径（用于 `bwrap` 内 Seccomp-BPF 与 `--unshare-net` 代理桥接）。
    pub builtin_helper_binary: Option<PathBuf>,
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
            protected_read_only_subpaths: default_protected_workspace_subpaths(false),
            protected_mountpoint_pins: Vec::new(),
            denied_read_paths: Vec::new(),
            allow_read_paths: Vec::new(),
            allow_unix_sockets: Vec::new(),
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
            apply_seccomp: true,
            blocked_syscalls: DEFAULT_BLOCKED_SECCOMP_SYSCALLS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            builtin_helper_binary: resolve_builtin_linux_helper(),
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
    #[allow(clippy::too_many_lines)]
    pub fn new(
        workspace_root: impl AsRef<Path>,
        mut config: BubblewrapConfig,
    ) -> Result<Self, SandboxError> {
        let base_guard = WorkspacePathGuard::new(workspace_root)?;
        let canon_ws = base_guard.canonical_root().to_path_buf();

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
                    // 禁止把工作区内路径（尤其是 `.git/hooks`）经 `allow_unix_sockets` 重挂覆盖只读保护
                    if sock.starts_with(&canon_ws) {
                        continue;
                    }
                    if !normalized_sockets.contains(&sock) {
                        normalized_sockets.push(sock);
                    }
                }
            }
        }
        config.allow_unix_sockets = normalized_sockets;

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
            if config.allow_unix_sockets.contains(&resolved) && args::is_host_unix_socket(&resolved)
            {
                continue;
            }
            if !denied_reads.contains(&resolved) {
                denied_reads.push(resolved);
            }
        }

        // 仅将不包裹工作区且不等于/包裹任何敏感拒读目录的额外只读根加入 WorkspacePathGuard
        // （保留 `~/.claude/skills/<name>` 供进程内只读访问，拦截 `$HOME`/`~/.claude`/`~/.medal`/`~/.ssh`）。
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

        // 额外只读根目录（如位于 `/tmp` 下的 spill_dir 或外部 skill 目录）同步叠加 `--ro-bind`，
        // 使其在隔离 `/tmp` tmpfs 或可写目录之上仍清晰只读可见；
        // 若某外部只读根位于敏感拒读目录内（例如 `~/.claude/skills/<name>` 位于 `~/.claude` 下）
        // 或包裹工作区/可写根目录（如 `/tmp` 本身），则仅保留在 `WorkspacePathGuard` 供进程内使用，不向子进程挂载。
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
        Ok(Self { guard, config })
    }

    /// 返回绑定到当前沙箱的配置只读引用。
    pub const fn config(&self) -> &BubblewrapConfig {
        &self.config
    }
}

#[async_trait]
impl ExecutionSandbox for BubblewrapSandbox {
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
            "loopback": false,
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

    #[cfg(target_os = "linux")]
    async fn exec(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        let (cmd, _proxy_bridge) = self.build_bwrap_command(&spec)?;
        crate::process::run_command(cmd, spec.timeout, cancel).await
    }

    #[cfg(target_os = "linux")]
    async fn exec_streaming(
        &self,
        spec: CommandSpec,
        cancel: CancellationToken,
        on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
    ) -> Result<CommandOutput, SandboxError> {
        let (cmd, _proxy_bridge) = self.build_bwrap_command(&spec)?;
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
        let (cmd, _proxy_bridge) = self.build_bwrap_command(&spec)?;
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
    #[allow(clippy::too_many_lines)]
    fn build_bwrap_command(
        &self,
        spec: &CommandSpec,
    ) -> Result<
        (
            tokio::process::Command,
            Option<crate::linux_helper::HostProxyUdsBridge>,
        ),
        SandboxError,
    > {
        let safe_cwd = self.guard.validate(&spec.cwd, PathAccess::Read)?;
        if spec.bypass_sandbox {
            if self.config.read_only_workspace {
                return Err(SandboxError::ExecutionFailed {
                    message: "sandbox bypass is disabled in read-only workspace mode".to_owned(),
                });
            }
            let (program, prog_args) = self
                .config
                .resource_limits
                .wrap_command(&spec.program, &spec.args);
            let mut cmd = tokio::process::Command::new(&program);
            cmd.args(&prog_args).current_dir(safe_cwd);
            crate::env::apply_bypass_env_clear(&mut cmd, &self.config.env_policy, &spec.env);
            return Ok((cmd, None));
        }

        let allow_network = self
            .config
            .allow_network_override
            .unwrap_or(spec.allow_network);

        let prepared = self.prepare_bwrap_mounts_for_spec(spec)?;

        let mut denied_dirs = Vec::new();
        let mut denied_files = Vec::new();
        for path in &prepared.effective_denied_reads {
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

        let proxy_bridge = if !allow_network
            && let Some(host_proxy_port) = spec.sandbox_overrides.local_proxy_port
            && prepared.effective_cfg.builtin_helper_binary.is_some()
        {
            Some(crate::linux_helper::HostProxyUdsBridge::start(
                host_proxy_port,
            )?)
        } else {
            None
        };

        let args = args::build_bwrap_args_with_hardening_and_bridge(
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
            proxy_bridge
                .as_ref()
                .map(crate::linux_helper::HostProxyUdsBridge::socket_path),
        )?;

        let mut cmd = tokio::process::Command::new(&self.config.bwrap_path);
        cmd.args(&args);
        crate::env::apply_scrubbed_env_clear_for_network(
            &mut cmd,
            &self.config.env_policy,
            &spec.env,
            allow_network,
        );
        Ok((cmd, proxy_bridge))
    }
}
