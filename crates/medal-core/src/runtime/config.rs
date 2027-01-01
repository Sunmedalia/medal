//! 运行时配置、依赖容器、动态热切规格与会话快照。

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use medal_protocol::{
    CacheTtl, EntryId, PolicyMode, SessionId, ThinkingConfig, TodoItem, TokenUsage, ToolSpec,
};

use crate::context::{ContextBreakdown, ContextBudget, ProjectionConfig, TokenEstimator};
use crate::policy::PolicyEngine;
use crate::ports::{CompactionStrategy, ExecutionSandbox, Hook, ModelProvider, SessionStore};
use crate::state::RewindPoint;
use crate::tool::ToolRegistry;
use crate::truncation::TruncationConfig;

/// 会话运行时的可调运行参数配置。
#[derive(Debug, Clone, PartialEq)]
#[allow(clippy::struct_excessive_bools)]
pub struct RuntimeConfig {
    /// 默认模型标识（创建新会话时写入 `SessionCreated` 根节点）。
    pub model: String,
    /// 可选的 Provider 标识（创建新会话与切换模型时持久化，便于多网关同名模型无歧义恢复）。
    pub provider: Option<String>,
    /// 基础系统提示词。
    pub system_prompt: String,
    /// 约束沙箱与相对路径解析的工作区根目录。
    pub workspace_root: PathBuf,
    /// 上下文窗口与主动压缩预算。
    pub budget: ContextBudget,
    /// 投影生成参数（温度、思考预算、Cache 开关等）。
    pub projection: ProjectionConfig,
    /// 恢复会话时是否应用活跃分支持久化的 `ThinkingConfig`（默认 `true`；显式 CLI 覆盖时置 `false`）。
    pub use_saved_thinking: bool,
    /// 工具大输出截断与落盘保护配置。
    pub truncation: TruncationConfig,
    /// 并行工具批次内联输出总字节上限（默认 96 KiB，防止多路并发读文件单步撑爆上下文）。
    pub max_batch_inline_bytes: usize,
    /// 单次工具调用默认超时上限。
    pub default_tool_timeout: Duration,
    /// 单轮 Turn 允许的最大模型-工具推理迭代步数（`None` 或 `Some(0)` 表示无步数上限，由死循环与错误连续步护栏兜底）。
    pub max_turn_steps: Option<usize>,
    /// 单轮 Turn 允许的最大墙钟持续时间（主代理默认 `None` 不限，子代理默认 10 分钟）。
    pub max_turn_duration: Option<Duration>,
    /// 模型瞬时/限流/中途断流错误最大重试次数（默认 `5`）。
    pub max_provider_retries: u32,
    /// 指数退避重试的基础间隔（默认 `500ms`）。
    pub retry_base_delay: Duration,
    /// 退避重试与服务端 `Retry-After` 的最大等待上限（默认 `120s`）。
    pub max_retry_delay: Duration,
    /// `StopReason::MaxTokens` 自动续写/拆分重试的最大次数（默认 `3`）。
    pub max_token_continuations: usize,
    /// 回合结束前检查未完成 `todo_write` 项并自动提醒收口的最大次数（默认 `2`）。
    pub max_todo_closure_nudges: usize,
    /// 滑窗内相同失败工具调用触发策略变更提醒的阈值（默认 `3`，`0` 表示禁用）。
    pub doom_loop_warn_threshold: usize,
    /// 滑窗内相同失败工具调用触发硬熔断的阈值（默认 `5`，`0` 表示禁用）。
    pub doom_loop_break_threshold: usize,
    /// 滑窗内相同成功工具调用产生完全一致输出触发无进展提醒的阈值（默认 `6`，`0` 表示禁用）。
    pub no_progress_warn_threshold: usize,
    /// 滑窗内相同成功工具调用产生完全一致输出触发无进展硬熔断的阈值（默认 `10`，`0` 表示禁用）。
    pub no_progress_break_threshold: usize,
    /// 连续全失败工具步或高错误率滑窗触发硬熔断的阈值（默认 `8`，`0` 表示禁用）。
    pub max_consecutive_error_steps: usize,
    /// 上行控制指令有界通道容量。
    pub command_channel_capacity: usize,
    /// 下行事件流有界通道容量（无损传递，慢消费会施加背压而非丢事件）。
    pub event_channel_capacity: usize,
    /// 是否以非交互子代理模式运行。
    pub is_subagent: bool,
    /// 是否允许工具通过 `ask_user` 向人类用户发起交互式提问（无头模式与子代理应为 `false`）。
    pub allow_user_questions: bool,
    /// 达到 `max_turn_steps` 或 `max_turn_duration` 后是否自动执行一次总结推理步（默认 `true`）。
    pub synthesize_on_max_steps: bool,
    /// 是否向策略上下文声明已启用 OS 沙箱（默认 `true`）。
    pub sandbox_enabled: bool,
    /// CLI 是否显式锁定了 OS 沙箱开启（如 `--sandbox` / `--full-auto`；为 `true` 时 `/fork` 绝不恢复 `PolicyMode::Yolo`）。
    pub sandbox_locked_on: bool,
    /// `/fork` 或 `/rewind` 时是否从目标历史分支恢复策略模式（默认 `true`）。
    pub restore_mode_on_fork: bool,
    /// `/fork` 或 `/rewind` 时是否允许恢复 `BypassApprovals` / `Yolo` 高权限模式（默认 `true`）。
    pub restore_bypass_modes_on_fork: bool,
    /// 是否已将当前会话锁定为只读安全基线（为 `true` 时 `/fork` 绝不提权修改策略模式，默认 `false`）。
    pub read_only_locked: bool,
    /// `/fork` 或 `/rewind` 时是否锁定当前模型与 Provider 不随历史分支回退（默认 `false`）。
    pub lock_model_on_fork: bool,
    /// `/fork` 或 `/rewind` 时是否锁定当前思考配置不随历史分支回退（默认 `false`）。
    pub lock_thinking_on_fork: bool,
    /// 新建会话时是否延迟落盘（默认 `false`；设为 `true` 时打开新对话不创建会话文件与锁，直到发送首条用户消息才持久化）。
    pub defer_session_persistence: bool,
    /// 是否在首条用户消息提交后异步调用模型生成简短会话标题（默认 `false`，交互式 CLI 启用）。
    pub auto_title: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            model: "claude-sonnet-5-6".to_owned(),
            provider: None,
            system_prompt: "You are a helpful AI assistant.".to_owned(),
            workspace_root: PathBuf::from("."),
            budget: ContextBudget::default(),
            projection: ProjectionConfig::default(),
            use_saved_thinking: true,
            truncation: TruncationConfig::default(),
            max_batch_inline_bytes: 96 * 1024,
            default_tool_timeout: Duration::from_secs(120),
            max_turn_steps: None,
            max_turn_duration: None,
            max_provider_retries: 5,
            retry_base_delay: Duration::from_millis(500),
            max_retry_delay: Duration::from_secs(120),
            max_token_continuations: 3,
            max_todo_closure_nudges: 2,
            doom_loop_warn_threshold: 3,
            doom_loop_break_threshold: 5,
            no_progress_warn_threshold: 6,
            no_progress_break_threshold: 10,
            max_consecutive_error_steps: 8,
            command_channel_capacity: 64,
            event_channel_capacity: 256,
            is_subagent: false,
            allow_user_questions: false,
            synthesize_on_max_steps: true,
            sandbox_enabled: true,
            sandbox_locked_on: false,
            restore_mode_on_fork: true,
            restore_bypass_modes_on_fork: true,
            read_only_locked: false,
            lock_model_on_fork: false,
            lock_thinking_on_fork: false,
            defer_session_persistence: false,
            auto_title: false,
        }
    }
}

