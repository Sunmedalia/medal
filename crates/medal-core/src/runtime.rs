//! 异步会话运行时内核（`Imperative Shell`）：Actor 控制环、Turn 推理循环、重试与溢出自动恢复。
//!
//! # 并发与死锁免疫设计
//! 1. **顶层 `tokio::select!` 永不阻塞指令面**：Actor 主循环同时轮询控制指令通道 `cmd_rx` 与
//!    当前活跃 Turn 任务 `JoinHandle`。因此当 Turn 内的工具因等待人工确认而挂起时，Actor 仍能
//!    立刻接收 `Command::ApproveTool`、`Command::Cancel`、`Command::Steer` 或 `Command::SetPolicyMode`；
//! 2. **单写者日记账（`SessionJournal`）**：所有对持久化存储与内存 [`SessionState`] 的追加写入
//!    均经过同一个串行写锁，保证“先落盘再推进内存 `HEAD`”，杜绝状态分叉；
//! 3. **树形结构化取消**：`session_token -> turn_token -> batch_token / subagent_token`，任一层级
//!    中断自动级联清理全部在途流与子任务。

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use medal_protocol::{
    AgentEvent, CacheTtl, Command, ContentBlock, EntryId, EntryPayload, ErrorCode, Message,
    PolicyMode, Role, SessionEntry, SessionId, StopReason, ThinkingConfig, TodoItem, TokenUsage,
    ToolCall, ToolCallId, ToolSpec, TurnId, UserQuestionResponse,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::compaction::{DeterministicCompactor, apply_equal_jitter};
use crate::context::{
    ContextBreakdown, ContextBudget, ContextProjector, ProjectionConfig, TokenEstimator,
    find_active_prune_watermark, plan_micro_compaction, project_messages_slice,
    resolve_effective_system_prompt,
};
use crate::error::{CoreError, ProviderError, StateError};
use crate::pipeline::{ApprovalBroker, MalformedInputMap, ToolPipeline};
use crate::policy::PolicyEngine;
use crate::ports::{
    CompactionCachePrefix, CompactionRequest, CompactionStrategy, ExecutionSandbox, Hook,
    ModelProvider, ModelRequest, ModelStreamEvent, SessionStore, TurnHookAction,
    UserQuestionBroker,
};
use crate::state::{RewindPoint, SessionState};
use crate::tool::ToolRegistry;
use crate::truncation::TruncationConfig;

// =============================================================================
// 1. 运行时配置、依赖包与外部控制句柄（SessionHandle）
// =============================================================================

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

/// 由外层组合根注入 [`AgentRuntime`] 的全部 Port Trait 实现依赖。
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

/// 调用方（CLI、TUI、Server 或父 Agent）持有的会话控制句柄，可廉价 `Clone`。
#[derive(Clone)]
pub struct SessionHandle {
    session_id: SessionId,
    cmd_tx: mpsc::Sender<ActorMessage>,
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

enum ActorMessage {
    Command(Command),
    SwitchModel {
        spec: Box<ModelSwitchSpec>,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    Reconfigure {
        spec: Box<RuntimeReconfigSpec>,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    UpdateSystemPrompt {
        system_prompt: String,
        reply: oneshot::Sender<Result<(), CoreError>>,
    },
    Snapshot {
        reply: oneshot::Sender<Result<SessionSnapshot, CoreError>>,
    },
    ActiveBranch {
        reply: oneshot::Sender<Result<Vec<SessionEntry>, CoreError>>,
    },
}

impl fmt::Debug for SessionHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionHandle")
            .field("session_id", &self.session_id)
            .finish_non_exhaustive()
    }
}

impl SessionHandle {
    /// 返回绑定的会话 ID。
    pub const fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// 发送任意协议 [`Command`] 到会话运行时。
    pub async fn send(&self, cmd: Command) -> Result<(), CoreError> {
        self.cmd_tx
            .send(ActorMessage::Command(cmd))
            .await
            .map_err(|_| CoreError::Config {
                message: "session runtime channel is closed".to_owned(),
            })
    }

    /// 发起一轮纯文本对话 Turn。
    pub async fn prompt(&self, text: impl Into<String>) -> Result<(), CoreError> {
        self.prompt_blocks(vec![ContentBlock::text(text)]).await
    }

    /// 使用多内容块发起一轮对话 Turn。
    pub async fn prompt_blocks(&self, content: Vec<ContentBlock>) -> Result<(), CoreError> {
        self.send(Command::Prompt { content }).await
    }

    /// 在 Turn 运行中途注入纠偏引导内容。
    pub async fn steer(&self, text: impl Into<String>) -> Result<(), CoreError> {
        self.send(Command::Steer {
            content: vec![ContentBlock::text(text)],
        })
        .await
    }

    /// 取消当前正在运行的 Turn。
    pub async fn cancel(&self) -> Result<(), CoreError> {
        self.send(Command::Cancel).await
    }

    /// 回复挂起的人工审批请求。
    pub async fn approve_tool(
        &self,
        call_id: ToolCallId,
        decision: medal_protocol::ApprovalDecision,
    ) -> Result<(), CoreError> {
        self.send(Command::ApproveTool { call_id, decision }).await
    }

    /// 回复挂起的 `ask_user` 用户提问请求。
    pub async fn answer_user_question(
        &self,
        call_id: ToolCallId,
        response: UserQuestionResponse,
    ) -> Result<(), CoreError> {
        self.send(Command::AnswerUserQuestion { call_id, response })
            .await
    }

    /// 运行中动态切换 [`PolicyMode`]（支持切入/退出 Bypass 或 `Plan` 模式并在会话日志审计留痕）。
    pub async fn set_policy_mode(&self, mode: PolicyMode) -> Result<(), CoreError> {
        self.send(Command::SetPolicyMode { mode }).await
    }

    /// 动态更新推理/思考配置（如 `/effort`）。
    pub async fn set_thinking(&self, thinking: ThinkingConfig) -> Result<(), CoreError> {
        self.send(Command::SetThinking { thinking }).await
    }

    /// 更新当前会话标题并写入事件日志（如 `/rename`）。
    pub async fn rename_session(&self, title: impl Into<String>) -> Result<(), CoreError> {
        self.send(Command::RenameSession {
            title: title.into(),
        })
        .await
    }

    /// 清空当前会话已授予的工具级临时放行许可。
    pub async fn clear_session_approvals(&self) -> Result<(), CoreError> {
        self.send(Command::ClearSessionApprovals).await
    }

    /// 在空闲时热切换当前会话的底层模型与 Provider，并写入 `ModelChanged` 审计节点。
    pub async fn switch_model(&self, spec: ModelSwitchSpec) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorMessage::SwitchModel {
                spec: Box::new(spec),
                reply: tx,
            })
            .await
            .map_err(|_| CoreError::Config {
                message: "session runtime channel is closed".to_owned(),
            })?;
        rx.await.map_err(|_| CoreError::Config {
            message: "session runtime terminated before acknowledging model switch".to_owned(),
        })?
    }

    /// 在空闲时热重载运行时 Provider、沙箱、策略与预算配置；仅在模型 ID 变更时记录 `ModelChanged`。
    pub async fn reconfigure(&self, spec: RuntimeReconfigSpec) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorMessage::Reconfigure {
                spec: Box::new(spec),
                reply: tx,
            })
            .await
            .map_err(|_| CoreError::Config {
                message: "session runtime channel is closed".to_owned(),
            })?;
        rx.await.map_err(|_| CoreError::Config {
            message: "session runtime terminated before acknowledging reconfiguration".to_owned(),
        })?
    }

    /// 在空闲时热更新当前会话的系统提示词（用于 `/memory reload` 或 `/settings load_project_memory` 立即生效）。
    pub async fn update_system_prompt(&self, system_prompt: String) -> Result<(), CoreError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorMessage::UpdateSystemPrompt {
                system_prompt,
                reply: tx,
            })
            .await
            .map_err(|_| CoreError::Config {
                message: "session runtime channel is closed".to_owned(),
            })?;
        rx.await.map_err(|_| CoreError::Config {
            message: "session runtime terminated before acknowledging system prompt update"
                .to_owned(),
        })?
    }

    /// 获取当前运行时的只读全量状态快照（上下文拆解、工具表、策略模式与回退点）。
    pub async fn snapshot(&self) -> Result<SessionSnapshot, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorMessage::Snapshot { reply: tx })
            .await
            .map_err(|_| CoreError::Config {
                message: "session runtime channel is closed".to_owned(),
            })?;
        rx.await.map_err(|_| CoreError::Config {
            message: "session runtime terminated before returning snapshot".to_owned(),
        })?
    }

    /// 返回当前活跃分支从根节点到 `HEAD` 的正序持久化条目列表（用于 TUI 会话重放）。
    pub async fn active_branch(&self) -> Result<Vec<SessionEntry>, CoreError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ActorMessage::ActiveBranch { reply: tx })
            .await
            .map_err(|_| CoreError::Config {
                message: "session runtime channel is closed".to_owned(),
            })?;
        rx.await.map_err(|_| CoreError::Config {
            message: "session runtime terminated before returning active branch".to_owned(),
        })?
    }

    /// 在空闲时主动触发上下文压缩。
    pub async fn compact(&self, instructions: Option<String>) -> Result<(), CoreError> {
        self.send(Command::Compact { instructions }).await
    }

    /// 在空闲时将活跃分支 `HEAD` 无损切换至历史节点。
    pub async fn fork(&self, from_entry_id: EntryId) -> Result<(), CoreError> {
        self.send(Command::Fork { from_entry_id }).await
    }

    /// 优雅关闭会话运行时。
    pub async fn shutdown(&self) -> Result<(), CoreError> {
        self.send(Command::Shutdown).await
    }
}

// =============================================================================
// 2. 会话运行时启动入口与 Actor 控制主循环
// =============================================================================

/// 驱动单个 Agent 会话的异步运行时 Actor 入口。
#[derive(Debug, Clone, Copy)]
pub struct AgentRuntime;

impl AgentRuntime {
    /// 初始化一个全新会话，持久化 `SessionCreated` 根节点并启动后台 Actor。
    pub async fn spawn_new(
        config: RuntimeConfig,
        deps: RuntimeDeps,
    ) -> Result<(SessionHandle, mpsc::Receiver<AgentEvent>), CoreError> {
        let session_id = SessionId::new();
        let mut state = SessionState::new(session_id);
        let root = SessionEntry::new(
            None,
            now_ms(),
            EntryPayload::SessionCreated {
                model: config.model.clone(),
                system_prompt: config.system_prompt.clone(),
                workspace_root: Some(config.workspace_root.display().to_string()),
            },
        );
        deps.store.append(&session_id, &root).await?;
        state.apply(root)?;

        Self::spawn_actor(state, config, deps).await
    }

    /// 从持久化 [`SessionStore`] 恢复已有会话（重建 DAG，权限取自当前调用方）并启动后台 Actor。
    pub async fn resume(
        session_id: SessionId,
        mut config: RuntimeConfig,
        deps: RuntimeDeps,
    ) -> Result<(SessionHandle, mpsc::Receiver<AgentEvent>), CoreError> {
        let entries = deps.store.load_entries(&session_id).await?;
        let state = SessionState::from_entries(session_id, entries)?;
        if state.is_empty() {
            return Err(CoreError::State(StateError::EmptySession));
        }

        // 历史 PolicyModeChanged 只用于审计。投影和压缩必须使用本次 Provider 绑定的模型。
        config
            .projection
            .model_override
            .get_or_insert_with(|| config.model.clone());
        // 若调用方未在启动配置中显式启用思考模式，则延续活跃分支上持久化的 ThinkingChanged。
        if !config.projection.thinking.is_enabled()
            && let Some(saved_thinking) = state.thinking().cloned()
        {
            config.projection.thinking = saved_thinking;
        }

        Self::spawn_actor(state, config, deps).await
    }

    async fn spawn_actor(
        state: SessionState,
        config: RuntimeConfig,
        deps: RuntimeDeps,
    ) -> Result<(SessionHandle, mpsc::Receiver<AgentEvent>), CoreError> {
        let session_id = state.session_id();
        let head_entry_id = state.head();

        let (cmd_tx, cmd_rx) = mpsc::channel(config.command_channel_capacity.max(8));
        let (event_tx, event_rx) = mpsc::channel(config.event_channel_capacity.max(16));

        // 优先投递 SessionReady 确保调用方收到的第一条事件永远是会话就绪信号。
        let _ = event_tx
            .send(AgentEvent::SessionReady {
                session_id,
                head_entry_id,
            })
            .await;

        let actor = SessionActor::new(state, config, deps, cmd_rx, event_tx);
        tokio::spawn(actor.run());

        Ok((SessionHandle { session_id, cmd_tx }, event_rx))
    }
}

/// 串行守护持久化存储与内存 DAG 状态一致性的单写者日记账。
#[derive(Clone)]
struct SessionJournal {
    session_id: SessionId,
    state: Arc<RwLock<SessionState>>,
    store: Arc<dyn SessionStore>,
    write_lock: Arc<Mutex<()>>,
}

impl SessionJournal {
    fn new(state: SessionState, store: Arc<dyn SessionStore>) -> Self {
        let session_id = state.session_id();
        Self {
            session_id,
            state: Arc::new(RwLock::new(state)),
            store,
            write_lock: Arc::new(Mutex::new(())),
        }
    }

    async fn append_payload(&self, payload: EntryPayload) -> Result<SessionEntry, CoreError> {
        let _guard = self.write_lock.lock().await;
        let parent_id = self.state.read().await.head();
        let entry = SessionEntry::new(parent_id, now_ms(), payload);
        // 严格“先持久化，再更新内存状态”，若磁盘失败则内存保持干净不变
        self.store.append(&self.session_id, &entry).await?;
        self.state.write().await.apply(entry.clone())?;
        Ok(entry)
    }

    async fn fork_to(&self, target_entry_id: EntryId) -> Result<EntryId, CoreError> {
        let _guard = self.write_lock.lock().await;
        if self.state.read().await.get(target_entry_id).is_none() {
            return Err(CoreError::State(StateError::UnknownEntry(target_entry_id)));
        }
        let entry = SessionEntry::new(
            Some(target_entry_id),
            now_ms(),
            EntryPayload::BranchSwitched { target_entry_id },
        );
        // 先落盘 BranchSwitched 审计节点，保证未发新消息前重启依然精准停留在目标分叉点
        self.store.append(&self.session_id, &entry).await?;
        self.state.write().await.apply(entry)?;
        Ok(target_entry_id)
    }

