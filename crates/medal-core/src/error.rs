//! `medal-core` 的分层强类型错误体系。
//!
//! # 设计要点
//! 库层刻意**不使用 `anyhow`**，而是用 `thiserror` 把错误恢复语义直接编码进类型系统：
//! - [`ProviderError`] 清晰区分**可退避重试**（限流/瞬时故障）、**触发自动压缩**（上下文溢出）与**致命错误**；
//! - [`ToolError`] 清晰区分**模型可自纠错错误**（回传 `ToolResult { is_error: true }` 让模型调整）
//!   与**控制流/基础设施故障**（`Cancelled`、`Internal` 直接上抛中断）；
//! - 持久化（[`StoreError`]）、沙箱（[`SandboxError`]）与状态机不变量（[`StateError`]）各自独立建模。

use std::path::PathBuf;
use std::time::Duration;

use medal_protocol::{EntryId, SessionId};
use thiserror::Error;

/// 上游 LLM 适配器（[`crate::ModelProvider`]）返回的错误类型。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProviderError {
    /// 上游触发速率限制（HTTP 429），可能携带服务端建议的重试等待时间。
    #[error("provider rate limited: {message}")]
    RateLimited {
        /// 服务端响应头（如 `Retry-After`）给出的退避时长。
        retry_after: Option<Duration>,
        /// 诊断详情。
        message: String,
    },
    /// 瞬时网络抖动、超时或上游 5xx 错误，适合指数退避 + Jitter 自动重试。
    #[error("transient provider error (status {status:?}): {message}")]
    Transient {
        /// 若可获取则附带 HTTP 状态码。
        status: Option<u16>,
        /// 诊断详情。
        message: String,
    },
    /// 请求超出模型上下文窗口上限；运行时捕获该变体后将自动触发 Compaction 并重试。
    #[error("context window overflow ({prompt_tokens:?} / {limit:?}): {message}")]
    ContextOverflow {
        /// 上游报错中附带的实际输入 Token 数（如有）。
        prompt_tokens: Option<u64>,
        /// 上游报错中附带的窗口上限（如有）。
        limit: Option<u64>,
        /// 诊断详情。
        message: String,
    },
    /// 密钥无效或权限不足；属于确定性致命错误，绝不重试。
    #[error("provider authentication failed: {message}")]
    Authentication {
        /// 诊断详情。
        message: String,
    },
    /// 请求格式非法被上游拒绝（除 429 / 溢出外的 4xx）；绝不盲目重试。
    #[error("invalid provider request: {message}")]
    InvalidRequest {
        /// 诊断详情。
        message: String,
    },
    /// SSE / HTTP 流在传输中途断流、提前 EOF 或底层网络解码失败；属于瞬时传输故障，适合自动重试。
    #[error("interrupted provider stream: {message}")]
    StreamInterrupted {
        /// 诊断详情。
        message: String,
    },
    /// SSE 协议违规、帧超限、非法 JSON/ToolCallId 或确定性流式状态机错误；属于确定性错误，绝不盲目重试。
    #[error("corrupted provider stream: {message}")]
    StreamCorrupted {
        /// 诊断详情。
        message: String,
    },
    /// 请求在取消令牌触发时主动中止。
    #[error("provider request cancelled")]
    Cancelled,
}

impl ProviderError {
    /// 判断该错误是否适合执行指数退避重试（仅限流、瞬时故障与传输层中途断流；确定性 `StreamCorrupted` 不重试）。
    pub const fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::RateLimited { .. } | Self::Transient { .. } | Self::StreamInterrupted { .. }
        )
    }

    /// 判断该错误是否表示上下文窗口溢出（应触发自动压缩重试）。
    pub const fn is_context_overflow(&self) -> bool {
        matches!(self, Self::ContextOverflow { .. })
    }

    /// 若上游明确指示了重试间隔（如 `Retry-After`），返回对应时长。
    pub const fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