impl RuntimeConfig {
    /// 使用最核心的模型、系统提示词与工作区路径构造默认配置。
    pub fn new(
        model: impl Into<String>,
        system_prompt: impl Into<String>,
        workspace_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            model: model.into(),
            system_prompt: system_prompt.into(),
            workspace_root: workspace_root.into(),
            ..Self::default()
        }
    }

    /// 规范化单轮最大步数上限（`None` 与 `Some(0)` 均视为无限制）。
    pub const fn effective_max_turn_steps(&self) -> Option<usize> {
        match self.max_turn_steps {
            Some(0) | None => None,
            Some(limit) => Some(limit),
        }
    }

    /// 附带 Provider 标识的链式构建辅助方法。
    #[must_use]
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    /// 设置可选单轮最大步数上限（`None` 或 `Some(0)` 表示无限制）。
    #[must_use]
    pub const fn with_max_turn_steps(mut self, max_steps: Option<usize>) -> Self {
        self.max_turn_steps = max_steps;
        self
    }

    /// 设置可选单轮最大墙钟持续时间。
    #[must_use]
    pub const fn with_max_turn_duration(mut self, max_duration: Option<Duration>) -> Self {
        self.max_turn_duration = max_duration;
        self
    }
}

/// 由外层组合根注入 [`super::AgentRuntime`] 的全部 Port Trait 实现依赖。
#[derive(Clone)]
pub struct RuntimeDeps {
    /// LLM 厂商流式推理适配器。
    pub provider: Arc<dyn ModelProvider>,
    /// 事件溯源会话存储后端。
    pub store: Arc<dyn SessionStore>,
    /// 工作区路径与 OS 命令执行沙箱。
    pub sandbox: Arc<dyn ExecutionSandbox>,
    /// 确定性排序的工具注册表。
    pub registry: Arc<ToolRegistry>,
    /// 可组合权限策略引擎。
    pub policy: PolicyEngine,
    /// 生命周期钩子列表。
    pub hooks: Vec<Arc<dyn Hook>>,
    /// 上下文压缩策略实现。
    pub compactor: Arc<dyn CompactionStrategy>,
    /// Token 估算器。
    pub estimator: Arc<dyn TokenEstimator>,
}

