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
pub mod noop;
pub mod path_guard;
pub mod process;
pub mod seatbelt;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use medal_core::{ExecutionSandbox, SandboxError};

pub use bwrap::{
    BWRAP_PATH_ENV, BubblewrapConfig, BubblewrapSandbox, BwrapHealth, BwrapSource,
    MANAGED_BWRAP_FILENAME, ResolvedBwrap, build_bwrap_args, find_bwrap_binary, managed_bwrap_path,
    probe_bwrap_health, resolve_bwrap_binary,
};
pub use noop::NoopSandbox;
pub use path_guard::WorkspacePathGuard;
pub use seatbelt::{SeatbeltConfig, SeatbeltSandbox, build_seatbelt_profile};

/// 根据当前宿主平台自动选择最合适的默认 [`ExecutionSandbox`] 实现：
/// - macOS 且 `/usr/bin/sandbox-exec` 可用时启用 [`SeatbeltSandbox`]；
/// - Linux 且探测到 `bwrap` / `medal-bwrap` 可执行文件时启用 [`BubblewrapSandbox`]；
/// - 缺少系统沙箱时返回错误，调用方必须显式选择 [`NoopSandbox`]。
pub fn default_sandbox_for_platform(
    workspace_root: &Path,
) -> Result<Arc<dyn ExecutionSandbox>, SandboxError> {
    default_sandbox_for_platform_with_read_only_roots(workspace_root, Vec::new())
}

/// 同 [`default_sandbox_for_platform`]，同时注册只允许 `PathAccess::Read` 的受控根目录（如会话 `spill_dir`）。
pub fn default_sandbox_for_platform_with_read_only_roots(
    workspace_root: &Path,
    read_only_roots: Vec<PathBuf>,
) -> Result<Arc<dyn ExecutionSandbox>, SandboxError> {
    #[cfg(target_os = "macos")]
    let binary = Some(PathBuf::from("/usr/bin/sandbox-exec")).filter(|p| p.is_file());
    #[cfg(target_os = "linux")]
    let binary = resolve_bwrap_binary()?.map(|resolved| resolved.path);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let binary = None;

    build_platform_sandbox(workspace_root, binary, read_only_roots)
}

fn build_platform_sandbox(
    workspace_root: &Path,
    binary: Option<PathBuf>,
    read_only_roots: Vec<PathBuf>,
) -> Result<Arc<dyn ExecutionSandbox>, SandboxError> {
    let unavailable = || SandboxError::Unsupported {
        message: format!(
            "OS sandbox unavailable for '{}' on {}. On Linux run 'medal sandbox install', install system bubblewrap (bwrap), or set {BWRAP_PATH_ENV}; on macOS use built-in /usr/bin/sandbox-exec. Only use --no-sandbox for a trusted workspace.",
            workspace_root.display(),
            std::env::consts::OS
        ),
    };
    let Some(path) = binary else {
        return Err(unavailable());
    };
    match std::env::consts::OS {
        "macos" => Ok(Arc::new(SeatbeltSandbox::new(
            workspace_root,
            SeatbeltConfig {
                extra_read_only_paths: read_only_roots,
                ..SeatbeltConfig::default()
            },
        )?)),
        "linux" => Ok(Arc::new(BubblewrapSandbox::new(
            workspace_root,
            BubblewrapConfig {
                bwrap_path: path,
                extra_read_only_paths: read_only_roots,
                ..BubblewrapConfig::default()
            },
        )?)),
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
            build_platform_sandbox(ws.path(), None, Vec::new()),
            Err(SandboxError::Unsupported { .. })
        ));
        assert!(NoopSandbox::new(ws.path()).is_ok());
    }
}
