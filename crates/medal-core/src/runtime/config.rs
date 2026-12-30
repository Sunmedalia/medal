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
    /// 基础系统提示词。
    pub system_prompt: String,
    /// 约束沙箱与相对路径解析的工作区根目录。
    pub workspace_root: PathBuf,
    /// 上下文窗口与主动压缩预算。
    pub budget: ContextBudget,
    /// 投影生成参数（温度、思考预算、Cache 开关等）。
    pub projection: ProjectionConfig,
    /// 工具大输出截断与落盘保护配置。
    pub truncation: TruncationConfig,
    /// 单次工具调用默认超时上限。
    pub default_tool_timeout: Duration,
    /// 单轮 Turn 允许的最大模型-工具推理迭代步数，防止死循环。
    pub max_turn_steps: usize,
    /// 模型瞬时/限流错误最大重试次数。
    pub max_provider_retries: usize,
    /// 指数退避重试的基础间隔。
    pub retry_base_delay: Duration,
    /// 退避重试与服务端 `Retry-After` 的最大等待上限。
    pub max_retry_delay: Duration,
    /// 上行控制指令有界通道容量。
    pub command_channel_capacity: usize,
    /// 下行事件流有界通道容量（无损传递，慢消费会施加背压而非丢事件）。
    pub event_channel_capacity: usize,
    /// 是否以非交互子代理模式运行。
    pub is_subagent: bool,
    /// 是否允许工具通过 `ask_user` 向人类用户发起交互式提问（无头模式与子代理应为 `false`）。
    pub allow_user_questions: bool,
    /// 达到 `max_turn_steps` 后是否自动执行一次总结推理步（子代理默认开启，主运行时默认关闭）。
    pub synthesize_on_max_steps: bool,
    /// 是否向策略上下文声明已启用 OS 沙箱。
    pub sandbox_enabled: bool,
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            model: "claude-sonnet-5-6".to_owned(),
            system_prompt: "You are a helpful AI assistant.".to_owned(),
            workspace_root: PathBuf::from("."),
            budget: ContextBudget::default(),
            projection: ProjectionConfig::default(),
            truncation: TruncationConfig::default(),
            default_tool_timeout: Duration::from_secs(120),
            max_turn_steps: 32,
            max_provider_retries: 3,
            retry_base_delay: Duration::from_millis(250),
            max_retry_delay: Duration::from_secs(30),
            command_channel_capacity: 64,
            event_channel_capacity: 256,
            is_subagent: false,
            allow_user_questions: false,
            synthesize_on_max_steps: false,
            sandbox_enabled: false,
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

impl fmt::Debug for ModelSwitchSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelSwitchSpec")
            .field("model_id", &self.model_id)
            .field("budget", &self.budget)
            .field("max_tokens", &self.max_tokens)
            .field("thinking", &self.thinking)
            .field("cache_ttl", &self.cache_ttl)
            .field("has_registry_override", &self.registry.is_some())
            .finish_non_exhaustive()
    }
}

/// 运行中热重载凭据、网关、沙箱、缓存窗口或步数上限时提供的运行时重配置规格。
///
/// 与 [`ModelSwitchSpec`] 的区别在于：当 `model_id` 未发生变更时，不会向会话 DAG 追加冗余的
/// `ModelChanged` 审计节点，适用于 TUI 内通过 `/login` 或 `/settings` 原地修复配置。
pub struct RuntimeReconfigSpec {
    /// 目标模型标识。
    pub model_id: String,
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
    /// 单轮 Turn 最大推理-工具循环步数。
    pub max_turn_steps: usize,
    /// 可选替换工具注册表（用于同步更新子代理派生器）。
    pub registry: Option<Arc<ToolRegistry>>,
    /// 可选替换执行沙箱与沙箱开关状态。
    pub sandbox: Option<(Arc<dyn ExecutionSandbox>, bool)>,
    /// 可选替换权限策略引擎（保留既有会话级工具放行集合）。
    pub policy: Option<PolicyEngine>,
}

impl fmt::Debug for RuntimeReconfigSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RuntimeReconfigSpec")
            .field("model_id", &self.model_id)
            .field("budget", &self.budget)
            .field("max_tokens", &self.max_tokens)
            .field("thinking", &self.thinking)
            .field("cache_ttl", &self.cache_ttl)
            .field("max_turn_steps", &self.max_turn_steps)
            .field("has_registry_override", &self.registry.is_some())
            .field("has_sandbox_override", &self.sandbox.is_some())
            .field("has_policy_override", &self.policy.is_some())
            .finish_non_exhaustive()
    }
}

/// 会话运行时的只读全量状态快照（供 `/status`、`/context`、`/tools`、`/rewind` 与 `/permissions` 使用）。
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
