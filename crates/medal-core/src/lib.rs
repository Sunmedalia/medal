//! `medal` 的领域无关 AI Agent Harness 执行内核（Layer 1）。
//!
//! # 架构组织
//! 严格遵循 **Functional Core, Imperative Shell（纯函数内核 + 异步编排外壳）** 与
//! **依赖倒置原则（DIP）**：
//! - [`ports`]：6 大 dyn-compatible 核心扩展端口（`ModelProvider`、`Tool` / `ToolProvider`、
//!   `SessionStore`、`ExecutionSandbox`、`Hook`、`CompactionStrategy`）；
//! - [`error`]：分层强类型错误体系，显式区分可重试/溢出错误与模型可自纠错工具错误；
//! - [`tool`]：编译期强类型 [`TypedTool`]（基于 `schemars` 自动生成 JSON Schema）与基于
//!   `BTreeMap` 的确定性 [`ToolRegistry`]（保障 Prompt Cache 前缀稳定）；
//! - [`state`]：纯同步事件溯源 [`SessionState`] DAG，支持回放与非破坏式分叉；
//! - [`context`]：纯同步 [`ContextProjector`] 与 [`ContextBudget`]，从最新检查点稳定投影；
//! - [`policy`]：可组合 [`Policy`] 策略链、分级 Bypass [`medal_protocol::PolicyMode`] 与
//!   Fail-Closed [`PolicyEngine`]；
//! - [`scheduler`]：基于因果写屏障的工具并发拆批算法 [`partition_tool_calls`]。

pub mod context;
pub mod error;
pub mod policy;
pub mod ports;
pub mod scheduler;
pub mod state;
pub mod tool;

pub use context::{
    ContextBudget, ContextProjector, HeuristicTokenEstimator, ProjectedContext, ProjectionConfig,
    TokenEstimator,
};
pub use error::{CoreError, ProviderError, SandboxError, StateError, StoreError, ToolError};
pub use policy::{
    DenyNestedSubagentPolicy, Policy, PolicyAction, PolicyConfig, PolicyContext, PolicyEngine,
    PolicyEvaluation, PolicyRule, PolicyVerdict, ProtectedPathPolicy, RulePolicy,
    ShellPrefixPolicy, glob_match,
};
pub use ports::{
    BoxStream, CommandOutput, CommandSpec, CompactionRequest, CompactionResult, CompactionStrategy,
    ExecutionSandbox, Hook, ModelProvider, ModelRequest, ModelStreamEvent, PathAccess,
    PostToolHookAction, ProgressSender, ProviderCapabilities, SessionStore, ThinkingConfig, Tool,
    ToolContext, ToolHookAction, ToolHookContext, ToolOutput, ToolProvider, TurnHookAction,
};
pub use scheduler::{ExecutionBatch, partition_tool_calls};
pub use state::SessionState;
pub use tool::{ToolRegistry, TypedTool, TypedToolAdapter};
