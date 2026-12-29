//! `medal` 的纯协议与领域数据结构层（Layer 0）。
//!
//! # 设计定位
//! 本 crate 刻意保持**零异步运行时（无 `tokio`）、零网络（无 `reqwest`）、零文件系统 I/O**，
//! 仅依赖 `serde` / `uuid` / `thiserror`。这样可以：
//! - 被 `medal-core` 内核、各类适配器、`medal-cli` 无缝共享；
//! - 未来直接复用于 HTTP/WebSocket RPC 服务、独立 Rust SDK 或 WASM 前端；
//! - 让协议模型成为整个 Workspace 依赖图中最稳固的底层基石。

pub mod control;
pub mod id;
pub mod message;
pub mod policy;
pub mod session;
pub mod thinking;
pub mod tool;

/// 写入持久化 [`SessionEntry`] 的当前协议版本号，用于未来日志格式平滑演进与迁移。
pub const PROTOCOL_SCHEMA_VERSION: u16 = 1;

pub use control::{
    AgentEvent, Command, ErrorCode, UserQuestionOption, UserQuestionRequest, UserQuestionResponse,
};
pub use id::{EntryId, IdParseError, SessionId, ToolCallId, TurnId};
pub use message::{ContentBlock, Message, Role, StopReason, TokenUsage, ToolOutputBlock};
pub use policy::{ApprovalDecision, PolicyDecision, PolicyMode};
pub use session::{EntryPayload, SessionEntry, SessionMeta, TodoItem, TodoStatus};
pub use thinking::{CacheTtl, ReasoningEffort, ThinkingConfig, ThinkingDisplay, ThinkingMode};
pub use tool::{CapabilityKind, ConcurrencySafety, ToolCall, ToolSpec};