    async fn with_state<R>(&self, f: impl FnOnce(&SessionState) -> R) -> R {
        let guard = self.state.read().await;
        f(&guard)
    }
}

enum ActiveTask {
    Turn(ActiveTurn),
    Compaction(ActiveCompaction),
}

enum CompletedTask {
    Turn(
        TurnId,
        Result<(TokenUsage, StopReason), tokio::task::JoinError>,
    ),
    Compaction(Result<Result<Option<SessionEntry>, CoreError>, tokio::task::JoinError>),
}

struct ActiveTurn {
    token: CancellationToken,
    turn_id: TurnId,
    handle: JoinHandle<(TokenUsage, StopReason)>,
}

struct ActiveCompaction {
    token: CancellationToken,
    handle: JoinHandle<Result<Option<SessionEntry>, CoreError>>,
}

struct SessionActor {
    config: RuntimeConfig,
    deps: RuntimeDeps,
    journal: SessionJournal,
    policy: Arc<RwLock<PolicyEngine>>,
    policy_revision: Arc<watch::Sender<u64>>,
    thinking: Arc<RwLock<ThinkingConfig>>,
    initial_thinking: ThinkingConfig,
    usage_anchor_after: Arc<RwLock<Option<EntryId>>>,
    pending_policy_mode: Option<(PolicyMode, PolicyMode)>,
    pending_thinking: Option<ThinkingConfig>,
    pending_rename: Option<String>,
    hooks: Arc<Vec<Arc<dyn Hook>>>,
    approvals: ApprovalBroker,
    questions: UserQuestionBroker,
    steer_queue: Arc<Mutex<VecDeque<Vec<ContentBlock>>>>,
    session_token: CancellationToken,
    cmd_rx: mpsc::Receiver<ActorMessage>,
    event_tx: mpsc::Sender<AgentEvent>,
    active_task: Option<ActiveTask>,
}

