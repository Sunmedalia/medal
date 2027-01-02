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
//! - [`scheduler`]：基于因果写屏障的工具并发拆批算法 [`partition_tool_calls`]；
//! - [`truncation`]：安全 UTF-8 字符边界的大输出截断与落盘保护；
//! - [`compaction`]：确定性无网摘要器与基于模型的智能摘要器；
//! - [`pipeline`]：统一 6 步工具拦截管线与无死锁 [`ApprovalBroker`]；
//! - [`runtime`]：顶层 `select!` 无死锁 [`AgentRuntime`] Actor、[`SessionHandle`] 与 Turn 推理循环；
//! - [`subagent`]：权限收紧、工具裁剪与级联取消的隔离子代理原语 [`SubagentSpawner`]。

pub mod approval;
pub mod compaction;
pub mod context;
pub mod error;
pub mod pipeline;
pub mod policy;
pub mod ports;
pub(crate) mod retry;
pub mod runtime;
pub mod scheduler;
pub mod snapshots;
pub mod state;
pub mod subagent;
pub mod tool;
pub mod truncation;

pub use compaction::{DeterministicCompactor, ModelCompactor};
pub use context::{
    ContextBreakdown, ContextBudget, ContextProjector, HeuristicTokenEstimator, ProjectedContext,
    ProjectionConfig, TokenEstimateSource, TokenEstimator,
};
pub use error::{CoreError, ProviderError, SandboxError, StateError, StoreError, ToolError};
pub use pipeline::{ApprovalBroker, ApprovalRecord, ToolCallOutcome};
pub use policy::{
    DenyNestedSubagentPolicy, Policy, PolicyAction, PolicyConfig, PolicyContext, PolicyEngine,
    PolicyEvaluation, PolicyRule, PolicyVerdict, ProtectedPathPolicy, ReadOnlySubagentPolicy,
    RulePolicy, ShellPrefixPolicy, compute_approval_options, glob_match, has_sandbox_overrides,
    is_protected_credential_path, suggest_session_approval_scope,
};
pub use ports::{
    BoxStream, CacheTtl, CommandOutput, CommandSandboxOverrides, CommandSpec,
    CompactionCachePrefix, CompactionRequest, CompactionResult, CompactionStrategy,
    ExecutionSandbox, Hook, ModelProvider, ModelRequest, ModelStreamEvent, PathAccess,
    PostToolHookAction, ProcessIoOptions, ProgressSender, ProviderCapabilities, ReasoningEffort,
    SandboxRetryProposal, SessionStore, SessionWriteGuard, SessionWriteLock, ThinkingConfig,
    ThinkingDisplay, ThinkingMode, Tool, ToolContext, ToolHookAction, ToolHookContext, ToolOutput,
    ToolProvider, TurnHookAction, UserQuestionBroker, UserQuestionHandle,
};
pub use runtime::{
    AgentRuntime, BranchState, LiveSetting, ModelSwitchSpec, PendingCompaction, PreparedSession,
    ReconfigureEvents, RuntimeCommit, RuntimeConfig, RuntimeDeps, RuntimeGuard,
    RuntimeReconfigSpec, RuntimeRevision, RuntimeState, RuntimeWrite, SessionHandle,
    SessionSnapshot, SessionStatus, SessionToolPolicy,
};
pub use scheduler::{ExecutionBatch, partition_tool_calls};
pub use state::{RewindPoint, SessionRevision, SessionState};
pub use subagent::{
    SubagentModelResolver, SubagentResolvedModel, SubagentResult, SubagentSpawner, SubagentSpec,
};
pub use tool::{ToolRegistry, TypedTool, TypedToolAdapter};
pub use truncation::{TruncationConfig, truncate_tool_output};
