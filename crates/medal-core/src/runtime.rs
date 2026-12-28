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

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use medal_protocol::{
    AgentEvent, Command, ContentBlock, EntryId, EntryPayload, ErrorCode, PolicyMode, SessionEntry,
    SessionId, StopReason, TokenUsage, ToolCall, ToolCallId, TurnId,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::context::{ContextBudget, ContextProjector, ProjectionConfig, TokenEstimator};
use crate::error::{CoreError, ProviderError};
use crate::pipeline::{ApprovalBroker, MalformedInputMap, ToolPipeline};
use crate::policy::PolicyEngine;
use crate::ports::{
    CompactionRequest, CompactionStrategy, ExecutionSandbox, Hook, ModelProvider, ModelRequest,
    ModelStreamEvent, SessionStore, TurnHookAction,
};
use crate::state::SessionState;
use crate::tool::ToolRegistry;
use crate::truncation::TruncationConfig;

// =============================================================================
// 1. 运行时配置、依赖包与外部控制句柄（SessionHandle）
// =============================================================================

/// 会话运行时的可调运行参数配置。
#[derive(Debug, Clone, PartialEq)]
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
    /// 上行控制指令有界通道容量。
    pub command_channel_capacity: usize,
    /// 下行事件流有界通道容量（无损传递，慢消费会施加背压而非丢事件）。
    pub event_channel_capacity: usize,
    /// 是否以非交互子代理模式运行。
    pub is_subagent: bool,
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
            command_channel_capacity: 64,
            event_channel_capacity: 256,
            is_subagent: false,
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
    cmd_tx: mpsc::Sender<Command>,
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
        self.cmd_tx.send(cmd).await.map_err(|_| CoreError::Config {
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

    /// 运行中动态切换 [`PolicyMode`]（支持切入/退出 Bypass 模式并在会话日志审计留痕）。
    pub async fn set_policy_mode(&self, mode: PolicyMode) -> Result<(), CoreError> {
        self.send(Command::SetPolicyMode { mode }).await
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

        // 历史 PolicyModeChanged 只用于审计。投影和压缩必须使用本次 Provider 绑定的模型。
        config
            .projection
            .model_override
            .get_or_insert_with(|| config.model.clone());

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
        self.state.write().await.fork_to(target_entry_id)?;
        Ok(target_entry_id)
    }

    async fn snapshot(&self) -> SessionState {
        self.state.read().await.clone()
    }
}

struct ActiveTurn {
    token: CancellationToken,
    turn_id: TurnId,
    handle: JoinHandle<(TokenUsage, StopReason)>,
}

struct SessionActor {
    config: RuntimeConfig,
    deps: RuntimeDeps,
    journal: SessionJournal,
    policy: Arc<RwLock<PolicyEngine>>,
    hooks: Arc<Vec<Arc<dyn Hook>>>,
    approvals: ApprovalBroker,
    steer_queue: Arc<Mutex<VecDeque<Vec<ContentBlock>>>>,
    session_token: CancellationToken,
    cmd_rx: mpsc::Receiver<Command>,
    event_tx: mpsc::Sender<AgentEvent>,
    active_turn: Option<ActiveTurn>,
}

impl SessionActor {
    fn new(
        state: SessionState,
        config: RuntimeConfig,
        deps: RuntimeDeps,
        cmd_rx: mpsc::Receiver<Command>,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Self {
        let journal = SessionJournal::new(state, Arc::clone(&deps.store));
        let policy = Arc::new(RwLock::new(deps.policy.clone()));
        let hooks = Arc::new(deps.hooks.clone());
        Self {
            config,
            deps,
            journal,
            policy,
            hooks,
            approvals: ApprovalBroker::new(),
            steer_queue: Arc::new(Mutex::new(VecDeque::new())),
            session_token: CancellationToken::new(),
            cmd_rx,
            event_tx,
            active_turn: None,
        }
    }

    async fn run(mut self) {
        loop {
            tokio::select! {
                maybe_cmd = self.cmd_rx.recv() => {
                    match maybe_cmd {
                        Some(Command::Shutdown) | None => {
                            self.shutdown_active_turn().await;
                            break;
                        }
                        Some(cmd) => {
                            self.handle_command(cmd).await;
                        }
                    }
                }
                res = async {
                    match self.active_turn.as_mut() {
                        Some(turn) => (&mut turn.handle).await,
                        None => std::future::pending().await,
                    }
                }, if self.active_turn.is_some() => {
                    // 先转为空闲再发布完成事件，订阅方此时即可提交下一轮。
                    if let Some(turn) = self.active_turn.take() {
                        self.finish_turn(turn.turn_id, res).await;
                    }
                }
            }
        }
    }

    async fn finish_turn(
        &self,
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
        let _ = self
            .event_tx
            .send(AgentEvent::TurnCompleted {
                turn_id,
                usage,
                stop_reason,
            })
            .await;
    }

    async fn handle_command(&mut self, cmd: Command) {
        match cmd {
            Command::ApproveTool { call_id, decision } => {
                let resolved = self.approvals.resolve(&call_id, decision).await;
                if !resolved {
                    self.emit_error(
                        None,
                        ErrorCode::InvalidState,
                        format!("no pending approval found for tool call '{call_id}'"),
                        true,
                    )
                    .await;
                }
            }
            Command::Cancel => {
                if let Some(turn) = &self.active_turn {
                    turn.token.cancel();
                    self.approvals.cancel_all().await;
                }
            }
            Command::Steer { content } => {
                if self.active_turn.is_some() {
                    self.steer_queue.lock().await.push_back(content);
                } else {
                    self.start_turn(content).await;
                }
            }
            Command::SetPolicyMode { mode } => {
                self.handle_set_policy_mode(mode).await;
            }
            Command::Prompt { content } => {
                if self.active_turn.is_some() {
                    self.emit_error(
                        None,
                        ErrorCode::InvalidState,
                        "cannot start a new prompt while a turn is active; use Steer or Cancel"
                            .to_owned(),
                        true,
                    )
                    .await;
                } else {
                    self.start_turn(content).await;
                }
            }
            Command::Compact { instructions } => {
                if self.active_turn.is_some() {
                    self.emit_error(
                        None,
                        ErrorCode::InvalidState,
                        "cannot compact session while a turn is active".to_owned(),
                        true,
                    )
                    .await;
                } else {
                    self.handle_manual_compact(instructions).await;
                }
            }
            Command::Fork { from_entry_id } => {
                if self.active_turn.is_some() {
                    self.emit_error(
                        None,
                        ErrorCode::InvalidState,
                        "cannot fork session while a turn is active".to_owned(),
                        true,
                    )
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

    async fn handle_set_policy_mode(&self, mode: PolicyMode) {
        let previous = self.policy.read().await.mode();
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
        let _ = self
            .event_tx
            .send(AgentEvent::PolicyModeChanged {
                previous,
                current: mode,
            })
            .await;
    }

    async fn handle_manual_compact(&self, instructions: Option<String>) {
        let ctx = TurnRunner::from_actor(self, self.session_token.child_token());
        match ctx.compact_active_branch(instructions).await {
            Ok(Some(cp)) => {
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
            Ok(None) => {}
            Err(err) => {
                self.emit_error(None, ErrorCode::Internal, err.to_string(), true)
                    .await;
            }
        }
    }

    async fn handle_fork(&self, from_entry_id: EntryId) {
        match self.journal.fork_to(from_entry_id).await {
            Ok(new_head_id) => {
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
        // 清理残留的未消费 Steer 队列
        self.steer_queue.lock().await.clear();

        let turn_token = self.session_token.child_token();
        let runner = TurnRunner::from_actor(self, turn_token.clone());
        let turn_id = TurnId::new();

        let handle = tokio::spawn(runner.execute(turn_id, initial_prompt));

        self.active_turn = Some(ActiveTurn {
            turn_id,
            token: turn_token,
            handle,
        });
    }

    async fn shutdown_active_turn(&mut self) {
        self.session_token.cancel();
        self.approvals.cancel_all().await;
        if let Some(turn) = self.active_turn.take() {
            turn.token.cancel();
            self.finish_turn(turn.turn_id, turn.handle.await).await;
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
            sandbox_enabled: actor.config.sandbox_enabled,
            default_tool_timeout: actor.config.default_tool_timeout,
            truncation: actor.config.truncation.clone(),
            registry: Arc::clone(&actor.deps.registry),
            sandbox: Arc::clone(&actor.deps.sandbox),
            policy: Arc::clone(&actor.policy),
            hooks: Arc::clone(&actor.hooks),
            approvals: actor.approvals.clone(),
            event_tx: actor.event_tx.clone(),
        };

        Self {
            config: actor.config.clone(),
            provider: Arc::clone(&actor.deps.provider),
            compactor: Arc::clone(&actor.deps.compactor),
            estimator: Arc::clone(&actor.deps.estimator),
            journal: actor.journal.clone(),
            pipeline,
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

        if let Err(err) = self
            .journal
            .append_payload(EntryPayload::UserMessage {
                content: initial_prompt,
            })
            .await
        {
            self.emit_turn_error(turn_id, ErrorCode::Store, err.to_string())
                .await;
            return (total_usage, StopReason::Failed);
        }

        for _step in 0..self.config.max_turn_steps.max(1) {
            if self.cancel.is_cancelled() {
                return (total_usage, StopReason::Cancelled);
            }

            let outcome = match self.run_single_step(turn_id).await {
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

            total_usage.accumulate(&outcome.usage);

            if outcome.tool_calls.is_empty() {
                // 模型未再发起工具调用，但若用户在运行中插入了 Steer 纠偏，则继续下一轮响应
                let steered = self.drain_steer_messages().await;
                if steered.is_empty() {
                    return (total_usage, outcome.stop_reason);
                }
                if !self.append_steered_messages(turn_id, steered).await {
                    return (total_usage, StopReason::Failed);
                }
                continue;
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

            // 单写者按确定性顺序持久化审批审计记录与 ToolResults
            if let Err(err) = self.persist_tool_outcomes(turn_id, outcomes).await {
                self.emit_turn_error(turn_id, ErrorCode::Store, err.to_string())
                    .await;
                return (total_usage, StopReason::Failed);
            }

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

        (total_usage, StopReason::MaxTokens)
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

    async fn run_single_step(&self, turn_id: TurnId) -> Result<ModelStepOutcome, CoreError> {
        let mut projected = self.project_current().await?;

        // 若投影检测到上下文即将触及预算警戒线，主动先做一次 Compaction
        if projected.needs_compaction
            && let Some(cp) = self.compact_active_branch(None).await?
        {
            self.emit_compacted_event(&cp).await;
            projected = self.project_current().await?;
        }

        self.run_before_model_hooks(turn_id, &projected.request)
            .await?;

        let outcome = match self
            .invoke_model_with_retry(turn_id, projected.request)
            .await
        {
            Ok(out) => out,
            Err(CoreError::Provider(ProviderError::ContextOverflow { .. })) => {
                // 上游仍然报溢出时：强制执行一次紧急压缩并重投影重试一次
                if let Some(cp) = self.compact_active_branch(None).await? {
                    self.emit_compacted_event(&cp).await;
                }
                let retry_projected = self.project_current().await?;
                self.run_before_model_hooks(turn_id, &retry_projected.request)
                    .await?;
                self.invoke_model_with_retry(turn_id, retry_projected.request)
                    .await?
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

        Ok(outcome)
    }

    async fn project_current(&self) -> Result<crate::context::ProjectedContext, CoreError> {
        let snapshot = self.journal.snapshot().await;
        ContextProjector::project(
            &snapshot,
            &self.pipeline.registry,
            &self.config.budget,
            self.estimator.as_ref(),
            &self.config.projection,
        )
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
        let factor = 1_u32
            .checked_shl(u32::try_from(attempt).unwrap_or(10))
            .unwrap_or(1024);
        let delay =
            retry_after.unwrap_or_else(|| self.config.retry_base_delay.saturating_mul(factor));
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
                        Some(Ok(ModelStreamEvent::Done {stop_reason})) => {
                            if acc.tool_map.values().any(|call| !call.ended)
                                || (!acc.tool_map.is_empty() && stop_reason != StopReason::ToolUse) {
                                return Err((CoreError::Provider(ProviderError::StreamCorrupted {
                                    message: "stream ended with incomplete tool calls".to_owned(),
                                }), acc.emitted_any_delta));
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

    async fn compact_active_branch(
        &self,
        instructions: Option<String>,
    ) -> Result<Option<SessionEntry>, CoreError> {
        let snapshot = self.journal.snapshot().await;
        let branch = snapshot.active_branch()?;
        if branch.is_empty() {
            return Ok(None);
        }

        let start_idx = branch
            .iter()
            .rposition(|e| matches!(e.payload, EntryPayload::CompactionCheckpoint { .. }))
            .unwrap_or(0);

        let entries_to_compact: Vec<SessionEntry> = branch
            .iter()
            .skip(start_idx)
            .filter(|e| !matches!(e.payload, EntryPayload::SessionCreated { .. }))
            .map(|e| (*e).clone())
            .collect();

        if entries_to_compact.is_empty() {
            return Ok(None);
        }

        let covers_up_to = entries_to_compact
            .last()
            .map(|e| e.id)
            .ok_or(CoreError::State(crate::error::StateError::EmptySession))?;
        let original_entry_count = entries_to_compact.len();
        let model = self
            .config
            .projection
            .model_override
            .clone()
            .or_else(|| snapshot.model().map(str::to_owned))
            .unwrap_or_else(|| self.config.model.clone());

        let result = self
            .compactor
            .compact(
                CompactionRequest {
                    session_id: self.journal.session_id,
                    model,
                    entries: entries_to_compact,
                    instructions,
                    target_max_tokens: self.config.budget.effective_input_limit() / 4,
                },
                self.cancel.clone(),
            )
            .await?;

        let entry = self
            .journal
            .append_payload(EntryPayload::CompactionCheckpoint {
                summary: result.summary,
                covers_up_to,
                original_entry_count,
                estimated_tokens: result.estimated_tokens,
            })
            .await?;

        Ok(Some(entry))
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
    ) -> Result<(), CoreError> {
        let mut results = Vec::with_capacity(outcomes.len());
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
            results.push(outcome.result_block);
        }

        self.journal
            .append_payload(EntryPayload::ToolResults { turn_id, results })
            .await?;

        Ok(())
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

#[derive(Default)]
struct StreamAccumulator {
    thinking_buf: String,
    thinking_sig: Option<String>,
    redacted_thinking: bool,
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
                self.emitted_any_delta = true;
                self.thinking_buf.push_str(&delta);
                let _ = event_tx
                    .send(AgentEvent::ModelThinkingDelta { turn_id, delta })
                    .await;
            }
            ModelStreamEvent::ThinkingSignature(sig) => {
                // 设计意图：Anthropic SSE 可能把单个 thinking 块的 signature 拆成多帧 signature_delta 下发，
                // 必须拼接而非覆盖。
                self.thinking_sig
                    .get_or_insert_with(String::new)
                    .push_str(&sig);
            }
            ModelStreamEvent::RedactedThinking => {
                self.redacted_thinking = true;
            }
            ModelStreamEvent::ToolCallStart { id, name } => {
                self.emitted_any_delta = true;
                if !self.tool_map.contains_key(&id) {
                    self.tool_order.push(id.clone());
                }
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
                self.emitted_any_delta = true;
                if let Some(pending) = self.tool_map.get_mut(&id) {
                    pending.args_buf.push_str(&delta);
                }
                let _ = event_tx
                    .send(AgentEvent::ModelToolCallDelta {
                        turn_id,
                        call_id: id,
                        name: None,
                        args_delta: delta,
                    })
                    .await;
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

    fn finalize(mut self, stop_reason: StopReason) -> ModelStepOutcome {
        let mut assistant_blocks = Vec::new();
        if !self.thinking_buf.is_empty() || self.thinking_sig.is_some() || self.redacted_thinking {
            assistant_blocks.push(ContentBlock::Thinking {
                text: self.thinking_buf,
                signature: self.thinking_sig,
                redacted: self.redacted_thinking,
            });
        }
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