impl fmt::Debug for RuntimeDeps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hook_names: Vec<&str> = self.hooks.iter().map(|h| h.name()).collect();
        f.debug_struct("RuntimeDeps")
            .field("registry", &self.registry)
            .field("policy", &self.policy)
            .field("hooks", &hook_names)
            .finish_non_exhaustive()
    }
}

/// 运行中通过 `/model` 热切换模型时提供的完整模型配置与依赖包。
pub struct ModelSwitchSpec {
    /// 目标模型标识。
    pub model_id: String,
    /// 可选的目标 Provider 标识（写入 `ModelChanged` 审计节点以便恢复还原）。
    pub provider_id: Option<String>,
    /// 面向目标模型的新 `ModelProvider` 实例。
    pub provider: Arc<dyn ModelProvider>,
    /// 绑定的压缩策略实现（如绑定新 Provider 的 `ModelCompactor`）。
    pub compactor: Arc<dyn CompactionStrategy>,
    /// 目标模型的上下文预算。
    pub budget: ContextBudget,
    /// 目标模型的单步输出 Token 上限。
    pub max_tokens: u32,
    /// 目标模型推荐或用户指定的思考配置。
    pub thinking: ThinkingConfig,
    /// Prompt Cache 保留时长。
    pub cache_ttl: CacheTtl,
    /// 可选替换工具注册表（例如更新 `SubagentSpawner` 中绑定的模型与预算）。
    pub registry: Option<Arc<ToolRegistry>>,
}

impl ModelSwitchSpec {
    /// 附带 Provider 标识的链式构建辅助方法。
    #[must_use]
    pub fn with_provider_id(mut self, provider_id: Option<String>) -> Self {
        self.provider_id = provider_id;
        self
    }
}

impl fmt::Debug for ModelSwitchSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelSwitchSpec")
            .field("model_id", &self.model_id)
            .field("provider_id", &self.provider_id)
            .field("budget", &self.budget)
            .field("max_tokens", &self.max_tokens)
            .field("thinking", &self.thinking)
            .field("cache_ttl", &self.cache_ttl)
            .field("has_registry_override", &self.registry.is_some())
            .finish_non_exhaustive()
    }
}