impl SessionActor {
    fn new(
        state: SessionState,
        config: RuntimeConfig,
        deps: RuntimeDeps,
        cmd_rx: mpsc::Receiver<ActorMessage>,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Self {
        let initial_anchor_after = if config.projection.system_prompt_override.is_some()
            || config.projection.system_prompt_suffix.is_some()
        {
            state.head()
        } else {
            None
        };
        let journal = SessionJournal::new(state, Arc::clone(&deps.store));
        let policy = Arc::new(RwLock::new(deps.policy.clone()));
        let (policy_revision_tx, _policy_revision_rx) = watch::channel(0_u64);
        let initial_thinking = config.projection.thinking.clone();
        let thinking = Arc::new(RwLock::new(initial_thinking.clone()));
        let hooks = Arc::new(deps.hooks.clone());
        Self {
            config,
            deps,
            journal,
            policy,
            policy_revision: Arc::new(policy_revision_tx),
            thinking,
            initial_thinking,
            usage_anchor_after: Arc::new(RwLock::new(initial_anchor_after)),
            pending_policy_mode: None,
            pending_thinking: None,
            pending_rename: None,
            hooks,
            approvals: ApprovalBroker::new(),
            questions: UserQuestionBroker::new(),
            steer_queue: Arc::new(Mutex::new(VecDeque::new())),
            session_token: CancellationToken::new(),
            cmd_rx,
            event_tx,
            active_task: None,
        }
    }

    async fn wait_active_task(active_task: Option<&mut ActiveTask>) -> CompletedTask {
        match active_task {
            Some(ActiveTask::Turn(turn)) => {
                let result = (&mut turn.handle).await;
                // Cancel 也可能落在 run_loop 返回与 after_turn 完成之间。
                let result = result.map(|(usage, reason)| {
                    if turn.token.is_cancelled() && reason != StopReason::Failed {
                        (usage, StopReason::Cancelled)
                    } else {
                        (usage, reason)
                    }
                });
                CompletedTask::Turn(turn.turn_id, result)
            }
            Some(ActiveTask::Compaction(comp)) => {
                CompletedTask::Compaction((&mut comp.handle).await)
            }
            None => std::future::pending().await,
        }
    }

    async fn run(mut self) {
        loop {
            tokio::select! {
                maybe_msg = self.cmd_rx.recv() => {
                    match maybe_msg {
                        Some(ActorMessage::Command(Command::Shutdown)) | None => {
                            self.shutdown_active_task().await;
                            break;
                        }
                        Some(ActorMessage::Command(cmd)) => {
                            self.handle_command(cmd).await;
                        }
                        Some(ActorMessage::SwitchModel { spec, reply }) => {
                            let res = self.handle_switch_model(*spec).await;
                            let _ = reply.send(res);
                        }
                        Some(ActorMessage::Reconfigure { spec, reply }) => {
                            let res = self.handle_reconfigure(*spec).await;
                            let _ = reply.send(res);
                        }
                        Some(ActorMessage::UpdateSystemPrompt {
                            system_prompt,
                            reply,
                        }) => {
                            let res = self.handle_update_system_prompt(system_prompt).await;
                            let _ = reply.send(res);
                        }
                        Some(ActorMessage::Snapshot { reply }) => {
                            let res = self.build_snapshot().await;
                            let _ = reply.send(res);
                        }
                        Some(ActorMessage::ActiveBranch { reply }) => {
                            let res = self
                                .journal
                                .with_state(|state| {
                                    state
                                        .active_branch()
                                        .map(|branch| branch.into_iter().cloned().collect())
                                        .map_err(CoreError::State)
                                })
                                .await;
                            let _ = reply.send(res);
                        }
                    }
                }
                completed = Self::wait_active_task(self.active_task.as_mut()), if self.active_task.is_some() => {
                    // 先转为空闲再发布完成事件，订阅方此时即可提交下一轮。
                    self.active_task = None;
                    match completed {
                        CompletedTask::Turn(turn_id, res) => self.finish_turn(turn_id, res).await,
                        CompletedTask::Compaction(res) => self.finish_compaction(res).await,
                    }
                }
            }
        }
    }

    async fn finish_turn(
        &mut self,
        turn_id: TurnId,
        result: Result<(TokenUsage, StopReason), tokio::task::JoinError>,
    ) {
        let (usage, stop_reason) = match result {
            Ok(outcome) => outcome,
            Err(err) => {
                self.emit_error(
                    Some(turn_id),
                    ErrorCode::Internal,
                    format!("turn task panicked or aborted: {err}"),
                    true,
                )
                .await;
                (TokenUsage::default(), StopReason::Failed)
            }
        };
        self.flush_deferred_config_entries().await;
        let _ = self
            .event_tx
            .send(AgentEvent::TurnCompleted {
                turn_id,
                usage,
                stop_reason,
            })
            .await;

        if matches!(stop_reason, StopReason::Cancelled | StopReason::Failed) {
            self.steer_queue.lock().await.clear();
            return;
        }

        // 若 Turn 临近结束窗口内刚好到达新的 Steer 指令，立即接续启动下一轮，避免静默丢失
        let pending_steers: Vec<ContentBlock> = {
            let mut queue = self.steer_queue.lock().await;
            queue.drain(..).flatten().collect()
        };
        if !pending_steers.is_empty() {
            self.start_turn(pending_steers).await;
        }
    }

    async fn finish_compaction(
        &self,
        result: Result<Result<Option<SessionEntry>, CoreError>, tokio::task::JoinError>,
    ) {
        match result {
            Ok(Ok(Some(cp))) => {
                if let EntryPayload::CompactionCheckpoint {
                    covers_up_to,
                    estimated_tokens,
                    ..
                } = cp.payload
                {
                    let _ = self
                        .event_tx
                        .send(AgentEvent::ContextCompacted {
                            checkpoint_id: cp.id,
                            covers_up_to,
                            estimated_tokens,
                        })
                        .await;
                }
            }
            Ok(Ok(None)) => {
                self.emit_error(
                    None,
                    ErrorCode::InvalidState,
                    "nothing to compact in active branch".to_owned(),
                    true,
                )
                .await;
            }
            Ok(Err(CoreError::Cancelled)) => {
                self.emit_error(
                    None,
                    ErrorCode::Cancelled,
                    "compaction cancelled".to_owned(),
                    true,
                )
                .await;
            }
            Ok(Err(err)) => {
                self.emit_error(None, map_error_code(&err), err.to_string(), true)
                    .await;
            }
            Err(err) => {
                self.emit_error(
                    None,
                    ErrorCode::Internal,
                    format!("compaction task panicked or aborted: {err}"),
                    true,
                )
                .await;
            }
        }
    }

    async fn handle_command(&mut self, cmd: Command) {
        match cmd {
            Command::ApproveTool { call_id, decision } => {
                if !self.approvals.resolve(&call_id, decision).await {
                    self.emit_error(
                        None,
                        ErrorCode::InvalidState,
                        format!("no pending approval found for tool call '{call_id}'"),
                        true,
                    )
                    .await;
                }
            }
            Command::AnswerUserQuestion { call_id, response } => {
                if !self.questions.resolve(&call_id, response).await {
                    self.emit_error(
                        None,
                        ErrorCode::InvalidState,
                        format!("no pending user question found for tool call '{call_id}'"),
                        true,
                    )
                    .await;
                }
            }
            Command::Cancel => self.cancel_active_task().await,
            Command::Steer { content } => self.handle_steer(content).await,
            Command::SetPolicyMode { mode } => self.handle_set_policy_mode(mode).await,
            Command::SetThinking { thinking } => self.handle_set_thinking(thinking).await,
            Command::RenameSession { title } => self.handle_rename_session(title).await,
            Command::ClearSessionApprovals => {
                let cleared_count = self.policy.write().await.clear_session_approvals();
                let _ = self
                    .event_tx
                    .send(AgentEvent::SessionApprovalsCleared { cleared_count })
                    .await;
            }
            Command::Prompt { content } => self.handle_prompt_command(content).await,
            Command::Compact { instructions } => {
                if self.active_task.is_some() {
                    self.emit_busy_error("cannot compact session while a task is active")
                        .await;
                } else {
                    self.start_manual_compact(instructions);
                }
            }
            Command::Fork { from_entry_id } => {
                if self.active_task.is_some() {
                    self.emit_busy_error("cannot fork session while a task is active")
                        .await;
                } else {
                    self.handle_fork(from_entry_id).await;
                }
            }
            Command::Shutdown => {}
            _ => {
                self.emit_error(
                    None,
                    ErrorCode::InvalidState,
                    "unsupported command received by runtime".to_owned(),
                    true,
                )
                .await;
            }
        }
    }

    async fn emit_busy_error(&self, message: &str) {
        self.emit_error(None, ErrorCode::InvalidState, message.to_owned(), true)
            .await;
    }

    async fn cancel_active_task(&self) {
        match &self.active_task {
            Some(ActiveTask::Turn(turn)) => {
                turn.token.cancel();
                self.steer_queue.lock().await.clear();
                self.approvals.cancel_all().await;
                self.questions.cancel_all().await;
            }
            Some(ActiveTask::Compaction(comp)) => comp.token.cancel(),
            None => {}
        }
    }

    async fn handle_steer(&mut self, content: Vec<ContentBlock>) {
        match &self.active_task {
            Some(ActiveTask::Turn(_)) => self.steer_queue.lock().await.push_back(content),
            Some(ActiveTask::Compaction(_)) => {
                self.emit_busy_error("cannot steer while compaction is active")
                    .await;
            }
            None => self.start_turn(content).await,
        }
    }

    async fn handle_prompt_command(&mut self, content: Vec<ContentBlock>) {
        if self.active_task.is_some() {
            self.emit_busy_error(
                "cannot start a new prompt while a task is active; use Steer or Cancel",
            )
            .await;
        } else {
            self.steer_queue.lock().await.clear();
            self.start_turn(content).await;
        }
    }

    async fn invalidate_usage_anchor(&self) {
        let head = self.journal.with_state(SessionState::head).await;
        *self.usage_anchor_after.write().await = head;
    }

    async fn flush_deferred_config_entries(&mut self) {
        if let Some((previous, current)) = self.pending_policy_mode.take()
            && let Err(err) = self
                .journal
                .append_payload(EntryPayload::PolicyModeChanged { previous, current })
                .await
        {
            self.emit_error(
                None,
                ErrorCode::Store,
                format!("failed to persist deferred policy mode change: {err}"),
                true,
            )
            .await;
        }
        if let Some(thinking) = self.pending_thinking.take()
            && let Err(err) = self
                .journal
                .append_payload(EntryPayload::ThinkingChanged { thinking })
                .await
        {
            self.emit_error(
                None,
                ErrorCode::Store,
                format!("failed to persist deferred thinking config change: {err}"),
                true,
            )
            .await;
        }
        if let Some(title) = self.pending_rename.take() {
            match self
                .journal
                .append_payload(EntryPayload::SessionRenamed {
                    title: title.clone(),
                })
                .await
            {
                Ok(_) => {
                    let _ = self
                        .event_tx
                        .send(AgentEvent::SessionRenamed { title })
                        .await;
                }
                Err(err) => {
                    self.emit_error(
                        None,
                        ErrorCode::Store,
                        format!("failed to persist deferred session title: {err}"),
                        true,
                    )
                    .await;
                }
            }
        }
    }

    async fn handle_set_policy_mode(&mut self, mode: PolicyMode) {
        if matches!(self.active_task, Some(ActiveTask::Compaction(_))) {
            self.emit_busy_error("cannot change policy mode while compaction is active")
                .await;
            return;
        }

        let previous = self.policy.read().await.mode();
        if matches!(self.active_task, Some(ActiveTask::Turn(_))) {
            self.policy.write().await.set_mode(mode);
            self.policy_revision
                .send_modify(|rev| *rev = rev.wrapping_add(1));
            self.invalidate_usage_anchor().await;
            match &mut self.pending_policy_mode {
                Some((_, cur)) => *cur = mode,
                None => self.pending_policy_mode = Some((previous, mode)),
            }
            let _ = self
                .event_tx
                .send(AgentEvent::PolicyModeChanged {
                    previous,
                    current: mode,
                })
                .await;
            return;
        }

        if let Err(err) = self
            .journal
            .append_payload(EntryPayload::PolicyModeChanged {
                previous,
                current: mode,
            })
            .await
        {
            self.emit_error(
                None,
                ErrorCode::Store,
                format!("failed to persist policy mode change: {err}"),
                true,
            )
            .await;
            return;
        }
        self.policy.write().await.set_mode(mode);
        self.policy_revision
            .send_modify(|rev| *rev = rev.wrapping_add(1));
        self.invalidate_usage_anchor().await;
        let _ = self
            .event_tx
            .send(AgentEvent::PolicyModeChanged {
                previous,
                current: mode,
            })
            .await;
    }

    async fn handle_set_thinking(&mut self, thinking: ThinkingConfig) {
        if matches!(self.active_task, Some(ActiveTask::Compaction(_))) {
            self.emit_busy_error("cannot change thinking config while compaction is active")
                .await;
            return;
        }

        if matches!(self.active_task, Some(ActiveTask::Turn(_))) {
            self.config.projection.thinking = thinking.clone();
            *self.thinking.write().await = thinking.clone();
            self.invalidate_usage_anchor().await;
            self.pending_thinking = Some(thinking.clone());
            let _ = self
                .event_tx
                .send(AgentEvent::ThinkingChanged { thinking })
                .await;
            return;
        }

        if let Err(err) = self
            .journal
            .append_payload(EntryPayload::ThinkingChanged {
                thinking: thinking.clone(),
            })
            .await
        {
            self.emit_error(
                None,
                ErrorCode::Store,
                format!("failed to persist thinking config change: {err}"),
                true,
            )
            .await;
            return;
        }
        self.config.projection.thinking = thinking.clone();
        *self.thinking.write().await = thinking.clone();
        self.invalidate_usage_anchor().await;
        let _ = self
            .event_tx
            .send(AgentEvent::ThinkingChanged { thinking })
            .await;
    }

    async fn handle_rename_session(&mut self, title: String) {
        if matches!(self.active_task, Some(ActiveTask::Compaction(_))) {
            self.emit_busy_error("cannot rename session while compaction is active")
                .await;
            return;
        }

        let trimmed = title.trim().to_owned();
        if trimmed.is_empty() {
            self.emit_error(
                None,
                ErrorCode::InvalidState,
                "session title must not be empty".to_owned(),
                true,
            )
            .await;
            return;
        }

        if matches!(self.active_task, Some(ActiveTask::Turn(_))) {
            // 运行中 Turn 期间延迟到 Turn 结束后再落盘，避免在 ToolUse/ToolResults 间插入无关节点
            self.pending_rename = Some(trimmed);
            return;
        }

        if let Err(err) = self
            .journal
            .append_payload(EntryPayload::SessionRenamed {
                title: trimmed.clone(),
            })
            .await
        {
            self.emit_error(
                None,
                ErrorCode::Store,
                format!("failed to persist session title: {err}"),
                true,
            )
            .await;
            return;
        }
        let _ = self
            .event_tx
            .send(AgentEvent::SessionRenamed { title: trimmed })
            .await;
    }

    async fn handle_switch_model(&mut self, spec: ModelSwitchSpec) -> Result<(), CoreError> {
        if self.active_task.is_some() {
            return Err(CoreError::Config {
                message: "cannot switch model while a task is active".to_owned(),
            });
        }
        let previous = self.config.model.clone();
        let current = spec.model_id.clone();

        self.journal
            .append_payload(EntryPayload::ModelChanged {
                previous: previous.clone(),
                current: current.clone(),
            })
            .await?;

        self.config.model.clone_from(&spec.model_id);
        self.config.budget = spec.budget;
        self.config.projection.model_override = Some(spec.model_id);
        self.config.projection.max_tokens = spec.max_tokens;
        self.config.projection.thinking = spec.thinking.clone();
        self.initial_thinking = spec.thinking.clone();
        *self.thinking.write().await = spec.thinking;
        self.config.projection.cache_ttl = spec.cache_ttl;
        self.deps.provider = spec.provider;
        self.deps.compactor = spec.compactor;
        if let Some(registry) = spec.registry {
            self.deps.registry = registry;
        }
        self.invalidate_usage_anchor().await;

        let _ = self
            .event_tx
            .send(AgentEvent::ModelChanged { previous, current })
            .await;
        Ok(())
    }

    async fn handle_reconfigure(&mut self, spec: RuntimeReconfigSpec) -> Result<(), CoreError> {
        if self.active_task.is_some() {
            return Err(CoreError::Config {
                message: "cannot reconfigure runtime while a task is active".to_owned(),
            });
        }

        let previous_model = self.config.model.clone();
        let current_model = spec.model_id.clone();
        let model_changed = previous_model != current_model;
        if model_changed {
            self.journal
                .append_payload(EntryPayload::ModelChanged {
                    previous: previous_model.clone(),
                    current: current_model.clone(),
                })
                .await?;
        }

        let mut policy_mode_change: Option<(PolicyMode, PolicyMode)> = None;
        if let Some(mut next_policy) = spec.policy {
            let (prev_mode, approved_tools, approved_patterns) = {
                let guard = self.policy.read().await;
                (
                    guard.mode(),
                    guard.session_approved_tools().clone(),
                    guard.session_approved_patterns().clone(),
                )
            };
            let next_mode = next_policy.mode();
            for tool_name in approved_tools {
                next_policy.approve_for_session(tool_name);
            }
            for (tool_name, patterns) in approved_patterns {
                for pattern in patterns {
                    let _ = next_policy.approve_pattern_for_session(tool_name.clone(), pattern);
                }
            }
            if next_mode != prev_mode {
                self.journal
                    .append_payload(EntryPayload::PolicyModeChanged {
                        previous: prev_mode,
                        current: next_mode,
                    })
                    .await?;
                policy_mode_change = Some((prev_mode, next_mode));
            }
            *self.policy.write().await = next_policy;
        }

        self.config.model.clone_from(&spec.model_id);
        self.config.budget = spec.budget;
        self.config.projection.model_override = Some(spec.model_id);
        self.config.projection.max_tokens = spec.max_tokens;
        self.config.projection.thinking = spec.thinking.clone();
        self.initial_thinking = spec.thinking.clone();
        *self.thinking.write().await = spec.thinking;
        self.config.projection.cache_ttl = spec.cache_ttl;
        self.config.max_turn_steps = spec.max_turn_steps.max(1);
        self.deps.provider = spec.provider;
        self.deps.compactor = spec.compactor;
        if let Some(registry) = spec.registry {
            self.deps.registry = registry;
        }
        if let Some((sandbox, sandbox_enabled)) = spec.sandbox {
            self.deps.sandbox = sandbox;
            self.config.sandbox_enabled = sandbox_enabled;
        }
        self.invalidate_usage_anchor().await;

        if model_changed {
            let _ = self
                .event_tx
                .send(AgentEvent::ModelChanged {
                    previous: previous_model,
                    current: current_model,
                })
                .await;
        }
        if let Some((previous, current)) = policy_mode_change {
            let _ = self
                .event_tx
                .send(AgentEvent::PolicyModeChanged { previous, current })
                .await;
        }
        Ok(())
    }

    async fn handle_update_system_prompt(
        &mut self,
        system_prompt: String,
    ) -> Result<(), CoreError> {
        if self.active_task.is_some() {
            return Err(CoreError::Config {
                message: "cannot update system prompt while a task is active".to_owned(),
            });
        }
        self.config.system_prompt.clone_from(&system_prompt);
        self.config.projection.system_prompt_override = Some(system_prompt);
        // 调用方已传入完整组合后的系统提示词（含 append_system_prompt 与 memory），
        // 清空残留 suffix 避免恢复会话（ResumePrompt::Append）重载记忆时重复拼接。
        self.config.projection.system_prompt_suffix = None;
        self.invalidate_usage_anchor().await;
        Ok(())
    }

    async fn build_snapshot(&self) -> Result<SessionSnapshot, CoreError> {
        let (policy_mode, session_approved_tools, session_approved_patterns) = {
            let guard = self.policy.read().await;
            (
                guard.mode(),
                guard.session_approved_tools().clone(),
                guard.session_approved_patterns().clone(),
            )
        };
        let live_thinking = self.thinking.read().await.clone();
        let tools = self.deps.registry.specs();
        let mut base_proj = self.config.projection.clone();
        base_proj.thinking = live_thinking.clone();
        base_proj.usage_anchor_after = *self.usage_anchor_after.read().await;
        let effective_projection = effective_projection_for_mode(&base_proj, policy_mode);
        let snapshot = self
            .journal
            .with_state(|state| -> Result<SessionSnapshot, CoreError> {
                let context = ContextProjector::inspect(
                    state,
                    &self.deps.registry,
                    &self.config.budget,
                    self.deps.estimator.as_ref(),
                    &effective_projection,
                )?;
                let rewind_points = state.rewind_points()?;
                Ok(SessionSnapshot {
                    session_id: state.session_id(),
                    title: state.title().map(str::to_owned),
                    workspace_root: state.workspace_root().map(str::to_owned),
                    model: self.config.model.clone(),
                    head_entry_id: state.head(),
                    policy_mode,
                    thinking: live_thinking,
                    budget: self.config.budget,
                    cumulative_usage: state.cumulative_usage(),
                    session_approved_tools,
                    session_approved_patterns,
                    tools,
                    context,
                    rewind_points,
                    todos: state.todos().to_vec(),
                })
            })
            .await?;
        Ok(snapshot)
    }

    fn start_manual_compact(&mut self, instructions: Option<String>) {
        let token = self.session_token.child_token();
        let runner = TurnRunner::from_actor(self, token.clone());
        let handle = tokio::spawn(async move {
            runner
                .compact_active_branch(instructions, CompactionMode::Full, true, false)
                .await
        });
        self.active_task = Some(ActiveTask::Compaction(ActiveCompaction { token, handle }));
    }

    async fn handle_fork(&mut self, from_entry_id: EntryId) {
        match self.journal.fork_to(from_entry_id).await {
            Ok(new_head_id) => {
                // 同步活跃分支的持久化思考配置到内存态，但不额外发射 ThinkingChanged 以保持 Fork 单事件契约
                let next_thinking = self
                    .journal
                    .with_state(|s| s.thinking().cloned())
                    .await
                    .unwrap_or_else(|| self.initial_thinking.clone());
                *self.thinking.write().await = next_thinking.clone();
                self.config.projection.thinking = next_thinking;
                let next_anchor_after = if self.config.projection.system_prompt_override.is_some()
                    || self.config.projection.system_prompt_suffix.is_some()
                {
                    self.journal.with_state(SessionState::head).await
                } else {
                    None
                };
                *self.usage_anchor_after.write().await = next_anchor_after;
                let _ = self
                    .event_tx
                    .send(AgentEvent::SessionForked {
                        from_entry_id,
                        new_head_id,
                    })
                    .await;
            }
            Err(err) => {
                self.emit_error(None, ErrorCode::InvalidState, err.to_string(), true)
                    .await;
            }
        }
    }

    async fn start_turn(&mut self, initial_prompt: Vec<ContentBlock>) {
        self.steer_queue.lock().await.clear();

        let turn_token = self.session_token.child_token();
        let runner = TurnRunner::from_actor(self, turn_token.clone());
        let turn_id = TurnId::new();

        let handle = tokio::spawn(runner.execute(turn_id, initial_prompt));

        self.active_task = Some(ActiveTask::Turn(ActiveTurn {
            turn_id,
            token: turn_token,
            handle,
        }));
    }

    async fn shutdown_active_task(&mut self) {
        self.session_token.cancel();
        self.approvals.cancel_all().await;
        self.questions.cancel_all().await;
        if let Some(task) = self.active_task.take() {
            match task {
                ActiveTask::Turn(turn) => {
                    turn.token.cancel();
                    let (usage, stop_reason) = match turn.handle.await {
                        Ok(outcome) => outcome,
                        Err(err) => {
                            self.emit_error(
                                Some(turn.turn_id),
                                ErrorCode::Internal,
                                format!("turn task panicked or aborted: {err}"),
                                true,
                            )
                            .await;
                            (TokenUsage::default(), StopReason::Failed)
                        }
                    };
                    self.flush_deferred_config_entries().await;
                    let _ = self
                        .event_tx
                        .send(AgentEvent::TurnCompleted {
                            turn_id: turn.turn_id,
                            usage,
                            stop_reason,
                        })
                        .await;
                }
                ActiveTask::Compaction(comp) => {
                    comp.token.cancel();
                    let _ = comp.handle.await;
                }
            }
        }
    }

    async fn emit_error(
        &self,
        turn_id: Option<TurnId>,
        code: ErrorCode,
        message: String,
        recoverable: bool,
    ) {
        let _ = self
            .event_tx
            .send(AgentEvent::Error {
                turn_id,
                code,
                message,
                recoverable,
            })
            .await;
    }
}

// =============================================================================
// 3. 单轮 Turn 推理与工具调度循环（TurnRunner）
// =============================================================================

struct TurnRunner {
    config: RuntimeConfig,
    provider: Arc<dyn ModelProvider>,
    compactor: Arc<dyn CompactionStrategy>,
    estimator: Arc<dyn TokenEstimator>,
    journal: SessionJournal,
    pipeline: ToolPipeline,
    thinking: Arc<RwLock<ThinkingConfig>>,
    usage_anchor_after: Arc<RwLock<Option<EntryId>>>,
    hooks: Arc<Vec<Arc<dyn Hook>>>,
    steer_queue: Arc<Mutex<VecDeque<Vec<ContentBlock>>>>,
    event_tx: mpsc::Sender<AgentEvent>,
    cancel: CancellationToken,
}

impl TurnRunner {
    fn from_actor(actor: &SessionActor, cancel: CancellationToken) -> Self {
        let pipeline = ToolPipeline {
            session_id: actor.journal.session_id,
            workspace_root: actor.config.workspace_root.clone(),
            is_subagent: actor.config.is_subagent,
            allow_user_questions: actor.config.allow_user_questions,
            sandbox_enabled: actor.config.sandbox_enabled,
            default_tool_timeout: actor.config.default_tool_timeout,
            truncation: actor.config.truncation.clone(),
            registry: Arc::clone(&actor.deps.registry),
            sandbox: Arc::clone(&actor.deps.sandbox),
            policy: Arc::clone(&actor.policy),
            policy_revision: Arc::clone(&actor.policy_revision),
            hooks: Arc::clone(&actor.hooks),
            approvals: actor.approvals.clone(),
            questions: actor.questions.clone(),
            event_tx: actor.event_tx.clone(),
        };

        Self {
            config: actor.config.clone(),
            provider: Arc::clone(&actor.deps.provider),
            compactor: Arc::clone(&actor.deps.compactor),
            estimator: Arc::clone(&actor.deps.estimator),
            journal: actor.journal.clone(),
            pipeline,
            thinking: Arc::clone(&actor.thinking),
            usage_anchor_after: Arc::clone(&actor.usage_anchor_after),
            hooks: Arc::clone(&actor.hooks),
            steer_queue: Arc::clone(&actor.steer_queue),
            event_tx: actor.event_tx.clone(),
            cancel,
        }
    }

