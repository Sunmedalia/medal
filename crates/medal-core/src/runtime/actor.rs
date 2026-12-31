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
use super::config::{RuntimeConfig, RuntimeDeps, SessionSnapshot};
use super::handle::{ActorMessage, LiveSetting, Reply};
use super::journal::SessionJournal;
use super::title::{extract_title_seed, spawn_auto_title_task};
use super::turn::TurnRunner;

mod reconfigure;
mod status;

enum ActiveTask {
    Turn(ActiveTurn),
    Compaction(ActiveCompaction),
}

enum CompletedTask {
    Turn(
        TurnId,
        Result<(TokenUsage, StopReason), tokio::task::JoinError>,
    ),
    Compaction(
        Result<Result<Option<SessionEntry>, CoreError>, tokio::task::JoinError>,
        Option<Reply<AgentEvent>>,
    ),
}

struct ActiveTurn {
    token: CancellationToken,
    turn_id: TurnId,
    handle: JoinHandle<(TokenUsage, StopReason)>,
}

struct ActiveCompaction {
    reply: Option<Reply<AgentEvent>>,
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
    pending_auto_rename: Option<String>,
    auto_title_triggered: bool,
    auto_title_cancel: Option<CancellationToken>,
    self_cmd_tx: mpsc::WeakSender<ActorMessage>,
    pub(super) hooks: Arc<Vec<Arc<dyn Hook>>>,
    pub(super) approvals: ApprovalBroker,
    pub(super) questions: UserQuestionBroker,
    pub(super) steer_queue: Arc<Mutex<VecDeque<Vec<ContentBlock>>>>,
    session_token: CancellationToken,
    pub(super) cmd_rx: mpsc::Receiver<ActorMessage>,
    pub(super) event_tx: mpsc::Sender<AgentEvent>,
    active_task: Option<ActiveTask>,
    cached_status: Option<status::CachedStatus>,
}

