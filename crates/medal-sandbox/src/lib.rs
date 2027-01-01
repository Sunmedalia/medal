//! `medal` 的工作区路径边界防护与操作系统级进程沙箱实现（Layer 2）。
//!
//! # 设计定位
//! 本 crate 向内实现 `medal_core::ExecutionSandbox` Port Trait，同时严格遵守工作空间
//! `#![forbid(unsafe_code)]` 安全门禁：
//! - [`WorkspacePathGuard`]：规范化校验所有读写路径（防 `..` 与符号链接越界逃逸），并在 Unix
//!   平台上基于目录文件描述符（`openat` + `O_NOFOLLOW`）提供防 TOCTOU 的安全读写；
//! - [`SeatbeltSandbox`]：在 macOS 上通过 `/usr/bin/sandbox-exec` 施加 `(deny default)` 最小授权
//!   白名单策略，收敛文件写入、保护 `.git`（含 APFS 大小写与 worktree）并封堵高危 Mach/AppleEvent；
//! - [`BubblewrapSandbox`]：在 Linux 上通过 `bwrap` 实现根文件系统只读、隔离 `--tmpfs /tmp`、
//!   `--unshare-ipc`/`--unshare-uts`/`--cap-drop ALL`、控制 socket 遮蔽及 `.git` 只读/挂载点固定；
//! - [`NoopSandbox`]：保留工作区路径校验与进程组超时/取消强杀，适用于其他平台或轻量测试环境。

pub mod bwrap;
pub mod env;
pub mod landlock;
pub mod linux_helper;
pub mod noop;
pub mod path_guard;
pub mod process;
pub mod proxy;
pub mod seatbelt;
pub mod windows;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use medal_core::{ExecutionSandbox, SandboxError};

pub use bwrap::{
    BWRAP_PATH_ENV, BubblewrapConfig, BubblewrapSandbox, BwrapHealth, BwrapSource,
    DEFAULT_MASK_TMPFS_SIZE_BYTES, DEFAULT_TMPFS_SIZE_BYTES, MANAGED_BWRAP_FILENAME, ResolvedBwrap,
    build_bwrap_args, build_bwrap_args_with_hardening, default_linux_runtime_and_socket_masks,
    find_bwrap_binary, managed_bwrap_path, probe_bwrap_health, resolve_bwrap_binary,
};
pub use env::{
    DEFAULT_LLM_API_KEY_ENV_VARS, DEFAULT_SCRUBBED_ENV_VARS, SandboxEnvPolicy,
    apply_bypass_env_clear, default_denied_read_paths, default_dev_cache_paths,
    default_protected_workspace_subpaths, expand_allow_read_paths, expand_host_socket_paths,
    normalize_extra_writable_path, protected_git_subpaths, protected_workspace_control_subpaths,
};
pub use landlock::{
    DEFAULT_BLOCKED_SECCOMP_SYSCALLS, LANDLOCK_HELPER_ENV, LandlockConfig, LandlockProbe,
    LandlockSandbox, probe_landlock_support,
};
pub use linux_helper::{
    LINUX_SANDBOX_HELPER_ARG, LinuxSandboxExecPlan, SANDBOX_PROXY_UDS_MOUNT_PATH,
    SeccompNetworkMode, build_self_helper_args, current_exe_supports_linux_helper,
    is_linux_sandbox_helper_invocation, maybe_run_linux_sandbox_helper_from_env,
    parse_helper_invocation, register_current_exe_as_linux_helper, resolve_builtin_linux_helper,
    run_linux_sandbox_helper,
};
pub use noop::NoopSandbox;
pub use path_guard::WorkspacePathGuard;
pub use process::{ResourceLimits, run_command_with_io, wrap_command_in_pty};
pub use proxy::{
    DEFAULT_DEV_ALLOWED_DOMAINS, DomainAllowlistPolicy, DomainProxySandbox, LocalDomainProxy,
    domain_rule_matches, is_blocked_ip, normalize_hostname,
};
pub use seatbelt::{
    SEATBELT_BINARY_PATH, SeatbeltConfig, SeatbeltHealth, SeatbeltProfileSpec, SeatbeltSandbox,
    build_seatbelt_profile, build_seatbelt_profile_full, build_seatbelt_profile_with_options,
    probe_seatbelt_health, try_build_seatbelt_profile, try_build_seatbelt_profile_spec,
    try_build_seatbelt_profile_with_overrides,
};
pub use windows::{
    WindowsSandbox, WindowsSandboxConfig, WindowsShellKind, build_windows_shell_invocation,
};