/// 运行中热重载凭据、网关、沙箱、缓存窗口、护栏阈值或步数上限时提供的运行时重配置规格。
///
/// 与 [`ModelSwitchSpec`] 的区别在于：当 `model_id` 与 `provider_id` 均未发生变更，或
/// `record_audit_entries` 为 `false`（例如 `/fork`/`/rewind` 同步 Provider）时，
/// 不会向会话 DAG 追加冗余的 `ModelChanged` 审计节点。
pub struct RuntimeReconfigSpec {
    /// 目标模型标识。
    pub model_id: String,
    /// 可选的目标 Provider 标识（写入 `ModelChanged` 并同步快照）。
    pub provider_id: Option<String>,
    /// 新构造的 `ModelProvider` 实例。
    pub provider: Arc<dyn ModelProvider>,
    /// 绑定新 Provider 的压缩策略实现。
    pub compactor: Arc<dyn CompactionStrategy>,
    /// 目标模型的上下文预算。
    pub budget: ContextBudget,
    /// 单步最大生成 Token 数。
    pub max_tokens: u32,
    /// 思考/推理配置。
    pub thinking: ThinkingConfig,
    /// Prompt Cache 保留时长。
    pub cache_ttl: CacheTtl,
    /// 单轮 Turn 最大推理-工具循环步数（`None` 或 `Some(0)` 表示无限制）。
    pub max_turn_steps: Option<usize>,
    /// 可选更新单轮 Turn 最大墙钟持续时间（`Some(None)` 清空为无限制，`None` 保持现值）。
    pub max_turn_duration: Option<Option<Duration>>,
    /// 可选更新模型瞬时/限流/断流错误最大重试次数。
    pub max_provider_retries: Option<u32>,
    /// 可选更新 `StopReason::MaxTokens` 自动续写最大次数。
    pub max_token_continuations: Option<usize>,
    /// 可选更新未完成 Todo 收口提醒最大次数。
    pub max_todo_closure_nudges: Option<usize>,
    /// 可选更新相同失败工具调用告警阈值。
    pub doom_loop_warn_threshold: Option<usize>,
    /// 可选更新相同失败工具调用硬熔断阈值。
    pub doom_loop_break_threshold: Option<usize>,
    /// 可选更新相同成功工具调用无进展告警阈值。
    pub no_progress_warn_threshold: Option<usize>,
    /// 可选更新相同成功工具调用无进展硬熔断阈值。
    pub no_progress_break_threshold: Option<usize>,
    /// 可选更新连续错误步/高错误率滑窗硬熔断阈值。
    pub max_consecutive_error_steps: Option<usize>,
    /// 可选更新达到步数或时长上限后是否自动执行总结推理步。
    pub synthesize_on_max_steps: Option<bool>,
    /// 可选更新 `/fork` 恢复策略模式开关。
    pub restore_mode_on_fork: Option<bool>,
    /// 可选更新 `/fork` 恢复高权限 Bypass 模式开关。
    pub restore_bypass_modes_on_fork: Option<bool>,
    /// 可选更新只读锁定开关。
    pub read_only_locked: Option<bool>,
    /// 可选更新 `/fork` 锁定模型/Provider 开关。
    pub lock_model_on_fork: Option<bool>,
    /// 可选更新 `/fork` 锁定思考配置开关。
    pub lock_thinking_on_fork: Option<bool>,
    /// 是否将本次模型/Provider 或策略变更追加为审计节点（常规重配置为 `true`，`/fork` 同步 Provider 为 `false`）。
    pub record_audit_entries: bool,
    /// 可选替换工具注册表（用于同步更新子代理派生器）。
    pub registry: Option<Arc<ToolRegistry>>,
    /// 可选替换执行沙箱与沙箱开关状态。
    pub sandbox: Option<(Arc<dyn ExecutionSandbox>, bool)>,
    /// 可选替换权限策略引擎（保留既有会话级工具放行集合）。
    pub policy: Option<PolicyEngine>,
    /// 可选原子替换委托审批路由器（`Some(None)` 切回人工审批，`None` 保持现值）。
    pub reviewer: Option<Option<crate::approval::ApprovalRouter>>,
}

