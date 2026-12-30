//! 顶层无死锁事件循环（`SessionActor`）：同时驱动控制指令与后台 Turn/压缩任务。

use std::collections::VecDeque;
use std::sync::Arc;

use medal_protocol::{
    AgentEvent, Command, ContentBlock, EntryId, EntryPayload, ErrorCode, PolicyMode, SessionEntry,
    StopReason, ThinkingConfig, TokenUsage, TurnId,
};
use tokio::sync::{Mutex, RwLock, mpsc, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::context::ContextProjector;
use crate::error::CoreError;
use crate::pipeline::ApprovalBroker;
use crate::policy::PolicyEngine;
use crate::ports::{Hook, UserQuestionBroker};
use crate::state::SessionState;

use super::compaction_plan::{CompactionMode, effective_projection_for_mode, map_error_code};
use super::config::{
    ModelSwitchSpec, RuntimeConfig, RuntimeDeps, RuntimeReconfigSpec, SessionSnapshot,
};
use super::handle::ActorMessage;
use super::journal::SessionJournal;
use super::turn::TurnRunner;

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

pub(super) struct SessionActor {
    pub(super) config: RuntimeConfig,
    pub(super) deps: RuntimeDeps,
    pub(super) journal: SessionJournal,
    pub(super) policy: Arc<RwLock<PolicyEngine>>,
    pub(super) policy_revision: Arc<watch::Sender<u64>>,
    initial_policy_mode: PolicyMode,
    pub(super) thinking: Arc<RwLock<ThinkingConfig>>,
    initial_thinking: ThinkingConfig,
    pub(super) usage_anchor_after: Arc<RwLock<Option<EntryId>>>,
    pending_policy_mode: Option<(PolicyMode, PolicyMode)>,
    pending_thinking: Option<ThinkingConfig>,
    pending_rename: Option<String>,
    pub(super) hooks: Arc<Vec<Arc<dyn Hook>>>,
    pub(super) approvals: ApprovalBroker,
    pub(super) questions: UserQuestionBroker,
    pub(super) steer_queue: Arc<Mutex<VecDeque<Vec<ContentBlock>>>>,
    session_token: CancellationToken,
    pub(super) cmd_rx: mpsc::Receiver<ActorMessage>,
    pub(super) event_tx: mpsc::Sender<AgentEvent>,
    active_task: Option<ActiveTask>,
}

impl SessionActor {
    pub(super) fn new(
        state: SessionState,
        config: RuntimeConfig,
        deps: RuntimeDeps,
        initial_thinking: ThinkingConfig,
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
        let initial_policy_mode = deps.policy.mode();
        let policy = Arc::new(RwLock::new(deps.policy.clone()));
        let (policy_revision_tx, _policy_revision_rx) = watch::channel(0_u64);
        let thinking = Arc::new(RwLock::new(config.projection.thinking.clone()));
        let hooks = Arc::new(deps.hooks.clone());
        Self {
            config,
            deps,
            journal,
            policy,
            policy_revision: Arc::new(policy_revision_tx),
            initial_policy_mode,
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

    pub(super) async fn run(mut self) {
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
        let next_provider_id = if spec.model_id == self.config.model {
            spec.provider_id
                .clone()
                .or_else(|| self.config.provider.clone())
        } else {
            spec.provider_id.clone()
        };

        self.journal
            .append_payload(EntryPayload::ModelChanged {
                previous: previous.clone(),
                current: current.clone(),
                provider: next_provider_id.clone(),
            })
            .await?;

        self.config.model.clone_from(&spec.model_id);
        self.config.provider = next_provider_id;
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

    #[allow(clippy::too_many_lines)]
    async fn handle_reconfigure(&mut self, spec: RuntimeReconfigSpec) -> Result<(), CoreError> {
        if self.active_task.is_some() {
            return Err(CoreError::Config {
                message: "cannot reconfigure runtime while a task is active".to_owned(),
            });
        }

        let previous_model = self.config.model.clone();
        let current_model = spec.model_id.clone();
        let next_provider_id = if spec.model_id == self.config.model {
            spec.provider_id
                .clone()
                .or_else(|| self.config.provider.clone())
        } else {
            spec.provider_id.clone()
        };
        let model_changed = previous_model != current_model;
        let provider_changed = next_provider_id != self.config.provider;
        if spec.record_audit_entries && (model_changed || provider_changed) {
            self.journal
                .append_payload(EntryPayload::ModelChanged {
                    previous: previous_model.clone(),
                    current: current_model.clone(),
                    provider: next_provider_id.clone(),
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
                if spec.record_audit_entries {
                    self.journal
                        .append_payload(EntryPayload::PolicyModeChanged {
                            previous: prev_mode,
                            current: next_mode,
                        })
                        .await?;
                }
                policy_mode_change = Some((prev_mode, next_mode));
            }
            *self.policy.write().await = next_policy;
        }

        self.config.model.clone_from(&spec.model_id);
        self.config.provider = next_provider_id;
        self.config.budget = spec.budget;
        self.config.projection.model_override = Some(spec.model_id);
        self.config.projection.max_tokens = spec.max_tokens;
        self.config.projection.thinking = spec.thinking.clone();
        self.initial_thinking = spec.thinking.clone();
        *self.thinking.write().await = spec.thinking;
        self.config.projection.cache_ttl = spec.cache_ttl;
        self.config.max_turn_steps = spec.max_turn_steps.filter(|&n| n > 0);
        if let Some(max_turn_duration) = spec.max_turn_duration {
            self.config.max_turn_duration = max_turn_duration.filter(|d| !d.is_zero());
        }
        if let Some(retries) = spec.max_provider_retries {
            self.config.max_provider_retries = retries;
        }
        if let Some(continuations) = spec.max_token_continuations {
            self.config.max_token_continuations = continuations;
        }
        if let Some(nudges) = spec.max_todo_closure_nudges {
            self.config.max_todo_closure_nudges = nudges;
        }
        if let Some(warn) = spec.doom_loop_warn_threshold {
            self.config.doom_loop_warn_threshold = warn;
        }
        if let Some(brk) = spec.doom_loop_break_threshold {
            self.config.doom_loop_break_threshold = brk;
        }
        if let Some(warn) = spec.no_progress_warn_threshold {
            self.config.no_progress_warn_threshold = warn;
        }
        if let Some(brk) = spec.no_progress_break_threshold {
            self.config.no_progress_break_threshold = brk;
        }
        if let Some(max_err_steps) = spec.max_consecutive_error_steps {
            self.config.max_consecutive_error_steps = max_err_steps;
        }
        if let Some(synth) = spec.synthesize_on_max_steps {
            self.config.synthesize_on_max_steps = synth;
        }
        if let Some(v) = spec.restore_mode_on_fork {
            self.config.restore_mode_on_fork = v;
        }
        if let Some(v) = spec.restore_bypass_modes_on_fork {
            self.config.restore_bypass_modes_on_fork = v;
        }
        if let Some(v) = spec.read_only_locked {
            self.config.read_only_locked = v;
        }
        if let Some(v) = spec.lock_model_on_fork {
            self.config.lock_model_on_fork = v;
        }
        if let Some(v) = spec.lock_thinking_on_fork {
            self.config.lock_thinking_on_fork = v;
        }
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

        if model_changed && spec.record_audit_entries {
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
                    provider: self.config.provider.clone(),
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
        let (before_model, before_provider, before_policy_mode) = self
            .journal
            .with_state(|s| {
                (
                    s.model().map(str::to_owned),
                    s.provider().map(str::to_owned),
                    s.policy_mode(),
                )
            })
            .await;

        match self.journal.fork_to(from_entry_id).await {
            Ok(new_head_id) => {
                // 同步活跃分支的持久化思考/模型/Provider/策略元数据到内存态，但不额外发射变更事件以保持 Fork 单事件契约
                let (after_model, after_provider, after_thinking, after_policy_mode) = self
                    .journal
                    .with_state(|s| {
                        (
                            s.model().map(str::to_owned),
                            s.provider().map(str::to_owned),
                            s.thinking().cloned(),
                            s.policy_mode(),
                        )
                    })
                    .await;

                if !self.config.lock_thinking_on_fork && self.config.use_saved_thinking {
                    let next_thinking =
                        after_thinking.unwrap_or_else(|| self.initial_thinking.clone());
                    *self.thinking.write().await = next_thinking.clone();
                    self.config.projection.thinking = next_thinking;
                }

                if !self.config.lock_model_on_fork {
                    if after_model != before_model
                        && let Some(reverted_model) = after_model
                    {
                        self.config.model.clone_from(&reverted_model);
                        self.config.projection.model_override = Some(reverted_model);
                    }
                    if after_provider != before_provider {
                        self.config.provider = after_provider;
                    }
                }
                if !self.config.read_only_locked
                    && self.config.restore_mode_on_fork
                    && after_policy_mode != before_policy_mode
                {
                    let next_mode = after_policy_mode.unwrap_or(self.initial_policy_mode);
                    let allow_mode = match next_mode {
                        PolicyMode::BypassApprovals => {
                            self.config.restore_bypass_modes_on_fork && self.config.sandbox_enabled
                        }
                        PolicyMode::DangerouslyBypassAll => {
                            self.config.restore_bypass_modes_on_fork
                        }
                        _ => true,
                    };
                    if allow_mode {
                        self.policy.write().await.set_mode(next_mode);
                        self.policy_revision
                            .send_modify(|rev| *rev = rev.wrapping_add(1));
                    }
                }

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