    async fn execute(
        self,
        turn_id: TurnId,
        initial_prompt: Vec<ContentBlock>,
    ) -> (TokenUsage, StopReason) {
        let session_id = self.journal.session_id;
        let span = tracing::info_span!("turn", session_id = %session_id, turn_id = %turn_id);

        async move {
            let _ = self
                .event_tx
                .send(AgentEvent::TurnStarted { turn_id })
                .await;

            let (total_usage, stop_reason) = self.run_loop(turn_id, initial_prompt).await;

            for hook in self.hooks.iter() {
                if let Err(err) = hook
                    .after_turn(session_id, turn_id, total_usage, stop_reason)
                    .await
                {
                    tracing::warn!(hook = %hook.name(), error = %err, "after_turn hook failed");
                }
            }

            (total_usage, stop_reason)
        }
        .instrument(span)
        .await
    }

    async fn run_loop(
        &self,
        turn_id: TurnId,
        initial_prompt: Vec<ContentBlock>,
    ) -> (TokenUsage, StopReason) {
        let mut total_usage = TokenUsage::default();
        if !self.run_before_turn_hooks(turn_id).await {
            return (total_usage, StopReason::Failed);
        }

        let turn_start = match self
            .journal
            .append_payload(EntryPayload::UserMessage {
                content: initial_prompt,
            })
            .await
        {
            Ok(entry) => entry.id,
            Err(err) => {
                self.emit_turn_error(turn_id, ErrorCode::Store, err.to_string())
                    .await;
                return (total_usage, StopReason::Failed);
            }
        };

        for _step in 0..self.config.max_turn_steps.max(1) {
            if self.cancel.is_cancelled() {
                return (total_usage, StopReason::Cancelled);
            }

            let (outcome, compaction_usage) = match self.run_single_step(turn_id, turn_start).await
            {
                Ok(res) => res,
                Err(CoreError::Cancelled | CoreError::Provider(ProviderError::Cancelled)) => {
                    return (total_usage, StopReason::Cancelled);
                }
                Err(err) => {
                    let code = map_error_code(&err);
                    self.emit_turn_error(turn_id, code, err.to_string()).await;
                    return (total_usage, StopReason::Failed);
                }
            };

            total_usage.accumulate(&compaction_usage);
            total_usage.accumulate(&outcome.usage);

            if outcome.tool_calls.is_empty() {
                // 模型未再发起工具调用，但若用户在运行中插入了 Steer 纠偏，则继续下一轮响应
                let steered = self.drain_steer_messages().await;
                if !steered.is_empty() {
                    if !self.append_steered_messages(turn_id, steered).await {
                        return (total_usage, StopReason::Failed);
                    }
                    continue;
                }
                // 服务端多步暂停（如 Anthropic pause_turn）时自动续跑，受 max_turn_steps 与 cancel 约束
                if outcome.stop_reason == StopReason::PauseTurn {
                    continue;
                }
                return (total_usage, outcome.stop_reason);
            }

            // 执行工具批次（并发只读 + 串行写屏障）
            let (outcomes, failure) = self
                .pipeline
                .execute_batches(
                    turn_id,
                    outcome.tool_calls,
                    &outcome.malformed_inputs,
                    self.cancel.clone(),
                )
                .await;

            // 单写者按确定性顺序持久化审批审计记录、ToolResults（含子代理用量汇总）与 TodoListUpdated
            let delegated_usage = match self.persist_tool_outcomes(turn_id, outcomes).await {
                Ok(usage) => usage,
                Err(err) => {
                    self.emit_turn_error(turn_id, ErrorCode::Store, err.to_string())
                        .await;
                    return (total_usage, StopReason::Failed);
                }
            };
            total_usage.accumulate(&delegated_usage);

            if let Some(err) = failure {
                if matches!(err, CoreError::Cancelled) {
                    return (total_usage, StopReason::Cancelled);
                }
                self.emit_turn_error(turn_id, map_error_code(&err), err.to_string())
                    .await;
                return (total_usage, StopReason::Failed);
            }
            if self.cancel.is_cancelled() {
                return (total_usage, StopReason::Cancelled);
            }

            // 工具结果写完后再追加运行中队列的 Steer 消息，维持合法的 ToolUse -> ToolResult 邻接约束
            let steered = self.drain_steer_messages().await;
            if !self.append_steered_messages(turn_id, steered).await {
                return (total_usage, StopReason::Failed);
            }
        }

        if self.config.synthesize_on_max_steps && !self.cancel.is_cancelled() {
            let synth_usage = self.run_max_steps_synthesis(turn_id).await;
            total_usage.accumulate(&synth_usage);
        }

        (total_usage, StopReason::MaxSteps)
    }

    async fn run_max_steps_synthesis(&self, turn_id: TurnId) -> TokenUsage {
        const SYNTHESIS_PROMPT: &str = "[System notice: Step budget exhausted. Do not call any tools. Synthesize everything you observed into a concise, concrete final report citing file paths, findings, and any remaining gaps.]";

        let Ok(mut projected) = self.project_current().await else {
            return TokenUsage::default();
        };
        // 保留既有 tools 规格以维持 Prompt Cache 前缀稳定并兼容 Anthropic 对历史 tool_use 的校验；
        // 若末尾已是 User 消息（如 ToolResults）则合并为同一条 User 消息避免连续 User 角色冲突。
        match projected.request.messages.last_mut() {
            Some(last) if last.role == Role::User => {
                last.content.push(ContentBlock::text(SYNTHESIS_PROMPT));
            }
            _ => {
                projected
                    .request
                    .messages
                    .push(Message::user_text(SYNTHESIS_PROMPT));
            }
        }

        if self
            .run_before_model_hooks(turn_id, &projected.request)
            .await
            .is_err()
        {
            return TokenUsage::default();
        }

        match self
            .invoke_model_with_retry(turn_id, projected.request)
            .await
        {
            Ok(outcome) => {
                // 总结步不执行任何后续工具调用：过滤潜在的 ToolUse 块以防 DAG 出现悬空调用。
                let safe_blocks: Vec<ContentBlock> = outcome
                    .assistant_blocks
                    .into_iter()
                    .filter(|b| !matches!(b, ContentBlock::ToolUse { .. }))
                    .collect();
                if !safe_blocks.is_empty() {
                    let _ = self
                        .journal
                        .append_payload(EntryPayload::AssistantMessage {
                            turn_id,
                            content: safe_blocks,
                            usage: outcome.usage,
                            stop_reason: StopReason::MaxSteps,
                        })
                        .await;
                }
                outcome.usage
            }
            Err(err) => {
                tracing::warn!(error = %err, "max-steps synthesis step failed; returning partial findings");
                TokenUsage::default()
            }
        }
    }

    async fn run_before_turn_hooks(&self, turn_id: TurnId) -> bool {
        let session_id = self.journal.session_id;
        for hook in self.hooks.iter() {
            match hook.before_turn(session_id, turn_id).await {
                Ok(TurnHookAction::Continue) => {}
                Ok(TurnHookAction::Block { reason }) => {
                    self.emit_turn_error(turn_id, ErrorCode::Policy, reason)
                        .await;
                    return false;
                }
                Err(err) => {
                    self.emit_turn_error(turn_id, ErrorCode::Internal, err.to_string())
                        .await;
                    return false;
                }
            }
        }
        true
    }

    async fn append_steered_messages(
        &self,
        turn_id: TurnId,
        steered: Vec<Vec<ContentBlock>>,
    ) -> bool {
        for content in steered {
            if let Err(err) = self
                .journal
                .append_payload(EntryPayload::UserMessage { content })
                .await
            {
                self.emit_turn_error(turn_id, ErrorCode::Store, err.to_string())
                    .await;
                return false;
            }
        }
        true
    }

    #[allow(clippy::too_many_lines)]
    async fn run_single_step(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
    ) -> Result<(ModelStepOutcome, TokenUsage), CoreError> {
        let mut compaction_usage = TokenUsage::default();
        let mut projected = self.project_current().await?;

        // 两级主动上下文管理：先尝试零 LLM 费用的粘性微压缩，仍超阈值时再触发 Cache-Warm 结构化摘要压缩
        if projected.needs_compaction {
            if let Some(pruned_entry) = self.try_micro_compact().await? {
                self.emit_pruned_event(&pruned_entry).await;
                projected = self.project_current().await?;
            }
            if projected.needs_compaction {
                match self
                    .compact_active_branch(
                        None,
                        CompactionMode::ProactiveKeepTail(turn_start),
                        true,
                        false,
                    )
                    .await
                {
                    Ok(Some(cp)) => {
                        compaction_usage.accumulate(&checkpoint_usage(&cp));
                        self.emit_compacted_event(&cp).await;
                        projected = self.project_current().await?;
                    }
                    Ok(None) => {}
                    Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "proactive compaction failed; continuing turn without compaction"
                        );
                        let _ = self
                            .event_tx
                            .send(AgentEvent::Error {
                                turn_id: None,
                                code: map_error_code(&err),
                                message: format!(
                                    "proactive compaction failed (continuing turn): {err}"
                                ),
                                recoverable: true,
                            })
                            .await;
                    }
                }
            }
        }

        self.run_before_model_hooks(turn_id, &projected.request)
            .await?;

