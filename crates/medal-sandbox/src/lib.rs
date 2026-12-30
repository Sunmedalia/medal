//! `medal` 的工作区路径边界防护与操作系统级进程沙箱实现（Layer 2）。
//!
//! # 设计定位
//! 本 crate 向内实现 `medal_core::ExecutionSandbox` Port Trait，同时严格遵守工作空间
//! `#![forbid(unsafe_code)]` 安全门禁：
//! - [`WorkspacePathGuard`]：规范化校验所有读写路径（防 `..` 与符号链接越界逃逸）；
//! - [`SeatbeltSandbox`]：在 macOS 上通过 `/usr/bin/sandbox-exec` 强制收敛文件写入仅限
//!   工作区及受控临时目录，保护工作区内 `.git` 只读，并按需完全阻断网络访问；
//! - [`BubblewrapSandbox`]：在 Linux 上通过 `bwrap` 实现根文件系统只读、工作区可写、
//!   `.git` 只读叠加挂载，以及网络/PID 命名空间隔离（零 `unsafe`）；
//! - [`NoopSandbox`]：保留工作区路径校验与进程超时/取消强杀，适用于其他平台或轻量测试环境。

pub mod bwrap;
pub mod env;
pub mod landlock;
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
    MANAGED_BWRAP_FILENAME, ResolvedBwrap, build_bwrap_args, build_bwrap_args_with_hardening,
    find_bwrap_binary, managed_bwrap_path, probe_bwrap_health, resolve_bwrap_binary,
};
pub use env::{
    DEFAULT_SCRUBBED_ENV_VARS, SandboxEnvPolicy, default_denied_read_paths,
    default_dev_cache_paths, normalize_extra_writable_path, protected_git_subpaths,
};
pub use landlock::{
    DEFAULT_BLOCKED_SECCOMP_SYSCALLS, LANDLOCK_HELPER_ENV, LandlockConfig, LandlockProbe,
    LandlockSandbox, probe_landlock_support,
};
pub use noop::NoopSandbox;
pub use path_guard::WorkspacePathGuard;
pub use process::{run_command_with_io, wrap_command_in_pty};
pub use proxy::{
    DEFAULT_DEV_ALLOWED_DOMAINS, DomainAllowlistPolicy, DomainProxySandbox, LocalDomainProxy,
    domain_rule_matches, is_blocked_ip, normalize_hostname,
};
pub use seatbelt::{
    SeatbeltConfig, SeatbeltSandbox, build_seatbelt_profile, build_seatbelt_profile_full,
    build_seatbelt_profile_with_options,
};
pub use windows::{
    WindowsSandbox, WindowsSandboxConfig, WindowsShellKind, build_windows_shell_invocation,
};

/// 跨平台 OS 沙箱装配参数（统一控制只读白名单、可写缓存、Git 写保护、Loopback 与环境变量脱敏）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxOptions {
    /// 工作区外允许工具只读访问的额外根目录（如会话 `spill_dir`）。
    pub read_only_roots: Vec<PathBuf>,
    /// 除工作区与系统临时目录外额外允许写入的目录。
    pub extra_writable_paths: Vec<PathBuf>,
    /// 是否允许写入 `.git` 目录（默认 `false`；即便为 `true` 仍硬保护 `.git/hooks` 与 `.git/config`）。
    pub allow_git_write: bool,
    /// 在阻断外网时是否允许访问本地回环地址（macOS Seatbelt 生效；Linux `bwrap` 仍保持 `--unshare-net`）。
    pub allow_loopback: bool,
    /// 是否自动将宿主机已存在的常见构建缓存目录（Cargo/Go/npm/XDG 缓存）加入可写路径。
    pub include_dev_caches: bool,
    /// 子进程环境变量脱敏策略。
    pub env_policy: SandboxEnvPolicy,
    /// 可选受控网络域名白名单（如 `crates.io`、`registry.npmjs.org`、`pypi.org`），配合 [`LocalDomainProxy`] 使用。
    pub allowed_domains: Vec<String>,
}

impl Default for SandboxOptions {
    fn default() -> Self {
        Self {
            read_only_roots: Vec::new(),
            extra_writable_paths: Vec::new(),
            allow_git_write: false,
            allow_loopback: true,
            include_dev_caches: true,
            env_policy: SandboxEnvPolicy::default(),
            allowed_domains: Vec::new(),
        }
    }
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
    let binary = Some(PathBuf::from("/usr/bin/sandbox-exec")).filter(|p| p.is_file());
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
            let protected_subpaths = protected_git_subpaths(options.allow_git_write);
            let mut cfg = LandlockConfig {
                extra_read_only_paths: options.read_only_roots,
                protected_read_only_subpaths: protected_subpaths,
                helper_binary: probe.helper_binary,
                env_policy: options.env_policy,
                ..LandlockConfig::default()
            };
            for p in &options.extra_writable_paths {
                if let Some(norm) = normalize_extra_writable_path(p, workspace_root)
                    && !cfg.extra_writable_paths.contains(&norm)
                {
                    cfg.extra_writable_paths.push(norm);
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
        let cfg = WindowsSandboxConfig {
            extra_read_only_paths: options.read_only_roots,
            protected_read_only_subpaths: protected_git_subpaths(options.allow_git_write),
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
            "OS sandbox unavailable for '{}' on {}. On Linux run 'medal sandbox install', install system bubblewrap (bwrap), or set {BWRAP_PATH_ENV}; on macOS use built-in /usr/bin/sandbox-exec. Only use --no-sandbox for a trusted workspace.",
            workspace_root.display(),
            std::env::consts::OS
        ),
    };
    let Some(path) = binary else {
        return build_fallback_sandbox(workspace_root, options, unavailable);
    };
    let allowed_domains = options.allowed_domains;
    let protected_subpaths = protected_git_subpaths(options.allow_git_write);
    let dev_caches = if options.include_dev_caches {
        default_dev_cache_paths()
    } else {
        Vec::new()
    };
    let normalized_extra: Vec<PathBuf> = options
        .extra_writable_paths
        .iter()
        .filter_map(|p| normalize_extra_writable_path(p, workspace_root))
        .collect();

    match std::env::consts::OS {
        "macos" => {
            let mut cfg = SeatbeltConfig {
                extra_read_only_paths: options.read_only_roots,
                protected_read_only_subpaths: protected_subpaths,
                protected_no_unlink_paths: if options.allow_git_write {
                    vec![PathBuf::from(".git")]
                } else {
                    Vec::new()
                },
                // 配置了域名白名单代理时必须放行本地 Loopback，以便沙箱子进程仅经本机代理受控访问白名单域名
                allow_loopback: options.allow_loopback || !allowed_domains.is_empty(),
                env_policy: options.env_policy,
                ..SeatbeltConfig::default()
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
                extra_read_only_paths: options.read_only_roots,
                protected_read_only_subpaths: protected_subpaths,
                env_policy: options.env_policy,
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
        assert!(matches!(
            build_platform_sandbox(ws.path(), None, SandboxOptions::default()),
            Err(SandboxError::Unsupported { .. })
        ));
        assert!(NoopSandbox::new(ws.path()).is_ok());
    }
}