/// 跨平台 OS 沙箱装配参数（统一控制只读工作区、只读白名单、可写缓存、Git 写保护、Loopback、资源限额与环境变量脱敏）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SandboxOptions {
    /// 工作区外允许工具只读访问的额外根目录（如会话 `spill_dir`）。
    pub read_only_roots: Vec<PathBuf>,
    /// 额外拒绝沙箱子进程读写的宿主机路径（如自定义 `session_dir`）。
    pub denied_read_paths: Vec<PathBuf>,
    /// 除工作区与受控临时目录外额外允许写入的目录（在 `read_only_workspace == true` 时被忽略）。
    pub extra_writable_paths: Vec<PathBuf>,
    /// 从默认敏感拒读清单中显式豁免允许只读访问的路径（如 `~/.kube`、`~/.docker/config.json`）。
    pub allow_read_paths: Vec<PathBuf>,
    /// 显式允许出站连接的宿主机 Unix Domain Socket 路径（如 `/var/run/docker.sock`；只读工作区模式下忽略）。
    pub allow_unix_sockets: Vec<PathBuf>,
    /// 是否允许写入 `.git` 目录（默认 `false`；即便为 `true` 仍硬保护 `.git/hooks`、`.git/config` 与 worktree `.git` 文件）。
    pub allow_git_write: bool,
    /// 在阻断外网（`allow_network == false`）时是否允许访问本地回环地址（默认 `false`；
    /// macOS Seatbelt 按需放行 `localhost:*`，Linux `bwrap` 的 `--unshare-net` 仅拥有隔离命名空间内部回环，绝不穿透宿主回环）。
    pub allow_loopback: bool,
    /// 是否自动将宿主机已存在的常见构建缓存目录（Cargo/Go/npm/XDG 缓存）加入可写路径（默认 `false`，需显式开启以防污染宿主缓存）。
    pub include_dev_caches: bool,
    /// 是否将工作区以 OS 级只读模式挂载/保护（对应 `--sandbox read-only`，默认 `false`）。
    pub read_only_workspace: bool,
    /// 子进程资源限额配置（默认全关闭，按需开启以防误伤常规编译工具链）。
    pub resource_limits: ResourceLimits,
    /// 子进程环境变量脱敏策略。
    pub env_policy: SandboxEnvPolicy,
    /// 可选受控网络域名白名单（如 `crates.io`、`registry.npmjs.org`、`pypi.org`），配合 [`LocalDomainProxy`] 使用。
    pub allowed_domains: Vec<String>,
}

/// 根据当前宿主平台自动选择最合适的默认 [`ExecutionSandbox`] 实现：
/// - macOS 且 `/usr/bin/sandbox-exec` 可用时启用 [`SeatbeltSandbox`]；
/// - Linux 且探测到 `bwrap` / `medal-bwrap` 可执行文件时启用 [`BubblewrapSandbox`]；
/// - 缺少系统沙箱时返回错误，调用方必须显式选择 [`NoopSandbox`]。
pub fn default_sandbox_for_platform(
    workspace_root: &Path,
) -> Result<Arc<dyn ExecutionSandbox>, SandboxError> {
    default_sandbox_for_platform_with_options(workspace_root, SandboxOptions::default())
}

/// 同 [`default_sandbox_for_platform`]，同时注册只允许 `PathAccess::Read` 的受控根目录（如会话 `spill_dir`）。
pub fn default_sandbox_for_platform_with_read_only_roots(
    workspace_root: &Path,
    read_only_roots: Vec<PathBuf>,
) -> Result<Arc<dyn ExecutionSandbox>, SandboxError> {
    default_sandbox_for_platform_with_options(
        workspace_root,
        SandboxOptions {
            read_only_roots,
            ..SandboxOptions::default()
        },
    )
}

/// 同 [`default_sandbox_for_platform`]，接受完整的 [`SandboxOptions`] 加固与实用化策略。
pub fn default_sandbox_for_platform_with_options(
    workspace_root: &Path,
    options: SandboxOptions,
) -> Result<Arc<dyn ExecutionSandbox>, SandboxError> {
    #[cfg(target_os = "macos")]
    let binary = Some(PathBuf::from(SEATBELT_BINARY_PATH)).filter(|p| p.is_file());
    #[cfg(target_os = "linux")]
    let binary = resolve_bwrap_binary()?.map(|resolved| resolved.path);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let binary = None;

    build_platform_sandbox(workspace_root, binary, options)
}