        let outcome = match self
            .invoke_model_with_retry(turn_id, projected.request)
            .await
        {
            Ok(out) => out,
            Err(CoreError::Provider(ProviderError::ContextOverflow { .. })) => {
                // 上游仍然报溢出时：优先保留触发本步的新用户输入或最新工具结果，仅在保留尾部仍溢出时才回退全量压缩
                let head_before = self.journal.with_state(SessionState::head).await;
                let mut preserved_tail = false;
                if let Some(cp) = self
                    .compact_active_branch(
                        None,
                        CompactionMode::OverflowPreserveTail(turn_start),
                        false,
                        true,
                    )
                    .await?
                {
                    if let EntryPayload::CompactionCheckpoint { covers_up_to, .. } = cp.payload {
                        preserved_tail = head_before.is_some_and(|h| covers_up_to != h);
                    }
                    compaction_usage.accumulate(&checkpoint_usage(&cp));
                    self.emit_compacted_event(&cp).await;
                }
                let retry_projected = self.project_current().await?;
                self.run_before_model_hooks(turn_id, &retry_projected.request)
                    .await?;
                match self
                    .invoke_model_with_retry(turn_id, retry_projected.request)
                    .await
                {
                    Ok(out) => out,
                    Err(CoreError::Provider(ProviderError::ContextOverflow { .. }))
                        if preserved_tail =>
                    {
                        if let Some(cp) = self
                            .compact_active_branch(None, CompactionMode::Full, false, true)
                            .await?
                        {
                            compaction_usage.accumulate(&checkpoint_usage(&cp));
                            self.emit_compacted_event(&cp).await;
                        }
                        let full_retry_projected = self.project_current().await?;
                        self.run_before_model_hooks(turn_id, &full_retry_projected.request)
                            .await?;
                        self.invoke_model_with_retry(turn_id, full_retry_projected.request)
                            .await?
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(err) => return Err(err),
        };

        self.journal
            .append_payload(EntryPayload::AssistantMessage {
                turn_id,
                content: outcome.assistant_blocks.clone(),
                usage: outcome.usage,
                stop_reason: outcome.stop_reason,
            })
            .await?;

        Ok((outcome, compaction_usage))
    }

    async fn project_current(&self) -> Result<crate::context::ProjectedContext, CoreError> {
        let mode = self.pipeline.policy.read().await.mode();
        let live_thinking = self.thinking.read().await.clone();
        let mut base_proj = self.config.projection.clone();
        base_proj.thinking = live_thinking;
        base_proj.usage_anchor_after = *self.usage_anchor_after.read().await;
        let projection = effective_projection_for_mode(&base_proj, mode);
        self.journal
            .with_state(|state| {
                ContextProjector::project(
                    state,
                    &self.pipeline.registry,
                    &self.config.budget,
                    self.estimator.as_ref(),
                    &projection,
                )
            })
            .await
    }

    async fn run_before_model_hooks(
        &self,
        turn_id: TurnId,
        request: &ModelRequest,
    ) -> Result<(), CoreError> {
        for hook in self.hooks.iter() {
            if let TurnHookAction::Block { reason } = hook
                .before_model(self.journal.session_id, turn_id, request)
                .await?
            {
                return Err(CoreError::HookBlocked {
                    hook: hook.name().to_owned(),
                    reason,
                });
            }
        }
        Ok(())
    }

    async fn invoke_model_with_retry(
        &self,
        turn_id: TurnId,
        request: ModelRequest,
    ) -> Result<ModelStepOutcome, CoreError> {
        let mut attempt = 0;
        loop {
            if self.cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }

            let stream_res = tokio::select! {
                () = self.cancel.cancelled() => return Err(CoreError::Cancelled),
                res = self.provider.stream(request.clone()) => res,
            };

            let stream = match stream_res {
                Ok(s) => s,
                Err(err) if err.is_retryable() && attempt < self.config.max_provider_retries => {
                    self.sleep_backoff(attempt, err.retry_after()).await?;
                    attempt += 1;
                    continue;
                }
                Err(err) => return Err(CoreError::Provider(err)),
            };

            match self.consume_model_stream(turn_id, stream).await {
                Ok(outcome) => return Ok(outcome),
                Err((CoreError::Provider(err), false))
                    if err.is_retryable() && attempt < self.config.max_provider_retries =>
                {
                    self.sleep_backoff(attempt, err.retry_after()).await?;
                    attempt += 1;
                }
                Err((err, _)) => return Err(err),
            }
        }
    }

    async fn sleep_backoff(
        &self,
        attempt: usize,
        retry_after: Option<Duration>,
    ) -> Result<(), CoreError> {
        let max_delay = self.config.max_retry_delay;
        let delay = if let Some(explicit) = retry_after {
            explicit.min(max_delay)
        } else {
            let factor = 1_u32
                .checked_shl(u32::try_from(attempt).unwrap_or(10))
                .unwrap_or(1024);
            let capped = self
                .config
                .retry_base_delay
                .saturating_mul(factor)
                .min(max_delay);
            apply_equal_jitter(capped)
        };
        tokio::select! {
            () = self.cancel.cancelled() => Err(CoreError::Cancelled),
            () = tokio::time::sleep(delay) => Ok(()),
        }
    }

    async fn consume_model_stream(
        &self,
        turn_id: TurnId,
        mut stream: crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
    ) -> Result<ModelStepOutcome, (CoreError, bool)> {
        let mut acc = StreamAccumulator::default();

        loop {
            tokio::select! {
                () = self.cancel.cancelled() => return Err((CoreError::Cancelled, acc.emitted_any_delta)),
                maybe_item = stream.next() => {
                    match maybe_item {
                        None => return Err((CoreError::Provider(ProviderError::StreamCorrupted {
                            message: "stream ended before Done".to_owned(),
                        }), acc.emitted_any_delta)),
                        Some(Err(err)) => return Err((CoreError::Provider(err), acc.emitted_any_delta)),
                        Some(Ok(ModelStreamEvent::Done { stop_reason })) => {
                            if !acc.tool_map.is_empty() {
                                if stop_reason == StopReason::MaxTokens {
                                    // 输出触及 max_tokens 截断：丢弃未闭合或 JSON 不完整的工具调用，
                                    // 保留完整文本/思考与已完整闭合的工具调用，避免直接杀掉整个 Turn。
                                    let dropped = acc.drop_incomplete_tool_calls();
                                    if dropped > 0 {
                                        tracing::warn!(
                                            dropped,
                                            remaining = acc.tool_map.len(),
                                            "dropped truncated tool call(s) on StopReason::MaxTokens"
                                        );
                                        if acc.tool_map.is_empty() && acc.text_buf.trim().is_empty()
                                        {
                                            let notice = "[Response truncated at max_tokens before tool call completed]";
                                            notice.clone_into(&mut acc.text_buf);
                                            acc.emitted_any_delta = true;
                                            let _ = self
                                                .event_tx
                                                .send(AgentEvent::ModelTextDelta {
                                                    turn_id,
                                                    delta: notice.to_owned(),
                                                })
                                                .await;
                                        }
                                    }
                                    return Ok(acc.finalize(StopReason::MaxTokens));
                                }

                                let all_complete_valid = acc.all_tool_calls_complete_and_valid();
                                if matches!(
                                    stop_reason,
                                    StopReason::EndTurn | StopReason::StopSequence
                                ) && all_complete_valid
                                {
                                    // 兼容部分网关随完整 tool call 返回 finish_reason: "stop" 的行为
                                    return Ok(acc.finalize(StopReason::ToolUse));
                                }

                                if acc.tool_map.values().any(|call| !call.ended)
                                    || stop_reason != StopReason::ToolUse
                                {
                                    return Err((
                                        CoreError::Provider(ProviderError::StreamCorrupted {
                                            message: "stream ended with incomplete tool calls"
                                                .to_owned(),
                                        }),
                                        acc.emitted_any_delta,
                                    ));
                                }
                            }
                            return Ok(acc.finalize(stop_reason));
                        }
                        Some(Ok(evt)) => {
                            acc.apply_event(turn_id, evt, &self.event_tx).await;
                        }
                    }
                }
            }
        }
    }

    async fn try_micro_compact(&self) -> Result<Option<SessionEntry>, CoreError> {
        let Some(plan) = self
            .journal
            .with_state(|state| plan_micro_compaction(state, MIN_KEEP_RECENT_TOOL_STEPS))
            .await?
        else {
            return Ok(None);
        };

        let entry = self
            .journal
            .append_payload(EntryPayload::ToolResultsPruned {
                covers_up_to: plan.covers_up_to,
                pruned_count: plan.pruned_count,
                saved_bytes: plan.saved_bytes,
            })
            .await?;
        Ok(Some(entry))
    }

    async fn emit_pruned_event(&self, entry: &SessionEntry) {
        if let EntryPayload::ToolResultsPruned {
            covers_up_to,
            pruned_count,
            saved_bytes,
        } = entry.payload
        {
            let _ = self
                .event_tx
                .send(AgentEvent::ContextPruned {
                    covers_up_to,
                    pruned_count,
                    saved_bytes,
                })
                .await;
        }
    }

    async fn compact_active_branch(
        &self,
        instructions: Option<String>,
        mode: CompactionMode,
        allow_cache_warm: bool,
        emergency_deterministic_fallback: bool,
    ) -> Result<Option<SessionEntry>, CoreError> {
        let Some(plan) = self
            .journal
            .with_state(|state| {
                plan_compaction(
                    state,
                    mode,
                    &self.config.model,
                    self.config.projection.model_override.as_deref(),
                )
            })
            .await?
        else {
            return Ok(None);
        };

        let cached_prefix = if allow_cache_warm && self.config.projection.enable_prompt_cache {
            self.build_compaction_cache_prefix(&plan.entries_to_compact, plan.prune_up_to)
                .await
        } else {
            None
        };

        let target_max_tokens = (self.config.budget.effective_input_limit() / 4).clamp(256, 8_192);
        let compaction_req = CompactionRequest {
            session_id: self.journal.session_id,
            model: plan.model,
            entries: plan.entries_to_compact,
            instructions,
            target_max_tokens,
            cached_prefix,
        };

        let result = match self
            .compactor
            .compact(compaction_req.clone(), self.cancel.clone())
            .await
        {
            Ok(res) => res,
            Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(err) if emergency_deterministic_fallback => {
                tracing::warn!(
                    error = %err,
                    "emergency model compaction failed; falling back to DeterministicCompactor"
                );
                DeterministicCompactor
                    .compact(
                        CompactionRequest {
                            cached_prefix: None,
                            ..compaction_req
                        },
                        self.cancel.clone(),
                    )
                    .await?
            }
            Err(err) => return Err(err),
        };

        if self.cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let entry = self
            .journal
            .append_payload(EntryPayload::CompactionCheckpoint {
                summary: result.summary,
                covers_up_to: plan.covers_up_to,
                original_entry_count: plan.original_entry_count,
                estimated_tokens: result.estimated_tokens,
                usage: result.usage,
            })
            .await?;

        Ok(Some(entry))
    }

    async fn build_compaction_cache_prefix(
        &self,
        entries: &[SessionEntry],
        prune_up_to: Option<EntryId>,
    ) -> Option<CompactionCachePrefix> {
        let messages = project_messages_slice(entries, prune_up_to);
        if messages.is_empty() {
            return None;
        }
        let mode = self.pipeline.policy.read().await.mode();
        let live_thinking = self.thinking.read().await.clone();
        let proj = effective_projection_for_mode(&self.config.projection, mode);
        let system_prompt = self
            .journal
            .with_state(|s| resolve_effective_system_prompt(s, &proj))
            .await;
        let cache_key = proj
            .cache_key
            .or_else(|| Some(format!("medal-session-{}", self.journal.session_id)));

        Some(CompactionCachePrefix {
            system_prompt,
            tools: self.pipeline.registry.specs(),
            messages,
            thinking: live_thinking,
            cache_ttl: proj.cache_ttl,
            cache_key,
        })
    }

    async fn emit_compacted_event(&self, entry: &SessionEntry) {
        if let EntryPayload::CompactionCheckpoint {
            covers_up_to,
            estimated_tokens,
            ..
        } = entry.payload
        {
            let _ = self
                .event_tx
                .send(AgentEvent::ContextCompacted {
                    checkpoint_id: entry.id,
                    covers_up_to,
                    estimated_tokens,
                })
                .await;
        }
    }

    async fn persist_tool_outcomes(
        &self,
        turn_id: TurnId,
        outcomes: Vec<crate::pipeline::ToolCallOutcome>,
    ) -> Result<TokenUsage, CoreError> {
        let mut results = Vec::with_capacity(outcomes.len());
        let mut delegated_usage = TokenUsage::default();
        let mut todo_updates = Vec::new();
        for outcome in outcomes {
            if let Some(rec) = outcome.approval_record {
                self.journal
                    .append_payload(EntryPayload::ApprovalRecorded {
                        turn_id: rec.turn_id,
                        call_id: rec.call_id,
                        tool_name: rec.tool_name,
                        decision: rec.decision,
                    })
                    .await?;
            }
            delegated_usage.accumulate(&outcome.delegated_usage);
            if let Some(items) = outcome.todo_update {
                todo_updates.push(items);
            }
            results.push(outcome.result_block);
        }

        self.journal
            .append_payload(EntryPayload::ToolResults {
                turn_id,
                results,
                delegated_usage,
            })
            .await?;

        for items in todo_updates {
            self.journal
                .append_payload(EntryPayload::TodoListUpdated {
                    items: items.clone(),
                })
                .await?;
            let _ = self
                .event_tx
                .send(AgentEvent::TodoListUpdated { items })
                .await;
        }

        Ok(delegated_usage)
    }

    async fn drain_steer_messages(&self) -> Vec<Vec<ContentBlock>> {
        let mut queue = self.steer_queue.lock().await;
        queue.drain(..).collect()
    }

    async fn emit_turn_error(&self, turn_id: TurnId, code: ErrorCode, message: String) {
        let _ = self
            .event_tx
            .send(AgentEvent::Error {
                turn_id: Some(turn_id),
                code,
                message,
                recoverable: true,
            })
            .await;
    }
}

// =============================================================================
// 4. 流式块聚合器与辅助函数
// =============================================================================

struct PendingToolCall {
    id: ToolCallId,
    name: String,
    args_buf: String,
    ended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompactionMode {
    ProactiveKeepTail(EntryId),
    OverflowPreserveTail(EntryId),
    Full,
}

struct CompactionPlan {
    model: String,
    entries_to_compact: Vec<SessionEntry>,
    covers_up_to: EntryId,
    original_entry_count: usize,
    prune_up_to: Option<EntryId>,
}

const PLAN_MODE_SYSTEM_GUIDANCE: &str = "\
You are currently in read-only Plan mode. Inspect the codebase using read-only tools and present a clear, actionable implementation plan. Do not attempt to modify files or run mutating commands until Plan mode is exited.";

fn effective_projection_for_mode(base: &ProjectionConfig, mode: PolicyMode) -> ProjectionConfig {
    if mode != PolicyMode::Plan {
        return base.clone();
    }
    let mut cfg = base.clone();
    let reminder = match cfg
        .trailing_user_reminder
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(existing) if existing.contains("read-only Plan mode") => existing.to_owned(),
        Some(existing) => format!("{existing}\n\n{PLAN_MODE_SYSTEM_GUIDANCE}"),
        None => PLAN_MODE_SYSTEM_GUIDANCE.to_owned(),
    };
    cfg.trailing_user_reminder = Some(reminder);
    cfg
}

const MIN_KEEP_RECENT_TOOL_STEPS: usize = 2;

const fn checkpoint_usage(entry: &SessionEntry) -> TokenUsage {
    match entry.payload {
        EntryPayload::CompactionCheckpoint { usage, .. } => usage,
        _ => TokenUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        },
    }
}

const fn is_conversational(payload: &EntryPayload) -> bool {
    matches!(
        payload,
        EntryPayload::UserMessage { .. }
            | EntryPayload::AssistantMessage { .. }
            | EntryPayload::ToolResults { .. }
    )
}

fn find_safe_proactive_cut(active_tail: &[&SessionEntry], turn_start: EntryId) -> Option<usize> {
    // 1. 若 turn_start 仍在活跃尾部中，优先跨轮切割；
    //    即使前一轮因中断遗留了无 ToolResults 的孤儿 ToolUse，turn_start 本身已是新的 UserMessage，
    //    在 cut 处切割可安全将旧轮连同孤儿 ToolUse 一并压入摘要，避免主动压缩永久卡死。
    let intra_turn_start = if let Some(cut) = active_tail.iter().position(|e| e.id == turn_start) {
        if active_tail[..cut]
            .iter()
            .any(|e| is_conversational(&e.payload))
        {
            return Some(cut);
        }
        cut
    } else {
        0
    };

    // 2. 长单轮步边界切割（Turn 1 或紧接上次压缩后的长多步工具循环）：
    //    至少累积 3 批完整 ToolResults 时，保留最近 2 批工作记忆，将更早步骤压入检查点。
    let tool_result_positions: Vec<usize> = active_tail
        .iter()
        .enumerate()
        .skip(intra_turn_start)
        .filter_map(|(idx, e)| matches!(e.payload, EntryPayload::ToolResults { .. }).then_some(idx))
        .collect();
    if tool_result_positions.len() > MIN_KEEP_RECENT_TOOL_STEPS {
        let cutoff_idx =
            tool_result_positions[tool_result_positions.len() - MIN_KEEP_RECENT_TOOL_STEPS - 1];
        return Some(cutoff_idx + 1);
    }

    None
}

fn find_safe_overflow_cut(active_tail: &[&SessionEntry], turn_start: EntryId) -> usize {
    // 1. 存在跨轮历史时，保留触发溢出的整个当前轮（从 turn_start 起）
    if let Some(cut) = active_tail.iter().position(|e| e.id == turn_start)
        && active_tail[..cut]
            .iter()
            .any(|e| is_conversational(&e.payload))
    {
        return cut;
    }

    // 2. 单轮多步工具调用溢出时，至少保留最新一批触发溢出的 Assistant(ToolUse) + ToolResults
    let tool_result_positions: Vec<usize> = active_tail
        .iter()
        .enumerate()
        .filter_map(|(idx, e)| matches!(e.payload, EntryPayload::ToolResults { .. }).then_some(idx))
        .collect();
    if tool_result_positions.len() >= 2 {
        let cutoff_idx = tool_result_positions[tool_result_positions.len() - 2];
        return cutoff_idx + 1;
    }

    // 3. 若尾部存在最新追加的 Steer / UserMessage，保留该触发消息
    if let Some(last_user_idx) = active_tail
        .iter()
        .rposition(|e| matches!(e.payload, EntryPayload::UserMessage { .. }))
        && last_user_idx > 0
        && active_tail[..last_user_idx]
            .iter()
            .any(|e| is_conversational(&e.payload))
    {
        return last_user_idx;
    }

    // 4. 仅剩单条超大消息时才回退全量压缩，保证应急恢复仍可推进
    active_tail.len()
}