impl SessionActor {
    async fn set_reviewer(
        &mut self,
        router: Option<crate::approval::ApprovalRouter>,
    ) -> Result<(), CoreError> {
        if self.active_task.is_some() || self.config.is_subagent {
            return Err(CoreError::Config {
                message: "reviewers can only change between top-level turns".into(),
            });
        }
        let mut policy = self.policy.write().await;
        if router.is_some()
            && (!self.config.sandbox_enabled
                || !self.deps.sandbox.is_os_sandboxed()
                || matches!(
                    policy.mode(),
                    PolicyMode::Yolo | PolicyMode::BypassApprovals
                ))
        {
            return Err(CoreError::Config {
                message:
                    "delegated approval requires OS isolation and standard, auto-edit or plan mode"
                        .into(),
            });
        }
        policy.clear_session_approvals();
        self.approvals.router = router;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        journal: SessionJournal,
        initial_head: Option<EntryId>,
        config: RuntimeConfig,
        deps: RuntimeDeps,
        initial_thinking: ThinkingConfig,
        self_cmd_tx: mpsc::WeakSender<ActorMessage>,
        cmd_rx: mpsc::Receiver<ActorMessage>,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Self {
        let initial_anchor_after = if config.projection.system_prompt_override.is_some()
            || config.projection.system_prompt_suffix.is_some()
        {
            initial_head
        } else {
            None
        };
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
            pending_auto_rename: None,
            auto_title_triggered: false,
            auto_title_cancel: None,
            self_cmd_tx,
            hooks,
            approvals: ApprovalBroker::new(),
            questions: UserQuestionBroker::new(),
            steer_queue: Arc::new(Mutex::new(VecDeque::new())),
            session_token: CancellationToken::new(),
            cmd_rx,
            event_tx,
            active_task: None,
            cached_status: None,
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
                CompletedTask::Compaction((&mut comp.handle).await, comp.reply.take())
            }
            None => std::future::pending().await,
        }
    }

    #[allow(clippy::too_many_lines)]
    pub(super) async fn run(mut self) {
        let mut cancellation = None;
        let mut shutdown_reply = None;
        loop {
            tokio::select! {
                maybe_msg = self.cmd_rx.recv() => {
                    match maybe_msg {
                        Some(ActorMessage::Shutdown { reply }) => {
                            self.shutdown_active_task().await;
                            shutdown_reply = Some(reply);
                            break;
                        }
                        Some(ActorMessage::Command(Command::Shutdown)) | None => {
                            self.shutdown_active_task().await;
                            break;
                        }
                        Some(ActorMessage::Cancel(requested)) => {
                            if self.active_task.is_some() {
                                cancellation.get_or_insert(requested);
                            }
                            self.cancel_active_task(requested).await;
                        }
                        Some(ActorMessage::Command(cmd)) => {
                            self.handle_command(cmd).await;
                        }
                        Some(ActorMessage::Fork {target, reply}) => {
                            let _ = reply.send(self.handle_fork(target).await);
                        }
                        Some(ActorMessage::Rename {title, reply}) => {
                            let _ = reply.send(self.handle_rename_session(title).await);
                        }
                        Some(ActorMessage::AutoRename { title }) => {
                            self.handle_auto_rename(title).await;
                        }
                        Some(ActorMessage::SetReviewer {router, reply}) => {
                            let _ = reply.send(self.set_reviewer(router).await);
                        }
                        Some(ActorMessage::ClearApprovals {reply}) => {
                            let _ = reply.send(Ok(self.policy.write().await.clear_session_approvals()));
                        }
                        Some(ActorMessage::Compact {instructions, reply}) => {
                            if self.active_task.is_some() {
                                let _ = reply.send(Err(CoreError::Config {message: "cannot compact session while a task is active".into()}));
                            } else {
                                self.start_manual_compact(instructions, Some(reply));
                            }
                        }
                        Some(ActorMessage::ApplySetting { setting, reply }) => {
                            let _ = reply.send(self.apply_setting(setting).await);
                        }
                        Some(ActorMessage::SwitchModel { spec, reply }) => {
                            let res = self.handle_switch_model(*spec).await;
                            let _ = reply.send(res);
                        }
                        Some(ActorMessage::Reconfigure { spec, inline_events, reply }) => {
                            let res = self.handle_reconfigure(*spec, inline_events).await;
                            let _ = reply.send(res);
                        }
                        Some(ActorMessage::UpdateSystemPrompt {
                            system_prompt,
                            reply,
                        }) => {
                            let res = self.handle_update_system_prompt(system_prompt).await;
                            let _ = reply.send(res);
                        }
                        Some(ActorMessage::RewindPoints { reply }) => {
                            let _ = reply.send(self.journal.with_state(SessionState::rewind_points).await.map_err(CoreError::State));
                        }
                        Some(ActorMessage::ToolPolicy { reply }) => {
                            let _ = reply.send(Ok(self.tool_policy().await));
                        }
                        Some(ActorMessage::Status { reply }) => {
                            let _ = reply.send(self.build_status().await);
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
                        CompletedTask::Compaction(res, reply) => self.finish_compaction(res, reply).await,
                    }
                    if let Some(requested) = cancellation.take() {
                        tracing::debug!(
                            completion_us = requested.elapsed().as_micros(),
                            event_backlog = self.event_tx.max_capacity() - self.event_tx.capacity(),
                            "runtime task completed after cancel request"
                        );
                    }
                }
            }
        }
        // 在回复 shutdown 确认前先彻底释放 Actor 与 SessionJournal，保证会话写锁已归还。
        drop(self);
        if let Some(reply) = shutdown_reply {
            let _ = reply.send(());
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
        self.flush_deferred_config_entries(false).await;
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
        reply: Option<Reply<AgentEvent>>,
    ) {
        let outcome = match result {
            Ok(Ok(Some(SessionEntry {
                id,
                payload:
                    EntryPayload::CompactionCheckpoint {
                        covers_up_to,
                        estimated_tokens,
                        ..
                    },
                ..
            }))) => Ok(AgentEvent::ContextCompacted {
                checkpoint_id: id,
                covers_up_to,
                estimated_tokens,
            }),
            Ok(Ok(_)) => Err(CoreError::Config {
                message: "nothing to compact in active branch".into(),
            }),
            Ok(Err(err)) => Err(err),
            Err(err) => {
                let message = format!("compaction task panicked or aborted: {err}");
                if let Some(reply) = reply {
                    let _ = reply.send(Err(CoreError::Config { message }));
                } else {
                    self.emit_error(None, ErrorCode::Internal, message, true)
                        .await;
                }
                return;
            }
        };
        if let Some(reply) = reply {
            let _ = reply.send(outcome);
            return;
        }
        match outcome {
            Ok(event) => {
                let _ = self.event_tx.send(event).await;
            }
            Err(CoreError::Cancelled) => {
                self.emit_error(
                    None,
                    ErrorCode::Cancelled,
                    "compaction cancelled".into(),
                    true,
                )
                .await;
            }
            Err(CoreError::Config { message }) => self.emit_busy_error(&message).await,
            Err(err) => {
                self.emit_error(None, map_error_code(&err), err.to_string(), true)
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
            Command::Steer { content } => self.handle_steer(content).await,
            Command::SetPolicyMode { mode } => {
                self.publish_setting(LiveSetting::PolicyMode(mode)).await;
            }
            Command::SetThinking { thinking } => {
                self.publish_setting(LiveSetting::Thinking(thinking)).await;
            }
            Command::RenameSession { title } => match self.handle_rename_session(title).await {
                Ok(Some(title)) => {
                    let _ = self
                        .event_tx
                        .send(AgentEvent::SessionRenamed { title })
                        .await;
                }
                Ok(None) => {}
                Err(err) => {
                    self.emit_error(None, map_error_code(&err), err.to_string(), true)
                        .await;
                }
            },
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
                    self.start_manual_compact(instructions, None);
                }
            }
            Command::Fork { from_entry_id } => match self.handle_fork(from_entry_id).await {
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
                    self.emit_error(None, map_error_code(&err), err.to_string(), true)
                        .await;
                }
            },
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

    async fn cancel_active_task(&self, requested: std::time::Instant) {
        tracing::debug!(
            active = self.active_task.is_some(),
            dispatch_us = requested.elapsed().as_micros(),
            event_backlog = self.event_tx.max_capacity() - self.event_tx.capacity(),
            "runtime cancel dispatched"
        );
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

    async fn flush_deferred_config_entries(&mut self, non_blocking_events: bool) {
        if let Some((previous, current)) = self.pending_policy_mode.take()
            && previous != current
            && let Err(err) = self
                .journal
                .append_payload(EntryPayload::PolicyModeChanged { previous, current })
                .await
        {
            self.emit_error_mode(
                None,
                ErrorCode::Store,
                format!("failed to persist deferred policy mode change: {err}"),
                true,
                non_blocking_events,
            )
            .await;
        }
        if let Some(thinking) = self.pending_thinking.take()
            && let Err(err) = self
                .journal
                .append_payload(EntryPayload::ThinkingChanged { thinking })
                .await
        {
            self.emit_error_mode(
                None,
                ErrorCode::Store,
                format!("failed to persist deferred thinking config change: {err}"),
                true,
                non_blocking_events,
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
                    let evt = AgentEvent::SessionRenamed { title };
                    if non_blocking_events {
                        let _ = self.event_tx.try_send(evt);
                    } else {
                        let _ = self.event_tx.send(evt).await;
                    }
                }
                Err(err) => {
                    self.emit_error_mode(
                        None,
                        ErrorCode::Store,
                        format!("failed to persist deferred session title: {err}"),
                        true,
                        non_blocking_events,
                    )
                    .await;
                }
            }
        }
        // 回合结束后检查：若首轮未成功落盘任何 UserMessage（例如被 before_turn 钩子阻断），
        // 丢弃自动标题并复位 auto_title_triggered，以便下次真正首轮消息仍能生成标题。
        let (has_title, has_user_msg) = self
            .journal
            .with_state(|state| {
                (
                    state.title().is_some(),
                    state.rewind_points().is_ok_and(|pts| !pts.is_empty()),
                )
            })
            .await;
        if !has_user_msg {
            self.pending_auto_rename = None;
            if let Some(tok) = self.auto_title_cancel.take() {
                tok.cancel();
            }
            self.auto_title_triggered = false;
        } else if !has_title
            && let Some(title) = self.pending_auto_rename.take()
            && self
                .journal
                .append_payload(EntryPayload::SessionRenamed {
                    title: title.clone(),
                })
                .await
                .is_ok()
        {
            let evt = AgentEvent::SessionRenamed { title };
            if non_blocking_events {
                let _ = self.event_tx.try_send(evt);
            } else {
                let _ = self.event_tx.send(evt).await;
            }
        }
    }

    async fn publish_setting(&mut self, setting: LiveSetting) {
        match self.apply_setting(setting).await {
            Ok(event) => {
                let _ = self.event_tx.send(event).await;
            }
            Err(err) => {
                self.emit_error(None, map_error_code(&err), err.to_string(), true)
                    .await;
            }
        }
    }

    async fn apply_setting(&mut self, setting: LiveSetting) -> Result<AgentEvent, CoreError> {
        if matches!(self.active_task, Some(ActiveTask::Compaction(_))) {
            return Err(CoreError::Config {
                message: "cannot change settings while compaction is active".to_owned(),
            });
        }
        let defer = matches!(self.active_task, Some(ActiveTask::Turn(_)));
        let event = match setting {
            LiveSetting::PolicyMode(mode) => {
                if self.approvals.router.is_some()
                    && matches!(mode, PolicyMode::Yolo | PolicyMode::BypassApprovals)
                {
                    return Err(CoreError::Config {
                        message: "switch to /approver human before bypassing approvals".into(),
                    });
                }
                if self.config.read_only_locked && mode != PolicyMode::Plan {
                    return Err(CoreError::Config {
                        message: "cannot change mode under --sandbox read-only".to_owned(),
                    });
                }
                let previous = self.policy.read().await.mode();
                if defer {
                    match &mut self.pending_policy_mode {
                        Some((_, cur)) => *cur = mode,
                        None => self.pending_policy_mode = Some((previous, mode)),
                    }
                } else {
                    self.journal
                        .append_payload(EntryPayload::PolicyModeChanged {
                            previous,
                            current: mode,
                        })
                        .await?;
                }
                self.policy.write().await.set_mode(mode);
                self.policy_revision
                    .send_modify(|rev| *rev = rev.wrapping_add(1));
                AgentEvent::PolicyModeChanged {
                    previous,
                    current: mode,
                }
            }
            LiveSetting::Thinking(thinking) => {
                if defer {
                    self.pending_thinking = Some(thinking.clone());
                } else {
                    self.journal
                        .append_payload(EntryPayload::ThinkingChanged {
                            thinking: thinking.clone(),
                        })
                        .await?;
                }
                self.config.projection.thinking = thinking.clone();
                *self.thinking.write().await = thinking.clone();
                AgentEvent::ThinkingChanged { thinking }
            }
        };
        self.invalidate_usage_anchor().await;
        Ok(event)
    }

    async fn handle_rename_session(&mut self, title: String) -> Result<Option<String>, CoreError> {
        if matches!(self.active_task, Some(ActiveTask::Compaction(_))) {
            return Err(CoreError::Config {
                message: "cannot rename session while compaction is active".into(),
            });
        }
        let title = title.trim().to_owned();
        if title.is_empty() {
            return Err(CoreError::Config {
                message: "session title must not be empty".into(),
            });
        }
        // 用户显式手动重命名始终优先于任何在途或待落盘的 AI 自动标题
        self.pending_auto_rename = None;
        if let Some(tok) = self.auto_title_cancel.take() {
            tok.cancel();
        }
        self.auto_title_triggered = true;
        if matches!(self.active_task, Some(ActiveTask::Turn(_))) {
            // 不在 ToolUse 与 ToolResults 之间插入标题节点。
            self.pending_rename = Some(title);
            return Ok(None);
        }
        self.journal
            .append_payload(EntryPayload::SessionRenamed {
                title: title.clone(),
            })
            .await?;
        Ok(Some(title))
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

    async fn tool_policy(&self) -> crate::SessionToolPolicy {
        let tools = self.deps.registry.specs();
        let policy = self.policy.read().await;
        crate::SessionToolPolicy {
            session_id: self.journal.session_id,
            tools,
            policy_mode: policy.mode(),
            session_approved_tools: policy.session_approved_tools().clone(),
            session_approved_patterns: policy.session_approved_patterns().clone(),
        }
    }

    async fn build_snapshot(&self) -> Result<SessionSnapshot, CoreError> {
        let crate::SessionToolPolicy {
            policy_mode,
            session_approved_tools,
            session_approved_patterns,
            tools,
            ..
        } = self.tool_policy().await;
        let live_thinking = self.thinking.read().await.clone();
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

    fn start_manual_compact(
        &mut self,
        instructions: Option<String>,
        reply: Option<Reply<AgentEvent>>,
    ) {
        let token = self.session_token.child_token();
        let runner = TurnRunner::from_actor(self, token.clone());
        let handle = tokio::spawn(async move {
            runner
                .compact_active_branch(instructions, CompactionMode::Full, true, false)
                .await
        });
        self.active_task = Some(ActiveTask::Compaction(ActiveCompaction {
            reply,
            token,
            handle,
        }));
    }

    async fn handle_fork(&mut self, from_entry_id: EntryId) -> Result<EntryId, CoreError> {
        if self.active_task.is_some() {
            return Err(CoreError::Config {
                message: "cannot fork session while a task is active".into(),
            });
        }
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

        let new_head_id = self.journal.fork_to(from_entry_id).await?;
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
            let next_thinking = after_thinking.unwrap_or_else(|| self.initial_thinking.clone());
            *self.thinking.write().await = next_thinking.clone();
            self.config.projection.thinking = next_thinking;
        }

        if !self.config.lock_model_on_fork {
            let model_changed = after_model != before_model;
            if model_changed && let Some(reverted_model) = after_model {
                self.config.model.clone_from(&reverted_model);
                self.config.projection.model_override = Some(reverted_model);
            }
            // 旧日志可能始终缺少 provider。切换模型时必须清空上一模型的运行时值，
            // 交由应用按新模型重新解析。显式锁定时保留模型与 provider 整体。
            if model_changed || after_provider != before_provider {
                self.config.provider = after_provider;
            }
        }
        if !self.config.read_only_locked
            && self.config.restore_mode_on_fork
            && after_policy_mode != before_policy_mode
        {
            let next_mode = after_policy_mode.unwrap_or(self.initial_policy_mode);
            let allow_mode = match next_mode {
                PolicyMode::BypassApprovals | PolicyMode::Yolo
                    if self.approvals.router.is_some() =>
                {
                    false
                }
                PolicyMode::BypassApprovals => {
                    self.config.restore_bypass_modes_on_fork && self.config.sandbox_enabled
                }
                PolicyMode::Yolo => {
                    self.config.restore_bypass_modes_on_fork && !self.config.sandbox_locked_on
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
        // 分叉/回退后取消在途自动标题，避免已放弃轮次的旧标题延迟覆写到新分支；
        // 若回退后当前分支尚无任何用户消息，则允许下一轮首条消息重新生成 AI 标题。
        self.pending_auto_rename = None;
        if let Some(tok) = self.auto_title_cancel.take() {
            tok.cancel();
        }
        let has_user_msg_after_fork = self
            .journal
            .with_state(|s| s.rewind_points().is_ok_and(|pts| !pts.is_empty()))
            .await;
        if !has_user_msg_after_fork {
            self.auto_title_triggered = false;
        }
        Ok(new_head_id)
    }

    async fn handle_auto_rename(&mut self, title: String) {
        let title = title.trim().to_owned();
        if title.is_empty() || self.pending_rename.is_some() {
            return;
        }
        let (already_titled, has_user_msg) = self
            .journal
            .with_state(|state| {
                (
                    state.title().is_some(),
                    state.rewind_points().is_ok_and(|pts| !pts.is_empty()),
                )
            })
            .await;
        if already_titled {
            return;
        }
        if matches!(self.active_task, Some(ActiveTask::Turn(_))) {
            self.pending_auto_rename = Some(title);
            return;
        }
        if !has_user_msg || matches!(self.active_task, Some(ActiveTask::Compaction(_))) {
            return;
        }
        if self
            .journal
            .append_payload(EntryPayload::SessionRenamed {
                title: title.clone(),
            })
            .await
            .is_ok()
        {
            let _ = self
                .event_tx
                .send(AgentEvent::SessionRenamed { title })
                .await;
        }
    }

    async fn maybe_spawn_auto_title(&mut self, initial_prompt: &[ContentBlock]) {
        if !self.config.auto_title || self.auto_title_triggered || self.pending_rename.is_some() {
            return;
        }
        let should_generate = self
            .journal
            .with_state(|state| {
                state.title().is_none() && state.rewind_points().is_ok_and(|pts| pts.is_empty())
            })
            .await;
        if !should_generate {
            self.auto_title_triggered = true;
            return;
        }
        let Some(seed) = extract_title_seed(initial_prompt) else {
            return;
        };
        self.auto_title_triggered = true;
        let title_cancel = self.session_token.child_token();
        self.auto_title_cancel = Some(title_cancel.clone());
        spawn_auto_title_task(
            Arc::clone(&self.deps.provider),
            self.config.model.clone(),
            seed,
            self.self_cmd_tx.clone(),
            title_cancel,
        );
    }

    async fn start_turn(&mut self, initial_prompt: Vec<ContentBlock>) {
        self.steer_queue.lock().await.clear();
        self.maybe_spawn_auto_title(&initial_prompt).await;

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
                            self.emit_error_mode(
                                Some(turn.turn_id),
                                ErrorCode::Internal,
                                format!("turn task panicked or aborted: {err}"),
                                true,
                                true,
                            )
                            .await;
                            (TokenUsage::default(), StopReason::Failed)
                        }
                    };
                    self.flush_deferred_config_entries(true).await;
                    // 停机路径禁止阻塞在未排空的事件通道上，避免调用方持有 event_rx 等待 shutdown 时死锁。
                    let _ = self.event_tx.try_send(AgentEvent::TurnCompleted {
                        turn_id: turn.turn_id,
                        usage,
                        stop_reason,
                    });
                }
                ActiveTask::Compaction(mut comp) => {
                    comp.token.cancel();
                    let res = comp.handle.await;
                    if let Some(reply) = comp.reply.take() {
                        self.finish_compaction(res, Some(reply)).await;
                    }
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
        self.emit_error_mode(turn_id, code, message, recoverable, false)
            .await;
    }

    async fn emit_error_mode(
        &self,
        turn_id: Option<TurnId>,
        code: ErrorCode,
        message: String,
        recoverable: bool,
        non_blocking: bool,
    ) {
        let evt = AgentEvent::Error {
            turn_id,
            code,
            message,
            recoverable,
        };
        if non_blocking {
            let _ = self.event_tx.try_send(evt);
        } else {
            let _ = self.event_tx.send(evt).await;
        }
    }
}
