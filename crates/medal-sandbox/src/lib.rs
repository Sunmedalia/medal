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

use std::path::Path;
use std::sync::Arc;

use medal_core::{ExecutionSandbox, SandboxError};

pub use bwrap::{BubblewrapConfig, BubblewrapSandbox, build_bwrap_args, find_bwrap_binary};
pub use noop::NoopSandbox;
pub use path_guard::WorkspacePathGuard;
pub use seatbelt::{SeatbeltConfig, SeatbeltSandbox, build_seatbelt_profile};

/// 根据当前宿主平台自动选择最合适的默认 [`ExecutionSandbox`] 实现：
/// - macOS 且 `/usr/bin/sandbox-exec` 可用时启用 [`SeatbeltSandbox`]；
/// - Linux 且探测到 `bwrap` 可执行文件时启用 [`BubblewrapSandbox`]；
/// - 其他环境回退至带严格路径校验的 [`NoopSandbox`]。
pub fn default_sandbox_for_platform(
    workspace_root: &Path,
) -> Result<Arc<dyn ExecutionSandbox>, SandboxError> {
    #[cfg(target_os = "macos")]
    {
        if Path::new("/usr/bin/sandbox-exec").exists() {
            let sb = SeatbeltSandbox::new(workspace_root, SeatbeltConfig::default())?;
            return Ok(Arc::new(sb));
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Some(bwrap_path) = find_bwrap_binary() {
            let cfg = BubblewrapConfig {
                bwrap_path,
                ..BubblewrapConfig::default()
            };
            let sb = BubblewrapSandbox::new(workspace_root, cfg)?;
            return Ok(Arc::new(sb));
        }
    }

    let noop = NoopSandbox::new(workspace_root)?;
    Ok(Arc::new(noop))
}