fn plan_compaction(
    state: &SessionState,
    mode: CompactionMode,
    fallback_model: &str,
    model_override: Option<&str>,
) -> Result<Option<CompactionPlan>, CoreError> {
    let branch = state.active_branch()?;
    if branch.is_empty() {
        return Ok(None);
    }

    let latest_cp = branch
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, e)| match &e.payload {
            EntryPayload::CompactionCheckpoint { covers_up_to, .. } => {
                Some((idx, *e, *covers_up_to))
            }
            _ => None,
        });

    let (after_covered, prior_cp) = match latest_cp {
        Some((cp_idx, cp_entry, covers_up_to)) => {
            let pos = branch
                .iter()
                .position(|e| e.id == covers_up_to)
                .map_or(cp_idx + 1, |p| p + 1);
            (pos, Some(cp_entry.clone()))
        }
        None => (0, None),
    };

    let active_tail: Vec<&SessionEntry> = branch
        .iter()
        .skip(after_covered)
        .copied()
        .filter(|e| {
            !matches!(
                e.payload,
                EntryPayload::SessionCreated { .. } | EntryPayload::CompactionCheckpoint { .. }
            )
        })
        .collect();

    if !active_tail.iter().any(|e| is_conversational(&e.payload)) {
        return Ok(None);
    }

    let prefix_len = match mode {
        CompactionMode::Full => active_tail.len(),
        CompactionMode::OverflowPreserveTail(turn_start) => {
            find_safe_overflow_cut(&active_tail, turn_start)
        }
        CompactionMode::ProactiveKeepTail(turn_start) => {
            let Some(cut) = find_safe_proactive_cut(&active_tail, turn_start) else {
                return Ok(None);
            };
            cut
        }
    };

    let covers_up_to = active_tail
        .get(prefix_len.saturating_sub(1))
        .map(|e| e.id)
        .ok_or(CoreError::State(StateError::EmptySession))?;

    // 计算当前活跃分支上位于待压缩区间内的有效微压缩水位（供 Cache-Warm 热前缀保持字节一致）
    let prune_up_to = find_active_prune_watermark(&branch, after_covered)
        .0
        .and_then(|prune_pos| {
            let compact_end_pos = branch.iter().position(|e| e.id == covers_up_to)?;
            Some(branch[prune_pos.min(compact_end_pos)].id)
        });

    let mut entries_to_compact = Vec::with_capacity(usize::from(prior_cp.is_some()) + prefix_len);
    if let Some(cp) = prior_cp {
        entries_to_compact.push(cp);
    }
    for entry in active_tail.into_iter().take(prefix_len) {
        entries_to_compact.push(entry.clone());
    }

    let original_entry_count = entries_to_compact.len();
    let model = model_override
        .map(str::to_owned)
        .or_else(|| state.model().map(str::to_owned))
        .unwrap_or_else(|| fallback_model.to_owned());

    Ok(Some(CompactionPlan {
        model,
        entries_to_compact,
        covers_up_to,
        original_entry_count,
        prune_up_to,
    }))
}

#[derive(Default)]
struct StreamAccumulator {
    completed_thinking: Vec<ContentBlock>,
    thinking_buf: String,
    thinking_sig: Option<String>,
    redacted_thinking: bool,
    thinking_active: bool,
    text_buf: String,
    tool_order: Vec<ToolCallId>,
    tool_map: BTreeMap<ToolCallId, PendingToolCall>,
    usage: TokenUsage,
    emitted_any_delta: bool,
}

struct ModelStepOutcome {
    assistant_blocks: Vec<ContentBlock>,
    tool_calls: Vec<ToolCall>,
    malformed_inputs: MalformedInputMap,
    usage: TokenUsage,
    stop_reason: StopReason,
}

impl StreamAccumulator {
    fn flush_current_thinking(&mut self) {
        if self.thinking_active
            || !self.thinking_buf.is_empty()
            || self.thinking_sig.is_some()
            || self.redacted_thinking
        {
            self.completed_thinking.push(ContentBlock::Thinking {
                text: std::mem::take(&mut self.thinking_buf),
                signature: self.thinking_sig.take(),
                redacted: self.redacted_thinking,
            });
            self.redacted_thinking = false;
            self.thinking_active = false;
        }
    }