/// 工具参数校验、策略鉴权、沙箱约束或实际执行阶段产生的错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolError {
    /// 模型调用了未注册的工具名。
    #[error("unknown tool '{name}'")]
    NotFound {
        /// 未识别的工具名称。
        name: String,
    },
    /// 模型传入的 JSON 参数未通过 Schema 校验或强类型结构体反序列化。
    #[error("invalid tool input: {message}")]
    InvalidInput {
        /// 详细的字段缺失或类型错误说明，将回传给模型辅助其自我纠正。
        message: String,
    },
    /// 被 [`crate::PolicyEngine`] 拦截或被人工审批明确拒绝。
    #[error("tool call denied by policy: {reason}")]
    PolicyDenied {
        /// 反馈给模型的拒绝原因。
        reason: String,
    },
    /// 工具正常执行但因业务条件失败（如文件不存在、补丁不匹配、命令返回非零退出码）。
    #[error("tool execution failed: {message}")]
    ExecutionFailed {
        /// 可操作的失败诊断信息，供模型调整下一步动作。
        message: String,
    },
    /// 工具试图访问或修改沙箱/工作区允许范围之外的资源。
    #[error("sandbox violation: {message}")]
    SandboxViolation {
        /// 越界拦截说明。
        message: String,
    },
    /// 工具执行超过预设超时上限。
    #[error("tool execution timed out after {duration:?}")]
    Timeout {
        /// 触发超时的时限。
        duration: Duration,
    },
    /// 工具执行因用户打断或父级 Turn 取消而终止。
    #[error("tool execution cancelled")]
    Cancelled,
    /// 非预期的内部工具基础设施故障（非模型入参或业务导致）。
    #[error("internal tool error: {message}")]
    Internal {
        /// 诊断详情。
        message: String,
    },
}

impl ToolError {
    /// 判断该错误是否属于“模型可自纠错错误”。
    ///
    /// - 返回 `true`：运行时会将其转为 `ToolResult { is_error: true }` 写回会话日志并喂给模型，
    ///   让 Agent 看到失败原因后自动修正策略，而非直接崩溃中断整个 Turn；
    /// - 返回 `false`：`Cancelled` / `Internal` 属于控制流或系统故障，必须向上传播给运行时处理。
    pub const fn is_model_recoverable(&self) -> bool {
        matches!(
            self,
            Self::NotFound { .. }
                | Self::InvalidInput { .. }
                | Self::PolicyDenied { .. }
                | Self::ExecutionFailed { .. }
                | Self::SandboxViolation { .. }
                | Self::Timeout { .. }
        )
    }
}

/// 会话存储后端（[`crate::SessionStore`]）返回的错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StoreError {
    /// 目标会话 ID 在存储中不存在。
    #[error("session '{0}' not found")]
    SessionNotFound(SessionId),
    /// 目标会话正被其他活跃进程或会话独占写入，拒绝并发写入或删除。
    #[error("session '{session_id}' is currently in use by another process or session")]
    SessionBusy {
        /// 发生写入占用冲突的会话 ID。
        session_id: SessionId,
    },
    /// 底层文件系统或数据库读写失败。
    #[error("storage I/O error: {message}")]
    Io {
        /// 错误详情。
        message: String,
    },
    /// 事件条目序列化或反序列化失败。
    #[error("storage serialization error: {message}")]
    Serialization {
        /// 错误详情。
        message: String,
    },
    /// 持久化日志中出现不可恢复的损坏记录。
    #[error("corrupted session log at line {line}: {message}")]
    CorruptedLog {
        /// 损坏行号（从 1 开始计数）。
        line: usize,
        /// 错误详情。
        message: String,
    },
}

/// 沙箱边界（[`crate::ExecutionSandbox`]）返回的错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SandboxError {
    /// 目标路径经规范化解析后逃逸出允许的 Workspace 根目录（包括软链接逃逸）。
    #[error("path '{}' escapes workspace root '{}'", path.display(), workspace_root.display())]
    PathOutsideWorkspace {
        /// 被拒绝的越界路径。
        path: PathBuf,
        /// 合法的 Workspace 边界目录。
        workspace_root: PathBuf,
    },
    /// 无法解析或检查目标路径元数据。
    #[error("failed to resolve path '{}': {message}", path.display())]
    PathResolutionFailed {
        /// 原始路径。
        path: PathBuf,
        /// 操作系统错误详情。
        message: String,
    },
    /// 沙箱内子进程启动或运行失败。
    #[error("sandboxed execution failed: {message}")]
    ExecutionFailed {
        /// 诊断详情。
        message: String,
    },
    /// 当前操作系统或运行环境不支持所选沙箱模式。
    #[error("sandbox mode unsupported: {message}")]
    Unsupported {
        /// 诊断详情。
        message: String,
    },
    /// 沙箱命令被取消令牌中止。
    #[error("sandboxed execution cancelled")]
    Cancelled,
}

