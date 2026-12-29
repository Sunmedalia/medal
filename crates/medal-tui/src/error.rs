//! `medal-tui` 统一错误类型定义。

use thiserror::Error;

/// TUI 终端初始化、渲染与交互循环产生的错误集合。
#[derive(Debug, Error)]
pub enum TuiError {
    /// 终端控制或标准输出 I/O 错误。
    #[error("terminal I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// 终端能力探测、视口几何或渲染状态异常。
    #[error("terminal state error: {0}")]
    Terminal(String),
}
