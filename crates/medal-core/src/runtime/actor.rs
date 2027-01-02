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

enum RuntimeChange {
    Live,
    Adapters,
    Provider,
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
    pub(super) runtime: watch::Sender<crate::RuntimeState>,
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

enum ActorExit {
    Stop,
    Shutdown(tokio::sync::oneshot::Sender<()>),
    Handoff(Reply<super::PreparedSession>, Box<super::PreparedSession>),
}

impl SessionActor {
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
        let (runtime, _) = watch::channel(crate::RuntimeState::new(
            journal.session_id,
            initial_policy_mode,
            config.projection.thinking.clone(),
        ));
        let policy = Arc::new(RwLock::new(deps.policy.clone()));
        let (policy_revision_tx, _policy_revision_rx) = watch::channel(0_u64);
        let thinking = Arc::new(RwLock::new(config.projection.thinking.clone()));
        let hooks = Arc::new(deps.hooks.clone());
        Self {
            runtime,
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

    async fn workspace_history(
        &mut self,
        reply: Reply<(crate::snapshots::ToolHistory, PolicyMode)>,
        reservation: Option<tokio::sync::oneshot::Receiver<super::handle::WorkspaceCommit>>,
    ) {
        if reservation.is_some() && self.active_task.is_some() {
            let _ = reply.send(Err(CoreError::Config {
                message: "cannot restore files while a task is active".into(),
            }));
            return;
        }
        let history = self
            .journal
            .with_state(|state| crate::snapshots::ToolHistory::project(state.active_entries()))
            .await;
        let mode = self.policy.read().await.mode();
        // Only writers reserve the idle actor. Dropping either end releases it on failure.
        if reply.send(Ok((history, mode))).is_ok()
            && let Some(finish) = reservation
            && let Ok(commit) = finish.await
        {
            let super::handle::WorkspaceCommit {
                target,
                reply,
                after_fork,
            } = commit;
            let res = self.handle_fork(target).await;
            if res.is_ok()
                && let Err(err) = tokio::task::spawn_blocking(after_fork).await
            {
                tracing::warn!(%err, "workspace rewind committed but cleanup failed");
            }
            let _ = reply.send(res);
        }
    }

    pub(super) async fn run(mut self) {
        let mut cancellation = None;
        let exit = loop {
            tokio::select! {
                maybe_msg = self.cmd_rx.recv() => {
                    if let Some(exit) = self.dispatch_message(maybe_msg, &mut cancellation).await {
                        break exit;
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
        };
        // 在回复 shutdown / handoff 确认前先彻底释放 Actor 与 SessionJournal，保证通道和资源已关闭。
        drop(self);
        match exit {
            ActorExit::Stop => {}
            ActorExit::Handoff(reply, prepared) => {
                let _ = reply.send(Ok(*prepared));
            }
            ActorExit::Shutdown(reply) => {
                let _ = reply.send(());
            }
        }
    }

    async fn dispatch_message(
        &mut self,
        maybe_msg: Option<ActorMessage>,
        cancellation: &mut Option<std::time::Instant>,
    ) -> Option<ActorExit> {
        let Some(msg) = maybe_msg else {
            self.shutdown_active_task().await;
            return Some(ActorExit::Stop);
        };
        match msg {
            ActorMessage::Handoff { revision, reply } => {
                if reply.is_closed() {
                    return None;
                }
                if self.active_task.is_some() {
                    let _ = reply.send(Err(CoreError::Config {
                        message: "cannot reload a busy session".into(),
                    }));
                    return None;
                }
                match self.journal.handoff(revision).await {
                    Ok(prepared) => {
                        self.shutdown_active_task().await;
                        return Some(ActorExit::Handoff(reply, Box::new(prepared)));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
            }
            ActorMessage::Shutdown { reply } => {
                self.shutdown_active_task().await;
                return Some(ActorExit::Shutdown(reply));
            }
            ActorMessage::Command(Command::Shutdown) => {
                self.shutdown_active_task().await;
                return Some(ActorExit::Stop);
            }
            ActorMessage::Cancel(requested) => {
                if self.active_task.is_some() {
                    cancellation.get_or_insert(requested);
                }
                self.cancel_active_task(requested).await;
            }
            ActorMessage::Command(cmd) => self.handle_command(cmd).await,
            other => self.dispatch_control(other).await,
        }
        None
    }

    fn admit<T>(
        &self,
        reply: Reply<T>,
        expected: Option<crate::RuntimeRevision>,
    ) -> Option<Reply<T>> {
        if reply.is_closed() {
            return None;
        }
        if let Some(revision) = expected
            && let Err(err) = revision.check(self.runtime.borrow().revision)
        {
            let _ = reply.send(Err(err));
            return None;
        }
        Some(reply)
    }

    async fn publish_runtime(&self, change: RuntimeChange, guard: Option<crate::RuntimeGuard>) {
        let mode = self.policy.read().await.mode();
        if let Some(activate) = guard.and_then(|guard| guard.activate) {
            activate();
        }
        self.runtime.send_modify(|state| {
            state.revision.generation += 1;
            if matches!(change, RuntimeChange::Provider) {
                state.provider_generation = state.revision.generation;
            }
            if !matches!(change, RuntimeChange::Live) {
                state.adapters = state.revision;
            }
            state.policy_mode = mode;
            state.thinking.clone_from(&self.config.projection.thinking);
        });
    }

    fn receipt<T>(&self, value: T) -> crate::RuntimeCommit<T> {
        crate::RuntimeCommit {
            revision: self.runtime.borrow().revision,
            value,
        }
    }

    async fn dispatch_control(&mut self, msg: ActorMessage) {
        match msg {
            ActorMessage::Fork { target, reply } => {
                let _ = reply.send(self.handle_fork(target).await);
            }
            ActorMessage::Rename { title, reply } => {
                let _ = reply.send(self.handle_rename_session(title).await);
            }
            ActorMessage::AutoRename { title } => self.handle_auto_rename(title).await,
            ActorMessage::SetReviewer {
                router,
                write,
                expected,
                reply,
            } => {
                if let Some(reply) = self.admit(reply, expected) {
                    let result = self.set_reviewer(router, write).await;
                    let _ = reply.send(result.map(|value| self.receipt(value)));
                }
            }
            ActorMessage::ClearApprovals { reply } => {
                let _ = reply.send(Ok(self.policy.write().await.clear_session_approvals()));
            }
            ActorMessage::Compact {
                instructions,
                reply,
            } => {
                if self.active_task.is_some() {
                    let _ = reply.send(Err(CoreError::Config {
                        message: "cannot compact session while a task is active".into(),
                    }));
                } else {
                    self.start_manual_compact(instructions, Some(reply));
                }
            }
            ActorMessage::ApplySetting {
                setting,
                write,
                expected,
                reply,
            } => {
                if let Some(reply) = self.admit(reply, expected) {
                    let result = self.apply_setting(setting, write).await;
                    let _ = reply.send(result.map(|value| self.receipt(value)));
                }
            }
            ActorMessage::SwitchModel { spec, reply } => {
                if !reply.is_closed() {
                    let _ = reply.send(self.handle_switch_model(*spec).await);
                }
            }
            ActorMessage::Reconfigure {
                spec,
                delivery,
                system_prompt,
                write,
                guard,
                reply,
            } => {
                if let Some(reply) = self.admit(reply, guard.as_ref().map(|guard| guard.expected)) {
                    let result = self
                        .handle_reconfigure(*spec, delivery, system_prompt, write, guard)
                        .await;
                    let _ = reply.send(result.map(|value| self.receipt(value)));
                }
            }
            ActorMessage::UpdateSystemPrompt {
                system_prompt,
                expected,
                reply,
            } => {
                if let Some(reply) = self.admit(reply, expected) {
                    let result = self.handle_update_system_prompt(system_prompt).await;
                    let _ = reply.send(result.map(|value| self.receipt(value)));
                }
            }
            query => self.dispatch_query(query).await,
        }
    }

    async fn dispatch_query(&mut self, msg: ActorMessage) {
        match msg {
            ActorMessage::RewindPoints { reply } => {
                let _ = reply.send(
                    self.journal
                        .with_state(SessionState::rewind_points)
                        .await
                        .map_err(CoreError::State),
                );
            }
            ActorMessage::BranchState { reply } => {
                let _ = reply.send(Ok(self.branch_state().await));
            }
            ActorMessage::RuntimeState { reply } => {
                let _ = reply.send(Ok(self.runtime.borrow().clone()));
            }
            ActorMessage::ToolPolicy { reply } => {
                let _ = reply.send(Ok(self.tool_policy().await));
            }
            ActorMessage::Status { reply } => {
                let _ = reply.send(self.build_status().await);
            }
            ActorMessage::Snapshot { reply } => {
                let _ = reply.send(self.build_snapshot().await);
            }
            ActorMessage::ToolHistory { reply, reservation } => {
                self.workspace_history(reply, reservation).await;
            }
            ActorMessage::ActiveBranch {
                require_idle,
                reply,
            } => {
                if require_idle && self.active_task.is_some() {
                    let _ = reply.send(Err(CoreError::Config {
                        message: "cannot read active branch while a task is active".into(),
                    }));
                    return;
                }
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
            ActorMessage::Handoff { .. }
            | ActorMessage::Shutdown { .. }
            | ActorMessage::Cancel(_)
            | ActorMessage::Command(_)
            | ActorMessage::Fork { .. }
            | ActorMessage::Rename { .. }
            | ActorMessage::AutoRename { .. }
            | ActorMessage::SetReviewer { .. }
            | ActorMessage::ClearApprovals { .. }
            | ActorMessage::Compact { .. }
            | ActorMessage::ApplySetting { .. }
            | ActorMessage::SwitchModel { .. }
            | ActorMessage::Reconfigure { .. }
            | ActorMessage::UpdateSystemPrompt { .. } => {}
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

mod branch;
mod lifecycle;
mod settings;
mod title;