impl RuntimeReconfigSpec {
    /// Project all live limits and model settings from a resolved runtime config.
    /// Optional adapters stay installed unless the caller supplies replacements.
    pub fn from_config(
        cfg: &RuntimeConfig,
        provider: Arc<dyn ModelProvider>,
        compactor: Arc<dyn CompactionStrategy>,
    ) -> Self {
        let model_id = cfg
            .projection
            .model_override
            .clone()
            .unwrap_or_else(|| cfg.model.clone());
        Self {
            model_id,
            provider_id: cfg.provider.clone(),
            provider,
            compactor,
            budget: cfg.budget,
            max_tokens: cfg.projection.max_tokens,
            thinking: cfg.projection.thinking.clone(),
            cache_ttl: cfg.projection.cache_ttl,
            max_turn_steps: cfg.max_turn_steps,
            max_turn_duration: None,
            max_provider_retries: None,
            max_token_continuations: None,
            max_todo_closure_nudges: None,
            doom_loop_warn_threshold: None,
            doom_loop_break_threshold: None,
            no_progress_warn_threshold: None,
            no_progress_break_threshold: None,
            max_consecutive_error_steps: None,
            synthesize_on_max_steps: None,
            restore_mode_on_fork: None,
            restore_bypass_modes_on_fork: None,
            read_only_locked: None,
            lock_model_on_fork: None,
            lock_thinking_on_fork: None,
            record_audit_entries: true,
            registry: None,
            sandbox: None,
            policy: None,
            reviewer: None,
        }
        .with_runtime_config(cfg)
    }

    /// 附带 Provider 标识的链式构建辅助方法。
    #[must_use]
    pub fn with_provider_id(mut self, provider_id: Option<String>) -> Self {
        self.provider_id = provider_id;
        self
    }

    /// 从完整的 [`RuntimeConfig`] 同步全部护栏、超时、重试、总结与分叉恢复策略字段。
    #[must_use]
    pub const fn with_runtime_config(mut self, cfg: &RuntimeConfig) -> Self {
        self.max_turn_steps = cfg.max_turn_steps;
        self.max_turn_duration = Some(cfg.max_turn_duration);
        self.max_provider_retries = Some(cfg.max_provider_retries);
        self.max_token_continuations = Some(cfg.max_token_continuations);
        self.max_todo_closure_nudges = Some(cfg.max_todo_closure_nudges);
        self.doom_loop_warn_threshold = Some(cfg.doom_loop_warn_threshold);
        self.doom_loop_break_threshold = Some(cfg.doom_loop_break_threshold);
        self.no_progress_warn_threshold = Some(cfg.no_progress_warn_threshold);
        self.no_progress_break_threshold = Some(cfg.no_progress_break_threshold);
        self.max_consecutive_error_steps = Some(cfg.max_consecutive_error_steps);
        self.synthesize_on_max_steps = Some(cfg.synthesize_on_max_steps);
        self.restore_mode_on_fork = Some(cfg.restore_mode_on_fork);
        self.restore_bypass_modes_on_fork = Some(cfg.restore_bypass_modes_on_fork);
        self.read_only_locked = Some(cfg.read_only_locked);
        self.lock_model_on_fork = Some(cfg.lock_model_on_fork);
        self.lock_thinking_on_fork = Some(cfg.lock_thinking_on_fork);
        self
    }

    /// 设置是否向会话 DAG 写入 `ModelChanged`/`PolicyModeChanged` 审计节点。
    #[must_use]
    pub const fn with_record_audit_entries(mut self, record: bool) -> Self {
        self.record_audit_entries = record;
        self
    }
}

impl fmt::Debug for RuntimeReconfigSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeReconfigSpec")
            .field("model_id", &self.model_id)
            .field("provider_id", &self.provider_id)
            .field("budget", &self.budget)
            .field("max_tokens", &self.max_tokens)
            .field("thinking", &self.thinking)
            .field("cache_ttl", &self.cache_ttl)
            .field("max_turn_steps", &self.max_turn_steps)
            .field("max_turn_duration", &self.max_turn_duration)
            .field("max_provider_retries", &self.max_provider_retries)
            .field("max_token_continuations", &self.max_token_continuations)
            .field("max_todo_closure_nudges", &self.max_todo_closure_nudges)
            .field("doom_loop_warn_threshold", &self.doom_loop_warn_threshold)
            .field("doom_loop_break_threshold", &self.doom_loop_break_threshold)
            .field(
                "no_progress_warn_threshold",
                &self.no_progress_warn_threshold,
            )
            .field(
                "no_progress_break_threshold",
                &self.no_progress_break_threshold,
            )
            .field(
                "max_consecutive_error_steps",
                &self.max_consecutive_error_steps,
            )
            .field("synthesize_on_max_steps", &self.synthesize_on_max_steps)
            .field("record_audit_entries", &self.record_audit_entries)
            .field("has_registry_override", &self.registry.is_some())
            .field("has_sandbox_override", &self.sandbox.is_some())
            .field("has_policy_override", &self.policy.is_some())
            .finish_non_exhaustive()
    }
}