/// 会话事件 DAG（[`crate::SessionState`]）不变量校验失败时返回的错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StateError {
    /// 试图重复写入已存在的 [`EntryId`]。
    #[error("duplicate session entry '{0}'")]
    DuplicateEntry(EntryId),
    /// 非空会话中再次尝试写入 `parent_id: None` 的第二根节点，破坏单根 DAG 不变量。
    #[error("session already has a root entry; entry '{0}' must specify parent_id")]
    MultipleRoots(EntryId),
    /// 新节点的 `parent_id` 指向当前会话中不存在的节点，破坏 DAG 连通性。
    #[error("entry '{entry_id}' references unknown parent '{parent_id}'")]
    UnknownParent {
        /// 待写入的新节点 ID。
        entry_id: EntryId,
        /// 缺失的父节点 ID。
        parent_id: EntryId,
    },
    /// 查询或分叉（Fork）目标节点不存在。
    #[error("unknown session entry '{0}'")]
    UnknownEntry(EntryId),
    /// 沿父指针回溯分支时检测到环，保护运行时不陷入死循环。
    #[error("cycle detected in session DAG at entry '{0}'")]
    CycleDetected(EntryId),
    /// 操作要求会话至少包含根节点，但当前会话为空。
    #[error("session has no entries")]
    EmptySession,
}

/// `medal-core` 统一对外暴露的顶层错误枚举。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CoreError {
    /// 模型接入层错误。
    #[error(transparent)]
    Provider(#[from] ProviderError),
    /// 工具执行层错误。
    #[error(transparent)]
    Tool(#[from] ToolError),
    /// 持久化存储层错误。
    #[error(transparent)]
    Store(#[from] StoreError),
    /// 沙箱隔离层错误。
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    /// 会话 DAG 状态不变量错误。
    #[error(transparent)]
    State(#[from] StateError),
    /// 尝试向 [`crate::ToolRegistry`] 重复注册同名工具。
    #[error("duplicate tool registration for '{name}'")]
    DuplicateTool {
        /// 发生冲突的工具名。
        name: String,
    },
    /// 从强类型工具参数结构体序列化 JSON Schema 失败。
    #[error("failed to generate JSON schema for tool '{tool}': {message}")]
    SchemaGeneration {
        /// 工具名称。
        tool: String,
        /// 序列化失败原因。
        message: String,
    },
    /// 生命周期钩子显式阻断了当前 Turn、模型调用或工具调用。
    #[error("blocked by hook '{hook}': {reason}")]
    HookBlocked {
        /// 触发阻断的钩子名称。
        hook: String,
        /// 阻断说明。
        reason: String,
    },
    /// 运行时配置缺失或不合法。
    #[error("invalid configuration: {message}")]
    Config {
        /// 诊断详情。
        message: String,
    },
    /// 操作被取消。
    #[error("operation cancelled")]
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_error_classifies_retry_and_overflow() {
        let rate_limited = ProviderError::RateLimited {
            retry_after: Some(Duration::from_secs(5)),
            message: "slow down".to_owned(),
        };
        assert!(rate_limited.is_retryable());
        assert!(!rate_limited.is_context_overflow());
        assert_eq!(rate_limited.retry_after(), Some(Duration::from_secs(5)));

        let overflow = ProviderError::ContextOverflow {
            prompt_tokens: Some(210_000),
            limit: Some(200_000),
            message: "too long".to_owned(),
        };
        assert!(!overflow.is_retryable());
        assert!(overflow.is_context_overflow());

        let auth = ProviderError::Authentication {
            message: "bad key".to_owned(),
        };
        assert!(!auth.is_retryable());
        assert!(!auth.is_context_overflow());

        let interrupted = ProviderError::StreamInterrupted {
            message: "stream dropped mid-response".to_owned(),
        };
        assert!(interrupted.is_retryable());
        assert!(!interrupted.is_context_overflow());

        let corrupted = ProviderError::StreamCorrupted {
            message: "malformed SSE protocol frame".to_owned(),
        };
        assert!(!corrupted.is_retryable());
        assert!(!corrupted.is_context_overflow());
    }

    #[test]
    fn tool_error_distinguishes_model_recoverable_errors() {
        assert!(
            ToolError::InvalidInput {
                message: "missing field".to_owned()
            }
            .is_model_recoverable()
        );
        assert!(
            ToolError::PolicyDenied {
                reason: "user denied".to_owned()
            }
            .is_model_recoverable()
        );
        assert!(!ToolError::Cancelled.is_model_recoverable());
        assert!(
            !ToolError::Internal {
                message: "bug".to_owned()
            }
            .is_model_recoverable()
        );
    }
}
