//! `medal-cli` 组合根统一错误类型。

use medal_core::{CoreError, SandboxError, StateError, StoreError};
use thiserror::Error;

/// CLI 执行、配置解析、缓存同步与会话运行时交互产生的错误集合。
#[derive(Debug, Error)]
pub enum CliError {
    /// 来自 `medal-core` 执行内核的错误。
    #[error("{0}")]
    Core(#[from] CoreError),
    /// 来自 `medal-core` 会话状态机（DAG 分叉/重建）的错误。
    #[error("{0}")]
    State(#[from] StateError),
    /// 来自 `medal-store` 会话持久化的错误。
    #[error("{0}")]
    Store(#[from] StoreError),
    /// 来自 `medal-sandbox` 路径与进程沙箱的错误。
    #[error("{0}")]
    Sandbox(#[from] SandboxError),
    /// 配置文件、环境变量或命令行参数组合不合法。
    #[error("configuration error: {0}")]
    Config(String),
    /// 终端、磁盘或子进程 I/O 失败。
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// TOML 配置、`SessionId` / `EntryId` 或命令行子参数解析失败。
    #[error("parse error: {0}")]
    Parse(String),
    /// 运行时已输出具体错误，本轮未成功完成。
    #[error("turn failed")]
    TurnFailed,
    /// 单次运行耗尽推理步数，任务未完成。
    #[error("turn reached max_turn_steps before completion")]
    MaxSteps,
    /// 模型未能给出完整的最终回复。
    #[error("turn ended without a complete answer ({0:?})")]
    IncompleteTurn(medal_protocol::StopReason),
    /// 当前操作被用户主动中断。
    #[error("interrupted by user")]
    Interrupted,
}

impl From<medal_app::error::AppError> for CliError {
    fn from(error: medal_app::error::AppError) -> Self {
        use medal_app::error::AppError;
        match error {
            AppError::Config(e) => Self::Config(e),
            AppError::Parse(e) => Self::Parse(e),
            AppError::Io(e) => Self::Io(e),
            AppError::State(e) => Self::State(e),
            AppError::Core(e) => Self::Core(e),
            AppError::Store(e) => Self::Store(e),
        }
    }
}