fn wrap_with_domain_proxy_if_configured(
    inner: Arc<dyn ExecutionSandbox>,
    allowed_domains: Vec<String>,
) -> Arc<dyn ExecutionSandbox> {
    if allowed_domains.is_empty() {
        inner
    } else {
        Arc::new(DomainProxySandbox::new(
            inner,
            DomainAllowlistPolicy::from_domains(allowed_domains),
        ))
    }
}

fn build_fallback_sandbox(
    workspace_root: &Path,
    options: SandboxOptions,
    unavailable: impl FnOnce() -> SandboxError,
) -> Result<Arc<dyn ExecutionSandbox>, SandboxError> {
    #[cfg(target_os = "linux")]
    {
        // Docker / K8s 等无 CLONE_NEWUSER 环境下自动降级到 Landlock + Seccomp 沙箱
        let probe = probe_landlock_support();
        if probe.is_usable() {
            let allowed_domains = options.allowed_domains;
            let effective_allow_git_write = options.allow_git_write && !options.read_only_workspace;
            let protected_subpaths =
                default_protected_workspace_subpaths(effective_allow_git_write);
            let mut cfg = LandlockConfig {
                read_only_workspace: options.read_only_workspace,
                extra_read_only_paths: options.read_only_roots,
                protected_read_only_subpaths: protected_subpaths,
                denied_read_paths: options.denied_read_paths,
                allow_read_paths: options.allow_read_paths,
                allow_unix_sockets: if options.read_only_workspace {
                    Vec::new()
                } else {
                    options.allow_unix_sockets
                },
                helper_binary: probe.helper_binary,
                env_policy: options.env_policy,
                resource_limits: options.resource_limits,
                ..LandlockConfig::default()
            };
            if !options.read_only_workspace {
                for p in &options.extra_writable_paths {
                    if let Some(norm) = normalize_extra_writable_path(p, workspace_root)
                        && !cfg.extra_writable_paths.contains(&norm)
                    {
                        cfg.extra_writable_paths.push(norm);
                    }
                }
            }
            let inner: Arc<dyn ExecutionSandbox> =
                Arc::new(LandlockSandbox::new(workspace_root, cfg)?);
            return Ok(wrap_with_domain_proxy_if_configured(inner, allowed_domains));
        }
    }
    #[cfg(target_os = "windows")]
    {
        let allowed_domains = options.allowed_domains;
        let effective_allow_git_write = options.allow_git_write && !options.read_only_workspace;
        let cfg = WindowsSandboxConfig {
            read_only_workspace: options.read_only_workspace,
            extra_read_only_paths: options.read_only_roots,
            protected_read_only_subpaths: default_protected_workspace_subpaths(
                effective_allow_git_write,
            ),
            env_policy: options.env_policy,
            ..WindowsSandboxConfig::default()
        };
        let inner: Arc<dyn ExecutionSandbox> = Arc::new(WindowsSandbox::new(workspace_root, cfg)?);
        return Ok(wrap_with_domain_proxy_if_configured(inner, allowed_domains));
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    let _ = (workspace_root, options);
    #[allow(unreachable_code)]
    Err(unavailable())
}

fn build_platform_sandbox(
    workspace_root: &Path,
    binary: Option<PathBuf>,
    options: SandboxOptions,
) -> Result<Arc<dyn ExecutionSandbox>, SandboxError> {
    let unavailable = || SandboxError::Unsupported {
        message: format!(
            "OS sandbox unavailable for '{}' on {}. On Linux run 'medal sandbox install', install system bubblewrap (bwrap), or set {BWRAP_PATH_ENV}; on macOS use built-in {SEATBELT_BINARY_PATH}. Only use --no-sandbox for a trusted workspace.",
            workspace_root.display(),
            std::env::consts::OS
        ),
    };
    let Some(path) = binary else {
        return build_fallback_sandbox(workspace_root, options, unavailable);
    };
    let allowed_domains = options.allowed_domains;
    let effective_allow_git_write = options.allow_git_write && !options.read_only_workspace;
    let protected_subpaths = default_protected_workspace_subpaths(effective_allow_git_write);
    let dev_caches = if options.include_dev_caches && !options.read_only_workspace {
        default_dev_cache_paths()
    } else {
        Vec::new()
    };
    let normalized_extra: Vec<PathBuf> = if options.read_only_workspace {
        Vec::new()
    } else {
        options
            .extra_writable_paths
            .iter()
            .filter_map(|p| normalize_extra_writable_path(p, workspace_root))
            .collect()
    };

    match std::env::consts::OS {
        "macos" => {
            let default_seatbelt = SeatbeltConfig::default();
            let mut cfg = SeatbeltConfig {
                read_only_workspace: options.read_only_workspace,
                extra_writable_paths: if options.read_only_workspace {
                    Vec::new()
                } else {
                    default_seatbelt.extra_writable_paths
                },
                extra_read_only_paths: options.read_only_roots,
                protected_read_only_subpaths: protected_subpaths,
                protected_no_unlink_paths: if effective_allow_git_write {
                    vec![PathBuf::from(".git")]
                } else {
                    Vec::new()
                },
                denied_read_paths: options.denied_read_paths,
                allow_read_paths: options.allow_read_paths,
                allow_unix_sockets: if options.read_only_workspace {
                    Vec::new()
                } else {
                    options.allow_unix_sockets
                },
                // 配置了域名白名单代理时由 DomainProxySandbox 向单次 CommandSpec 注入精确端口
                // `local_proxy_port`，Seatbelt 仅放行该精确回环端口，不再宽泛放行整个 `localhost:*`。
                allow_loopback: options.allow_loopback,
                env_policy: options.env_policy,
                resource_limits: options.resource_limits,
                ..default_seatbelt
            };
            for dir in dev_caches.into_iter().chain(normalized_extra) {
                if !cfg.extra_writable_paths.contains(&dir) {
                    cfg.extra_writable_paths.push(dir);
                }
            }
            let inner: Arc<dyn ExecutionSandbox> =
                Arc::new(SeatbeltSandbox::new(workspace_root, cfg)?);
            Ok(wrap_with_domain_proxy_if_configured(inner, allowed_domains))
        }
        "linux" => {
            let mut cfg = BubblewrapConfig {
                bwrap_path: path,
                read_only_workspace: options.read_only_workspace,
                extra_read_only_paths: options.read_only_roots,
                protected_read_only_subpaths: protected_subpaths,
                protected_mountpoint_pins: if effective_allow_git_write {
                    vec![PathBuf::from(".git")]
                } else {
                    Vec::new()
                },
                denied_read_paths: options.denied_read_paths,
                allow_read_paths: options.allow_read_paths,
                allow_unix_sockets: if options.read_only_workspace {
                    Vec::new()
                } else {
                    options.allow_unix_sockets
                },
                env_policy: options.env_policy,
                resource_limits: options.resource_limits,
                ..BubblewrapConfig::default()
            };
            for dir in dev_caches.into_iter().chain(normalized_extra) {
                if !cfg.extra_writable_paths.contains(&dir) {
                    cfg.extra_writable_paths.push(dir);
                }
            }
            let inner: Arc<dyn ExecutionSandbox> =
                Arc::new(BubblewrapSandbox::new(workspace_root, cfg)?);
            Ok(wrap_with_domain_proxy_if_configured(inner, allowed_domains))
        }
        _ => Err(unavailable()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_os_backend_never_falls_back_to_noop() {
        let ws = tempfile::tempdir().unwrap();
        let res = build_platform_sandbox(ws.path(), None, SandboxOptions::default());
        #[cfg(target_os = "linux")]
        if probe_landlock_support().is_usable() {
            // Linux 在无 bwrap 且内核支持 Landlock 时允许降级到真实 Landlock 内核沙箱，而非 Noop
            assert!(res.is_ok(), "expected Landlock fallback when usable");
            assert!(NoopSandbox::new(ws.path()).is_ok());
            return;
        }
        #[cfg(target_os = "windows")]
        {
            assert!(res.is_ok(), "expected WindowsSandbox fallback on Windows");
            assert!(NoopSandbox::new(ws.path()).is_ok());
            return;
        }
        #[allow(unreachable_code)]
        {
            assert!(matches!(res, Err(SandboxError::Unsupported { .. })));
            assert!(NoopSandbox::new(ws.path()).is_ok());
        }
    }

    #[test]
    fn sandbox_options_default_is_tightened() {
        let opts = SandboxOptions::default();
        assert!(!opts.allow_git_write);
        assert!(!opts.allow_loopback);
        assert!(!opts.include_dev_caches);
        assert!(!opts.read_only_workspace);
        assert!(!opts.resource_limits.is_active());
    }
}