/// Effective branch settings used to resynchronize clients after a fork.
/// Respects launch locks and live settings. Does not project messages or copy tool schemas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BranchState {
    pub session_id: SessionId,
    pub head_entry_id: Option<EntryId>,
    pub model: String,
    pub provider: Option<String>,
    pub policy_mode: PolicyMode,
    pub thinking: ThinkingConfig,
    pub todos: Vec<TodoItem>,
}

/// 会话运行时的只读全量状态快照（包括工具定义、回退点与审批详情）。
#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    /// 当前会话 ID。
    pub session_id: SessionId,
    /// 会话标题（如已通过 `/rename` 设置）。
    pub title: Option<String>,
    /// 会话绑定的工作区根目录。
    pub workspace_root: Option<String>,
    /// 当前生效的模型标识。
    pub model: String,
    /// 当前生效的 Provider 标识（如有）。
    pub provider: Option<String>,
    /// 当前活跃分支尖端节点 ID。
    pub head_entry_id: Option<EntryId>,
    /// 当前策略评估模式。
    pub policy_mode: PolicyMode,
    /// 当前思考/推理配置。
    pub thinking: ThinkingConfig,
    /// 当前上下文预算。
    pub budget: ContextBudget,
    /// 当前会话累计 Token 消耗。
    pub cumulative_usage: TokenUsage,
    /// 当前会话已授予的 `ApproveForSession` 工具列表。
    pub session_approved_tools: BTreeSet<String>,
    /// 当前会话已授予的 `ApprovePatternForSession` 细粒度作用域模式（按工具名分组）。
    pub session_approved_patterns: std::collections::BTreeMap<String, BTreeSet<String>>,
    /// 当前注册表中的全部工具规格。
    pub tools: Vec<ToolSpec>,
    /// 上下文窗口拆解详情。
    pub context: ContextBreakdown,
    /// 活跃分支上的全部可回退轮次节点。
    pub rewind_points: Vec<RewindPoint>,
    /// 活跃分支上的最新结构化任务清单。
    pub todos: Vec<TodoItem>,
}

/// 面向状态栏的只读摘要，不收集工具定义、审批列表和回退点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStatus {
    /// 当前会话 ID。
    pub session_id: SessionId,
    /// 会话标题（如已通过 `/rename` 设置）。
    pub title: Option<String>,
    /// 会话绑定的工作区根目录。
    pub workspace_root: Option<String>,
    /// 当前生效的模型标识。
    pub model: String,
    /// 当前生效的 Provider 标识（如有）。
    pub provider: Option<String>,
    /// 当前活跃分支尖端节点 ID。
    pub head_entry_id: Option<EntryId>,
    /// 当前策略评估模式。
    pub policy_mode: PolicyMode,
    /// 当前思考/推理配置。
    pub thinking: ThinkingConfig,
    /// 当前上下文预算。
    pub budget: ContextBudget,
    /// 当前会话累计 Token 消耗。
    pub cumulative_usage: TokenUsage,
    /// 上下文窗口拆解详情。
    pub context: ContextBreakdown,
    /// 活跃分支上的最新结构化任务清单。
    pub todos: Vec<TodoItem>,
}

/// 工具目录与本次会话的审批状态，不触发历史投影。
#[derive(Debug, Clone)]
pub struct SessionToolPolicy {
    /// 会话 ID。
    pub session_id: SessionId,
    /// 当前策略。
    pub policy_mode: PolicyMode,
    /// 当前会话已授予的 `ApproveForSession` 工具列表。
    pub session_approved_tools: BTreeSet<String>,
    /// 当前会话已授予的 `ApprovePatternForSession` 细粒度作用域模式（按工具名分组）。
    pub session_approved_patterns: std::collections::BTreeMap<String, BTreeSet<String>>,
    /// 当前注册表中的全部工具规格。
    pub tools: Vec<ToolSpec>,
}