    async fn apply_event(
        &mut self,
        turn_id: TurnId,
        evt: ModelStreamEvent,
        event_tx: &mpsc::Sender<AgentEvent>,
    ) {
        match evt {
            ModelStreamEvent::TextDelta(delta) => {
                self.emitted_any_delta = true;
                self.text_buf.push_str(&delta);
                let _ = event_tx
                    .send(AgentEvent::ModelTextDelta { turn_id, delta })
                    .await;
            }
            ModelStreamEvent::ThinkingDelta(delta) => {
                // 若前一个思考块已收到加密签名或处于脱敏态，先落块再开启新块，防止签名串块
                if self.redacted_thinking || self.thinking_sig.is_some() {
                    self.flush_current_thinking();
                }
                self.thinking_active = true;
                self.emitted_any_delta = true;
                self.thinking_buf.push_str(&delta);
                let _ = event_tx
                    .send(AgentEvent::ModelThinkingDelta { turn_id, delta })
                    .await;
            }
            ModelStreamEvent::ThinkingSignature(sig) => {
                self.thinking_active = true;
                // 设计意图：Anthropic SSE 可能把单个 thinking 块的 signature 拆成多帧 signature_delta 下发，
                // 必须拼接而非覆盖。
                self.thinking_sig
                    .get_or_insert_with(String::new)
                    .push_str(&sig);
            }
            ModelStreamEvent::RedactedThinking => {
                self.flush_current_thinking();
                self.thinking_active = true;
                self.redacted_thinking = true;
            }
            ModelStreamEvent::ToolCallStart { id, name } => {
                self.emitted_any_delta = true;
                if let Some(existing) = self.tool_map.get_mut(&id) {
                    if existing.name.is_empty() && !name.is_empty() {
                        existing.name.clone_from(&name);
                    }
                    return;
                }
                self.tool_order.push(id.clone());
                self.tool_map.insert(
                    id.clone(),
                    PendingToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        args_buf: String::new(),
                        ended: false,
                    },
                );
                let _ = event_tx
                    .send(AgentEvent::ModelToolCallDelta {
                        turn_id,
                        call_id: id,
                        name: Some(name),
                        args_delta: String::new(),
                    })
                    .await;
            }
            ModelStreamEvent::ToolCallArgsDelta { id, delta } => {
                if let Some(pending) = self.tool_map.get_mut(&id) {
                    self.emitted_any_delta = true;
                    pending.args_buf.push_str(&delta);
                    let _ = event_tx
                        .send(AgentEvent::ModelToolCallDelta {
                            turn_id,
                            call_id: id,
                            name: None,
                            args_delta: delta,
                        })
                        .await;
                }
            }
            ModelStreamEvent::ToolCallEnd { id } => {
                if let Some(pending) = self.tool_map.get_mut(&id) {
                    pending.ended = true;
                }
            }
            ModelStreamEvent::Usage(u) => {
                self.usage.accumulate(&u);
            }
            ModelStreamEvent::Done { .. } => {} // 由 consume_model_stream 处理
        }
    }

    fn all_tool_calls_complete_and_valid(&self) -> bool {
        !self.tool_map.is_empty()
            && self.tool_map.values().all(|call| {
                if !call.ended || call.name.trim().is_empty() {
                    return false;
                }
                let trimmed = call.args_buf.trim();
                trimmed.is_empty() || serde_json::from_str::<Value>(trimmed).is_ok()
            })
    }

    fn drop_incomplete_tool_calls(&mut self) -> usize {
        let before = self.tool_map.len();
        self.tool_map.retain(|_, call| {
            if !call.ended || call.name.trim().is_empty() {
                return false;
            }
            let trimmed = call.args_buf.trim();
            trimmed.is_empty() || serde_json::from_str::<Value>(trimmed).is_ok()
        });
        self.tool_order.retain(|id| self.tool_map.contains_key(id));
        before.saturating_sub(self.tool_map.len())
    }

    fn finalize(mut self, stop_reason: StopReason) -> ModelStepOutcome {
        self.flush_current_thinking();
        let mut assistant_blocks = self.completed_thinking;
        if !self.text_buf.is_empty() {
            assistant_blocks.push(ContentBlock::Text {
                text: self.text_buf,
            });
        }

        let mut tool_calls = Vec::new();
        let mut malformed_inputs = HashMap::new();
        for call_id in self.tool_order {
            if let Some(pending) = self.tool_map.remove(&call_id) {
                let raw_trimmed = pending.args_buf.trim();
                let input: Value = if raw_trimmed.is_empty() {
                    json!({})
                } else {
                    match serde_json::from_str::<Value>(raw_trimmed) {
                        Ok(val) => val,
                        Err(err) => {
                            malformed_inputs.insert(pending.id.clone(), err.to_string());
                            Value::String(pending.args_buf)
                        }
                    }
                };

                assistant_blocks.push(ContentBlock::ToolUse {
                    id: pending.id.clone(),
                    name: pending.name.clone(),
                    input: input.clone(),
                });
                tool_calls.push(ToolCall {
                    id: pending.id,
                    name: pending.name,
                    input,
                });
            }
        }

        ModelStepOutcome {
            assistant_blocks,
            tool_calls,
            malformed_inputs,
            usage: self.usage,
            stop_reason,
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

const fn map_error_code(err: &CoreError) -> ErrorCode {
    match err {
        CoreError::Provider(ProviderError::ContextOverflow { .. }) => ErrorCode::ContextOverflow,
        CoreError::Provider(_) => ErrorCode::Provider,
        CoreError::Store(_) => ErrorCode::Store,
        CoreError::Sandbox(_) => ErrorCode::Sandbox,
        CoreError::Tool(_) => ErrorCode::Tool,
        CoreError::HookBlocked { .. } => ErrorCode::Policy,
        CoreError::State(_) | CoreError::DuplicateTool { .. } | CoreError::Config { .. } => {
            ErrorCode::InvalidState
        }
        CoreError::Cancelled => ErrorCode::Cancelled,
        CoreError::SchemaGeneration { .. } => ErrorCode::Internal,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use async_trait::async_trait;
    use futures::stream;
    use medal_protocol::SessionMeta;

    use super::*;
    use crate::compaction::DeterministicCompactor;
    use crate::context::HeuristicTokenEstimator;
    use crate::error::{SandboxError, StoreError};
    use crate::ports::{CommandOutput, CommandSpec, PathAccess, ProviderCapabilities};

    struct MemStore(Mutex<BTreeMap<SessionId, Vec<SessionEntry>>>);

    #[async_trait]
    impl SessionStore for MemStore {
        async fn append(
            &self,
            session_id: &SessionId,
            entry: &SessionEntry,
        ) -> Result<(), StoreError> {
            self.0
                .lock()
                .await
                .entry(*session_id)
                .or_default()
                .push(entry.clone());
            Ok(())
        }

        async fn load_entries(
            &self,
            session_id: &SessionId,
        ) -> Result<Vec<SessionEntry>, StoreError> {
            self.0
                .lock()
                .await
                .get(session_id)
                .cloned()
                .ok_or(StoreError::SessionNotFound(*session_id))
        }

        async fn list_sessions(&self) -> Result<Vec<SessionMeta>, StoreError> {
            Ok(Vec::new())
        }
    }

    struct StubSandbox;

    #[async_trait]
    impl ExecutionSandbox for StubSandbox {
        fn validate_path(&self, path: &Path, _access: PathAccess) -> Result<PathBuf, SandboxError> {
            Ok(path.to_path_buf())
        }

        async fn exec(
            &self,
            _spec: CommandSpec,
            _cancel: CancellationToken,
        ) -> Result<CommandOutput, SandboxError> {
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
            })
        }
    }

    struct FixedProvider(&'static str);

    #[async_trait]
    impl ModelProvider for FixedProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::default()
        }

        async fn stream(
            &self,
            _request: ModelRequest,
        ) -> Result<
            crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
            ProviderError,
        > {
            Ok(Box::pin(stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta(self.0.to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])))
        }
    }

    #[tokio::test]
    async fn reconfigure_swaps_same_model_without_model_changed_and_records_when_model_changes() {
        let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
        let deps = RuntimeDeps {
            provider: Arc::new(FixedProvider("initial")),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        };
        let cfg = RuntimeConfig::new("model-a", "sys", ".");
        let (handle, mut events) = AgentRuntime::spawn_new(cfg, deps).await.unwrap();
        let sid = handle.session_id();
        assert!(matches!(
            events.recv().await,
            Some(AgentEvent::SessionReady { .. })
        ));

        // 1. 同模型热重载不应向日志追加 ModelChanged
        handle
            .reconfigure(RuntimeReconfigSpec {
                model_id: "model-a".to_owned(),
                provider: Arc::new(FixedProvider("reloaded")),
                compactor: Arc::new(DeterministicCompactor),
                budget: ContextBudget {
                    context_window: 500_000,
                    ..ContextBudget::default()
                },
                max_tokens: 4096,
                thinking: ThinkingConfig::disabled(),
                cache_ttl: CacheTtl::Extended,
                max_turn_steps: 12,
                registry: None,
                sandbox: Some((Arc::new(StubSandbox), true)),
                policy: None,
            })
            .await
            .unwrap();

        let entries_after_same = store.load_entries(&sid).await.unwrap();
        assert_eq!(entries_after_same.len(), 1);
        assert!(matches!(
            entries_after_same[0].payload,
            EntryPayload::SessionCreated { .. }
        ));
        let snap = handle.snapshot().await.unwrap();
        assert_eq!(snap.budget.context_window, 500_000);

        // 验证新 Provider 已被使用
        handle.prompt("hi").await.unwrap();
        let mut got_text = String::new();
        while let Some(evt) = events.recv().await {
            match evt {
                AgentEvent::ModelTextDelta { delta, .. } => got_text.push_str(&delta),
                AgentEvent::TurnCompleted { .. } => break,
                _ => {}
            }
        }
        assert_eq!(got_text, "reloaded");

        // 2. 切换不同模型时写入 ModelChanged 并发射事件
        handle
            .reconfigure(RuntimeReconfigSpec {
                model_id: "model-b".to_owned(),
                provider: Arc::new(FixedProvider("b-reply")),
                compactor: Arc::new(DeterministicCompactor),
                budget: ContextBudget::default(),
                max_tokens: 8192,
                thinking: ThinkingConfig::disabled(),
                cache_ttl: CacheTtl::Standard,
                max_turn_steps: 20,
                registry: None,
                sandbox: None,
                policy: None,
            })
            .await
            .unwrap();

        assert!(matches!(
            events.recv().await,
            Some(AgentEvent::ModelChanged { ref previous, ref current })
                if previous == "model-a" && current == "model-b"
        ));
        let entries_after_diff = store.load_entries(&sid).await.unwrap();
        assert!(
            entries_after_diff
                .iter()
                .any(|e| matches!(e.payload, EntryPayload::ModelChanged { .. }))
        );
        let _ = handle.shutdown().await;
    }

    type CapturedRequests = Arc<Mutex<Vec<(String, Vec<Message>)>>>;

    struct CapturePromptProvider {
        captured: CapturedRequests,
        reply: &'static str,
    }

    #[async_trait]
    impl ModelProvider for CapturePromptProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::default()
        }

        async fn stream(
            &self,
            request: ModelRequest,
        ) -> Result<crate::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError>
        {
            self.captured
                .lock()
                .await
                .push((request.system_prompt, request.messages));
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta(self.reply.to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])))
        }
    }

    struct SlowTool {
        sleep: Duration,
        override_timeout: Option<Duration>,
    }

    #[async_trait]
    impl crate::ports::Tool for SlowTool {
        fn spec(&self) -> medal_protocol::ToolSpec {
            medal_protocol::ToolSpec {
                name: "slow_tool".to_owned(),
                description: "test slow tool".to_owned(),
                input_schema: serde_json::json!({"type": "object"}),
                concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
                capability: medal_protocol::CapabilityKind::FsRead,
            }
        }

        async fn execute(
            &self,
            _ctx: crate::ports::ToolContext,
            _input: serde_json::Value,
        ) -> Result<crate::ports::ToolOutput, crate::error::ToolError> {
            tokio::time::sleep(self.sleep).await;
            Ok(crate::ports::ToolOutput::text("completed"))
        }

        fn max_timeout(&self) -> Option<Duration> {
            self.override_timeout
        }
    }

    struct SingleToolCallProvider {
        called: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl ModelProvider for SingleToolCallProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::default()
        }

        async fn stream(
            &self,
            _request: ModelRequest,
        ) -> Result<crate::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError>
        {
            if self.called.swap(true, std::sync::atomic::Ordering::SeqCst) {
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(ModelStreamEvent::TextDelta("done".to_owned())),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ])))
            } else {
                Ok(Box::pin(futures::stream::iter(vec![
                    Ok(ModelStreamEvent::ToolCallStart {
                        id: ToolCallId::new("call_slow").unwrap(),
                        name: "slow_tool".to_owned(),
                    }),
                    Ok(ModelStreamEvent::ToolCallArgsDelta {
                        id: ToolCallId::new("call_slow").unwrap(),
                        delta: "{}".to_owned(),
                    }),
                    Ok(ModelStreamEvent::ToolCallEnd {
                        id: ToolCallId::new("call_slow").unwrap(),
                    }),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                    }),
                ])))
            }
        }
    }

    #[tokio::test]
    async fn update_system_prompt_applies_live_and_plan_mode_appends_guidance() {
        let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let deps = RuntimeDeps {
            provider: Arc::new(CapturePromptProvider {
                captured: Arc::clone(&captured),
                reply: "ok",
            }),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        };
        let mut cfg = RuntimeConfig::new("model-a", "initial-sys", ".");
        // 模拟 ResumePrompt::Append 场景，验证 update_system_prompt 不会重复保留旧 suffix
        cfg.projection.system_prompt_suffix = Some("appended-once".to_owned());
        let (handle, mut events) = AgentRuntime::spawn_new(cfg, deps).await.unwrap();
        let _ = events.recv().await;

        handle
            .update_system_prompt("reloaded-sys\n\nappended-once".to_owned())
            .await
            .unwrap();
        handle.set_policy_mode(PolicyMode::Plan).await.unwrap();
        let _ = events.recv().await; // PolicyModeChanged

        handle.prompt("plan this").await.unwrap();
        while let Some(evt) = events.recv().await {
            if matches!(evt, AgentEvent::TurnCompleted { .. }) {
                break;
            }
        }

        let prompts = captured.lock().await;
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].0, "reloaded-sys\n\nappended-once");
        assert_eq!(prompts[0].0.matches("appended-once").count(), 1);
        // Plan 模式通过尾部用户消息 <system_reminder> 注入指令，保持 system_prompt 字节稳定不击穿缓存
        assert!(!prompts[0].0.contains("read-only Plan mode"));
        let plan_msg_dump = format!("{:?}", prompts[0].1.last());
        assert!(plan_msg_dump.contains("<system_reminder>"));
        assert!(plan_msg_dump.contains("read-only Plan mode"));

        drop(prompts);
        handle.set_policy_mode(PolicyMode::Standard).await.unwrap();
        let _ = events.recv().await;
        handle.prompt("now act").await.unwrap();
        while let Some(evt) = events.recv().await {
            if matches!(evt, AgentEvent::TurnCompleted { .. }) {
                break;
            }
        }
        let prompts = captured.lock().await;
        assert_eq!(prompts[1].0, "reloaded-sys\n\nappended-once");
        let std_msg_dump = format!("{:?}", prompts[1].1.last());
        assert!(!std_msg_dump.contains("<system_reminder>"));
        let _ = handle.shutdown().await;
    }

    #[tokio::test]
    async fn tool_max_timeout_overrides_default_pipeline_timeout() {
        let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(SlowTool {
            sleep: Duration::from_millis(120),
            override_timeout: Some(Duration::from_secs(2)),
        }))
        .unwrap();
        let deps = RuntimeDeps {
            provider: Arc::new(SingleToolCallProvider {
                called: std::sync::atomic::AtomicBool::new(false),
            }),
            store,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(reg),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        };
        let mut cfg = RuntimeConfig::new("model-a", "sys", ".");
        // 默认超时设为极短 40ms，验证工具声明的 2s 上限可避免被管线提前杀死
        cfg.default_tool_timeout = Duration::from_millis(40);
        let (handle, mut events) = AgentRuntime::spawn_new(cfg, deps).await.unwrap();
        let _ = events.recv().await;

        handle.prompt("run slow").await.unwrap();
        let mut tool_ok = false;
        while let Some(evt) = events.recv().await {
            match evt {
                AgentEvent::ToolFinished {
                    is_error,
                    output_preview,
                    ..
                } => {
                    assert!(!is_error, "expected success, got: {output_preview}");
                    assert!(output_preview.contains("completed"));
                    tool_ok = true;
                }
                AgentEvent::TurnCompleted { .. } => break,
                _ => {}
            }
        }
        assert!(tool_ok);
        let _ = handle.shutdown().await;
    }

    struct FailingCompactor;

    #[async_trait]
    impl CompactionStrategy for FailingCompactor {
        async fn compact(
            &self,
            _request: CompactionRequest,
            _cancel: CancellationToken,
        ) -> Result<crate::ports::CompactionResult, CoreError> {
            Err(CoreError::Provider(ProviderError::Transient {
                status: Some(503),
                message: "compactor upstream temporarily unavailable".to_owned(),
            }))
        }
    }

    #[tokio::test]
    async fn proactive_compaction_transient_error_degrades_gracefully_and_continues_turn() {
        let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
        let deps = RuntimeDeps {
            provider: Arc::new(FixedProvider("still healthy")),
            store,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(FailingCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        };
        let mut cfg = RuntimeConfig::new("model-a", "sys", ".");
        cfg.budget = ContextBudget {
            context_window: 240,
            reserve_output_tokens: 40,
            compaction_threshold_percent: 50, // trigger at 100 tokens
            max_compaction_trigger_tokens: None,
        };
        let (handle, mut events) = AgentRuntime::spawn_new(cfg, deps).await.unwrap();
        let _ = events.recv().await;

        // Turn 1: 积累历史使 Turn 2 触发主动压缩
        handle.prompt("hello ".repeat(80)).await.unwrap();
        while let Some(evt) = events.recv().await {
            if matches!(evt, AgentEvent::TurnCompleted { .. }) {
                break;
            }
        }

        // Turn 2: 主动压缩失败不应中止 Turn，应发出可恢复警告并继续完成回复
        handle.prompt("second turn").await.unwrap();
        let mut saw_warning = false;
        let mut got_text = String::new();
        let mut final_stop = None;
        while let Some(evt) = events.recv().await {
            match evt {
                AgentEvent::Error {
                    turn_id: None,
                    recoverable: true,
                    message,
                    ..
                } if message.contains("proactive compaction failed") => {
                    saw_warning = true;
                }
                AgentEvent::ModelTextDelta { delta, .. } => got_text.push_str(&delta),
                AgentEvent::TurnCompleted { stop_reason, .. } => {
                    final_stop = Some(stop_reason);
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_warning);
        assert_eq!(got_text, "still healthy");
        assert_eq!(final_stop, Some(StopReason::EndTurn));
        let _ = handle.shutdown().await;
    }

    struct OverflowThenCaptureProvider {
        step: std::sync::atomic::AtomicUsize,
        captured: Mutex<Vec<ModelRequest>>,
    }

    #[async_trait]
    impl ModelProvider for OverflowThenCaptureProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::default()
        }

        async fn stream(
            &self,
            request: ModelRequest,
        ) -> Result<crate::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError>
        {
            self.captured.lock().await.push(request);
            let n = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match n {
                0 => Ok(Box::pin(stream::iter(vec![
                    Ok(ModelStreamEvent::TextDelta("turn 1 ok".to_owned())),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ]))),
                1 => Err(ProviderError::ContextOverflow {
                    prompt_tokens: Some(250_000),
                    limit: Some(200_000),
                    message: "too long".to_owned(),
                }),
                _ => Ok(Box::pin(stream::iter(vec![
                    Ok(ModelStreamEvent::TextDelta("turn 2 recovered".to_owned())),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ]))),
            }
        }
    }

    #[tokio::test]
    async fn overflow_compaction_preserves_triggering_newest_user_message() {
        let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
        let provider = Arc::new(OverflowThenCaptureProvider {
            step: std::sync::atomic::AtomicUsize::new(0),
            captured: Mutex::new(Vec::new()),
        });
        let deps = RuntimeDeps {
            provider: Arc::clone(&provider) as Arc<dyn ModelProvider>,
            store,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        };
        let (handle, mut events) =
            AgentRuntime::spawn_new(RuntimeConfig::new("model-a", "sys", "."), deps)
                .await
                .unwrap();
        let _ = events.recv().await;

        handle.prompt("old turn context").await.unwrap();
        while let Some(evt) = events.recv().await {
            if matches!(evt, AgentEvent::TurnCompleted { .. }) {
                break;
            }
        }

        handle
            .prompt("UNIQUE_TRIGGERING_USER_REQUEST_42")
            .await
            .unwrap();
        while let Some(evt) = events.recv().await {
            if matches!(evt, AgentEvent::TurnCompleted { .. }) {
                break;
            }
        }

        let captured = provider.captured.lock().await;
        assert_eq!(captured.len(), 3);
        let retry_msgs = &captured[2].messages;
        assert!(retry_msgs.len() >= 2);
        assert!(format!("{:?}", retry_msgs[0]).contains("Conversation Summary"));
        assert_eq!(
            retry_msgs.last(),
            Some(&Message::user_text("UNIQUE_TRIGGERING_USER_REQUEST_42"))
        );
        let _ = handle.shutdown().await;
    }

    #[test]
    fn find_safe_proactive_cut_does_not_deadlock_on_orphan_tool_use() {
        let root = SessionEntry::new(
            None,
            10,
            EntryPayload::SessionCreated {
                model: "m".to_owned(),
                system_prompt: "s".to_owned(),
                workspace_root: None,
            },
        );
        let u1 = SessionEntry::new(
            Some(root.id),
            20,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("turn 1")],
            },
        );
        // 模拟中断遗留的无 ToolResults 孤儿 ToolUse
        let orphan_tool_use = SessionEntry::new(
            Some(u1.id),
            30,
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![ContentBlock::ToolUse {
                    id: ToolCallId::new("orphan_call").unwrap(),
                    name: "read_file".to_owned(),
                    input: json!({}),
                }],
                usage: TokenUsage::default(),
                stop_reason: StopReason::ToolUse,
            },
        );
        let u2 = SessionEntry::new(
            Some(orphan_tool_use.id),
            40,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("turn 2")],
            },
        );
        let tail = vec![&u1, &orphan_tool_use, &u2];
        assert_eq!(find_safe_proactive_cut(&tail, u2.id), Some(2));
    }

    struct ScriptedStreamProvider {
        responses: Mutex<VecDeque<Vec<Result<ModelStreamEvent, ProviderError>>>>,
    }

    #[async_trait]
    impl ModelProvider for ScriptedStreamProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::default()
        }

        async fn stream(
            &self,
            _request: ModelRequest,
        ) -> Result<crate::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError>
        {
            let items = self.responses.lock().await.pop_front().unwrap();
            Ok(Box::pin(stream::iter(items)))
        }
    }

    #[tokio::test]
    async fn consume_model_stream_handles_max_tokens_partial_tool_call_gracefully() {
        let store1 = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
        let p1 = Arc::new(ScriptedStreamProvider {
            responses: Mutex::new(VecDeque::from([vec![
                Ok(ModelStreamEvent::TextDelta("partial answer ".to_owned())),
                Ok(ModelStreamEvent::ToolCallStart {
                    id: ToolCallId::new("cut_call").unwrap(),
                    name: "slow_tool".to_owned(),
                }),
                Ok(ModelStreamEvent::ToolCallArgsDelta {
                    id: ToolCallId::new("cut_call").unwrap(),
                    delta: "{\"path\":\"trunc".to_owned(),
                }),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::MaxTokens,
                }),
            ]])),
        });
        let mut reg1 = ToolRegistry::new();
        reg1.register(Arc::new(SlowTool {
            sleep: Duration::from_millis(1),
            override_timeout: None,
        }))
        .unwrap();
        let (handle1, mut rx1) = AgentRuntime::spawn_new(
            RuntimeConfig::new("m", "s", "."),
            RuntimeDeps {
                provider: p1,
                store: store1,
                sandbox: Arc::new(StubSandbox),
                registry: Arc::new(reg1),
                policy: PolicyEngine::safe_defaults(),
                hooks: Vec::new(),
                compactor: Arc::new(DeterministicCompactor),
                estimator: Arc::new(HeuristicTokenEstimator),
            },
        )
        .await
        .unwrap();
        let _ = rx1.recv().await;
        handle1.prompt("trigger max_tokens").await.unwrap();
        let mut stop1 = None;
        let mut saw_tool_started = false;
        while let Some(evt) = rx1.recv().await {
            match evt {
                AgentEvent::ToolStarted { .. } => saw_tool_started = true,
                AgentEvent::TurnCompleted { stop_reason, .. } => {
                    stop1 = Some(stop_reason);
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(stop1, Some(StopReason::MaxTokens));
        assert!(!saw_tool_started);
        let _ = handle1.shutdown().await;
    }

    #[tokio::test]
    async fn consume_model_stream_normalizes_end_turn_with_complete_tool_calls() {
        let store2 = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
        let p2 = Arc::new(ScriptedStreamProvider {
            responses: Mutex::new(VecDeque::from([
                vec![
                    Ok(ModelStreamEvent::ToolCallStart {
                        id: ToolCallId::new("ok_call").unwrap(),
                        name: "slow_tool".to_owned(),
                    }),
                    Ok(ModelStreamEvent::ToolCallArgsDelta {
                        id: ToolCallId::new("ok_call").unwrap(),
                        delta: "{}".to_owned(),
                    }),
                    Ok(ModelStreamEvent::ToolCallEnd {
                        id: ToolCallId::new("ok_call").unwrap(),
                    }),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ],
                vec![
                    Ok(ModelStreamEvent::TextDelta("tool finished ok".to_owned())),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ],
            ])),
        });
        let mut reg2 = ToolRegistry::new();
        reg2.register(Arc::new(SlowTool {
            sleep: Duration::from_millis(1),
            override_timeout: None,
        }))
        .unwrap();
        let (handle2, mut rx2) = AgentRuntime::spawn_new(
            RuntimeConfig::new("m", "s", "."),
            RuntimeDeps {
                provider: p2,
                store: store2,
                sandbox: Arc::new(StubSandbox),
                registry: Arc::new(reg2),
                policy: PolicyEngine::safe_defaults(),
                hooks: Vec::new(),
                compactor: Arc::new(DeterministicCompactor),
                estimator: Arc::new(HeuristicTokenEstimator),
            },
        )
        .await
        .unwrap();
        let _ = rx2.recv().await;
        handle2.prompt("gateway stop with tool").await.unwrap();
        let mut executed = false;
        let mut stop2 = None;
        while let Some(evt) = rx2.recv().await {
            match evt {
                AgentEvent::ToolFinished {
                    is_error: false,
                    output_preview,
                    ..
                } if output_preview.contains("completed") => {
                    executed = true;
                }
                AgentEvent::TurnCompleted { stop_reason, .. } => {
                    stop2 = Some(stop_reason);
                    break;
                }
                _ => {}
            }
        }
        assert!(executed);
        assert_eq!(stop2, Some(StopReason::EndTurn));
        let _ = handle2.shutdown().await;
    }

    #[test]
    fn find_safe_overflow_cut_preserves_latest_tool_results_step() {
        let t = TurnId::new();
        let u1 = SessionEntry::new(
            None,
            10,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("investigate")],
            },
        );
        let a1 = SessionEntry::new(
            Some(u1.id),
            20,
            EntryPayload::AssistantMessage {
                turn_id: t,
                content: vec![ContentBlock::ToolUse {
                    id: ToolCallId::new("c1").unwrap(),
                    name: "read".to_owned(),
                    input: json!({}),
                }],
                usage: TokenUsage::default(),
                stop_reason: StopReason::ToolUse,
            },
        );
        let tr1 = SessionEntry::new(
            Some(a1.id),
            30,
            EntryPayload::ToolResults {
                turn_id: t,
                results: vec![ContentBlock::tool_result_text(
                    ToolCallId::new("c1").unwrap(),
                    "step1",
                    false,
                )],
                delegated_usage: TokenUsage::default(),
            },
        );
        let a2 = SessionEntry::new(
            Some(tr1.id),
            40,
            EntryPayload::AssistantMessage {
                turn_id: t,
                content: vec![ContentBlock::ToolUse {
                    id: ToolCallId::new("c2").unwrap(),
                    name: "read".to_owned(),
                    input: json!({}),
                }],
                usage: TokenUsage::default(),
                stop_reason: StopReason::ToolUse,
            },
        );
        let tr2 = SessionEntry::new(
            Some(a2.id),
            50,
            EntryPayload::ToolResults {
                turn_id: t,
                results: vec![ContentBlock::tool_result_text(
                    ToolCallId::new("c2").unwrap(),
                    "latest_result",
                    false,
                )],
                delegated_usage: TokenUsage::default(),
            },
        );
        let tail = vec![&u1, &a1, &tr1, &a2, &tr2];
        // 应保留最新的 (a2, tr2) 对，只压缩 [u1, a1, tr1]
        assert_eq!(find_safe_overflow_cut(&tail, u1.id), 3);
    }

    struct GateTool {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl crate::ports::Tool for GateTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "slow_tool".to_owned(),
                description: "gate".to_owned(),
                input_schema: json!({"type": "object"}),
                concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
                capability: medal_protocol::CapabilityKind::FsRead,
            }
        }

        async fn execute(
            &self,
            _ctx: crate::ports::ToolContext,
            _input: Value,
        ) -> Result<crate::ports::ToolOutput, crate::error::ToolError> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(crate::ports::ToolOutput::text("ok"))
        }
    }

    #[tokio::test]
    async fn mid_turn_config_commands_do_not_interleave_tool_use_and_results() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(GateTool {
            entered: Arc::clone(&entered),
            release: Arc::clone(&release),
        }))
        .unwrap();
        let (handle, mut events) = AgentRuntime::spawn_new(
            RuntimeConfig::new("m", "s", "."),
            RuntimeDeps {
                provider: Arc::new(SingleToolCallProvider {
                    called: std::sync::atomic::AtomicBool::new(false),
                }),
                store: Arc::clone(&store) as Arc<dyn SessionStore>,
                sandbox: Arc::new(StubSandbox),
                registry: Arc::new(reg),
                policy: PolicyEngine::safe_defaults(),
                hooks: Vec::new(),
                compactor: Arc::new(DeterministicCompactor),
                estimator: Arc::new(HeuristicTokenEstimator),
            },
        )
        .await
        .unwrap();
        let sid = handle.session_id();
        let _ = events.recv().await;

        handle.prompt("start").await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), entered.notified())
            .await
            .unwrap();

        handle.set_policy_mode(PolicyMode::AutoEdit).await.unwrap();
        handle
            .set_thinking(ThinkingConfig::adaptive(
                medal_protocol::ReasoningEffort::High,
            ))
            .await
            .unwrap();
        handle.rename_session("deferred title").await.unwrap();

        release.notify_one();
        let mut saw_renamed = false;
        while let Some(evt) = events.recv().await {
            match evt {
                AgentEvent::SessionRenamed { title } if title == "deferred title" => {
                    saw_renamed = true;
                }
                AgentEvent::TurnCompleted { .. } => break,
                _ => {}
            }
        }
        assert!(saw_renamed);

        // 验证 AssistantMessage(ToolUse) 紧邻 ToolResults，配置变更节点统一落在 Turn 尾部
        let entries = store.load_entries(&sid).await.unwrap();
        let asst_tool_pos = entries
            .iter()
            .position(|e| matches!(e.payload, EntryPayload::AssistantMessage { .. }))
            .unwrap();
        assert!(matches!(
            entries[asst_tool_pos + 1].payload,
            EntryPayload::ToolResults { .. }
        ));
        assert!(
            entries
                .iter()
                .any(|e| matches!(e.payload, EntryPayload::PolicyModeChanged { .. }))
        );
        assert!(
            entries
                .iter()
                .any(|e| matches!(e.payload, EntryPayload::ThinkingChanged { .. }))
        );
        assert!(
            entries
                .iter()
                .any(|e| matches!(e.payload, EntryPayload::SessionRenamed { .. }))
        );
        let _ = handle.shutdown().await;
    }

    #[tokio::test]
    async fn max_tokens_truncated_tool_call_with_active_thinking_emits_notice_and_text_block() {
        let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
        let provider = Arc::new(ScriptedStreamProvider {
            responses: Mutex::new(VecDeque::from([vec![
                Ok(ModelStreamEvent::ThinkingDelta(
                    "reasoning before tool".to_owned(),
                )),
                Ok(ModelStreamEvent::ThinkingSignature("sig_123".to_owned())),
                Ok(ModelStreamEvent::ToolCallStart {
                    id: ToolCallId::new("cut_call").unwrap(),
                    name: "slow_tool".to_owned(),
                }),
                Ok(ModelStreamEvent::ToolCallArgsDelta {
                    id: ToolCallId::new("cut_call").unwrap(),
                    delta: "{\"path\":\"trunc".to_owned(),
                }),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::MaxTokens,
                }),
            ]])),
        });
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(SlowTool {
            sleep: Duration::from_millis(1),
            override_timeout: None,
        }))
        .unwrap();
        let (handle, mut rx) = AgentRuntime::spawn_new(
            RuntimeConfig::new("m", "s", "."),
            RuntimeDeps {
                provider,
                store: Arc::clone(&store) as Arc<dyn SessionStore>,
                sandbox: Arc::new(StubSandbox),
                registry: Arc::new(reg),
                policy: PolicyEngine::safe_defaults(),
                hooks: Vec::new(),
                compactor: Arc::new(DeterministicCompactor),
                estimator: Arc::new(HeuristicTokenEstimator),
            },
        )
        .await
        .unwrap();
        let sid = handle.session_id();
        let _ = rx.recv().await;

        handle
            .prompt("trigger max_tokens with thinking")
            .await
            .unwrap();
        let mut streamed_text = String::new();
        let mut stop = None;
        while let Some(evt) = rx.recv().await {
            match evt {
                AgentEvent::ModelTextDelta { delta, .. } => streamed_text.push_str(&delta),
                AgentEvent::TurnCompleted { stop_reason, .. } => {
                    stop = Some(stop_reason);
                    break;
                }
                _ => {}
            }
        }

        assert_eq!(stop, Some(StopReason::MaxTokens));
        assert!(streamed_text.contains("Response truncated at max_tokens"));

        let entries = store.load_entries(&sid).await.unwrap();
        let asst = entries
            .iter()
            .find_map(|e| match &e.payload {
                EntryPayload::AssistantMessage { content, .. } => Some(content),
                _ => None,
            })
            .unwrap();
        assert!(
            asst.iter()
                .any(|b| matches!(b, ContentBlock::Thinking { .. }))
        );
        assert!(asst.iter().any(|b| matches!(
            b,
            ContentBlock::Text { text } if text.contains("Response truncated at max_tokens")
        )));
        let _ = handle.shutdown().await;
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn fork_preserves_usage_anchor_invalidation_when_system_prompt_override_is_active() {
        let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
        let provider = Arc::new(ScriptedStreamProvider {
            responses: Mutex::new(VecDeque::from([
                vec![
                    Ok(ModelStreamEvent::TextDelta("turn 1".to_owned())),
                    Ok(ModelStreamEvent::Usage(TokenUsage {
                        input_tokens: 1_500,
                        output_tokens: 20,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    })),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ],
                vec![
                    Ok(ModelStreamEvent::TextDelta("turn 2".to_owned())),
                    Ok(ModelStreamEvent::Usage(TokenUsage {
                        input_tokens: 1_800,
                        output_tokens: 25,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    })),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ],
                vec![
                    Ok(ModelStreamEvent::TextDelta("forked turn".to_owned())),
                    Ok(ModelStreamEvent::Usage(TokenUsage {
                        input_tokens: 2_100,
                        output_tokens: 30,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    })),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ],
            ])),
        });
        let (handle, mut events) = AgentRuntime::spawn_new(
            RuntimeConfig::new("m", "original-sys", "."),
            RuntimeDeps {
                provider,
                store: Arc::clone(&store) as Arc<dyn SessionStore>,
                sandbox: Arc::new(StubSandbox),
                registry: Arc::new(ToolRegistry::new()),
                policy: PolicyEngine::safe_defaults(),
                hooks: Vec::new(),
                compactor: Arc::new(DeterministicCompactor),
                estimator: Arc::new(HeuristicTokenEstimator),
            },
        )
        .await
        .unwrap();
        let _ = events.recv().await;

        handle.prompt("first turn").await.unwrap();
        while let Some(evt) = events.recv().await {
            if matches!(evt, AgentEvent::TurnCompleted { .. }) {
                break;
            }
        }
        let after_turn1 = handle.snapshot().await.unwrap();
        let fork_target = after_turn1.head_entry_id.unwrap();
        assert_eq!(
            after_turn1.context.estimate_source,
            crate::context::TokenEstimateSource::AnchoredUsage
        );

        // 更新系统提示词后跑第二轮，再回退分叉到第一轮（第一轮的 usage 是在旧系统提示词下测得的）
        handle
            .update_system_prompt("updated-much-longer-system-prompt".to_owned())
            .await
            .unwrap();
        handle.prompt("second turn").await.unwrap();
        while let Some(evt) = events.recv().await {
            if matches!(evt, AgentEvent::TurnCompleted { .. }) {
                break;
            }
        }

        handle.fork(fork_target).await.unwrap();
        while let Some(evt) = events.recv().await {
            if matches!(evt, AgentEvent::SessionForked { .. }) {
                break;
            }
        }
        let after_fork = handle.snapshot().await.unwrap();
        assert_eq!(
            after_fork.context.estimate_source,
            crate::context::TokenEstimateSource::Heuristic
        );

        // 在分叉分支上完成一轮新推理后，恢复 AnchoredUsage
        handle.prompt("on forked branch").await.unwrap();
        while let Some(evt) = events.recv().await {
            if matches!(evt, AgentEvent::TurnCompleted { .. }) {
                break;
            }
        }
        let after_fork_turn = handle.snapshot().await.unwrap();
        assert_eq!(
            after_fork_turn.context.estimate_source,
            crate::context::TokenEstimateSource::AnchoredUsage
        );
        let _ = handle.shutdown().await;
    }
}
