//! 单轮 Turn 推理执行器（`TurnRunner`）：模型流式调用、中断重试、护栏与渐进式溢出自恢复。

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use medal_protocol::{
    AgentEvent, ContentBlock, EntryId, EntryPayload, ErrorCode, Message, Role, SessionEntry,
    StopReason, ThinkingConfig, TodoStatus, TokenUsage, TurnId,
};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::compaction::DeterministicCompactor;
use crate::context::{
    ContextProjector, TokenEstimator, plan_emergency_tail_prune, plan_micro_compaction,
    project_messages_slice, resolve_effective_system_prompt,
};
use crate::error::{CoreError, ProviderError};
use crate::pipeline::ToolPipeline;
use crate::ports::{
    CompactionCachePrefix, CompactionRequest, CompactionStrategy, Hook, ModelProvider,
    ModelRequest, ModelStreamEvent, TurnHookAction,
};
use crate::retry::RetryBackoff;

use super::actor::SessionActor;
use super::compaction_plan::{
    CompactionMode, MIN_KEEP_RECENT_TOOL_STEPS, checkpoint_usage, effective_projection_for_mode,
    map_error_code, plan_compaction,
};
use super::config::RuntimeConfig;
use super::guardrails::{DoomLoopDetector, GuardrailVerdict};
use super::journal::SessionJournal;
use super::stream::{ModelStepOutcome, StreamAccumulator};

const MAX_PAUSE_TURNS: usize = 5;
const MAX_EMPTY_RECOVERIES: usize = 2;
const MAX_TOTAL_EMPTY_RECOVERIES: usize = 4;
const COUNTDOWN_WARN_REMAINING_STEPS: usize = 3;

// =============================================================================
// 3. 单轮 Turn 推理与工具调度循环（TurnRunner）
// =============================================================================

pub(super) struct TurnRunner {
    pub(super) config: RuntimeConfig,
    pub(super) provider: Arc<dyn ModelProvider>,
    pub(super) compactor: Arc<dyn CompactionStrategy>,
    pub(super) estimator: Arc<dyn TokenEstimator>,
    pub(super) journal: SessionJournal,
    pipeline: ToolPipeline,
    thinking: Arc<RwLock<ThinkingConfig>>,
    usage_anchor_after: Arc<RwLock<Option<EntryId>>>,
    pub(super) hooks: Arc<Vec<Arc<dyn Hook>>>,
    pub(super) steer_queue: Arc<Mutex<VecDeque<Vec<ContentBlock>>>>,
    pub(super) event_tx: mpsc::Sender<AgentEvent>,
    pub(super) cancel: CancellationToken,
}

impl TurnRunner {
    pub(super) fn from_actor(actor: &SessionActor, cancel: CancellationToken) -> Self {
        let pipeline = ToolPipeline {
            session_id: actor.journal.session_id,
            workspace_root: actor.config.workspace_root.clone(),
            is_subagent: actor.config.is_subagent,
            allow_user_questions: actor.config.allow_user_questions,
            sandbox_enabled: actor.config.sandbox_enabled,
            default_tool_timeout: actor.config.default_tool_timeout,
            truncation: actor.config.truncation.clone(),
            max_batch_inline_bytes: actor.config.max_batch_inline_bytes,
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

    pub(super) async fn execute(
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

    #[allow(clippy::too_many_lines)]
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

        let max_steps = self.config.effective_max_turn_steps();
        let turn_started_at = tokio::time::Instant::now();
        let mut step: usize = 0;
        let mut pause_turn_count: usize = 0;
        let mut token_continuations: usize = 0;
        let mut consecutive_empty_recoveries: usize = 0;
        let mut total_empty_recoveries: usize = 0;
        let mut todo_nudges: usize = 0;
        let mut pending_nudge: Option<String> = None;
        let mut doom_detector = DoomLoopDetector::new(
            self.config.doom_loop_warn_threshold,
            self.config.doom_loop_break_threshold,
            self.config.no_progress_warn_threshold,
            self.config.no_progress_break_threshold,
            self.config.max_consecutive_error_steps,
        );

        loop {
            if self.cancel.is_cancelled() {
                return (total_usage, StopReason::Cancelled);
            }

            if let Some(limit) = max_steps
                && step >= limit
            {
                return self
                    .finish_with_budget_exhausted(
                        turn_id,
                        turn_start,
                        total_usage,
                        "Step budget exhausted.",
                    )
                    .await;
            }

            let remaining_duration = self
                .config
                .max_turn_duration
                .map(|limit| limit.saturating_sub(turn_started_at.elapsed()));
            if remaining_duration.is_some_and(|rem| rem.is_zero()) {
                return self
                    .finish_with_budget_exhausted(
                        turn_id,
                        turn_start,
                        total_usage,
                        "Time budget exhausted.",
                    )
                    .await;
            }

            let countdown_reminder = max_steps.and_then(|limit| {
                let remaining = limit.saturating_sub(step);
                (remaining > 0 && remaining <= COUNTDOWN_WARN_REMAINING_STEPS).then(|| {
                    format!(
                        "Step budget notice: {remaining} step(s) remaining in this turn. Complete verification and present your final response."
                    )
                })
            });
            let step_nudge = pending_nudge.take();
            let can_continue_max_tokens = token_continuations < self.config.max_token_continuations;
            let can_recover_empty = consecutive_empty_recoveries < MAX_EMPTY_RECOVERIES
                && total_empty_recoveries < MAX_TOTAL_EMPTY_RECOVERIES;

            let step_cancel = self.cancel.child_token();
            let step_result = self
                .run_single_step_bounded(
                    turn_id,
                    turn_start,
                    countdown_reminder.as_deref(),
                    step_nudge.as_deref(),
                    can_continue_max_tokens,
                    can_recover_empty,
                    &step_cancel,
                    remaining_duration,
                )
                .await;

            let (outcome, compaction_usage) = match step_result {
                StepExecution::Completed(Ok(res)) => res,
                StepExecution::TimedOut => {
                    let _ = self
                        .event_tx
                        .send(AgentEvent::ModelStepReset {
                            turn_id,
                            reason: "turn duration limit reached mid-stream".to_owned(),
                        })
                        .await;
                    return self
                        .finish_with_budget_exhausted(
                            turn_id,
                            turn_start,
                            total_usage,
                            "Time budget exhausted.",
                        )
                        .await;
                }
                StepExecution::Completed(Err(
                    CoreError::Cancelled | CoreError::Provider(ProviderError::Cancelled),
                )) => {
                    return (total_usage, StopReason::Cancelled);
                }
                StepExecution::Completed(Err(err)) => {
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
                    consecutive_empty_recoveries = 0;
                    step = step.saturating_add(1);
                    continue;
                }

                // 服务端多步暂停（如 Anthropic pause_turn）独立计数且不占用常规推理步数
                if outcome.stop_reason == StopReason::PauseTurn {
                    pause_turn_count = pause_turn_count.saturating_add(1);
                    if pause_turn_count <= MAX_PAUSE_TURNS {
                        continue;
                    }
                    return (total_usage, StopReason::PauseTurn);
                }

                // MaxTokens 自动续写或引导拆分过大的工具调用参数
                if outcome.stop_reason == StopReason::MaxTokens {
                    if can_continue_max_tokens {
                        token_continuations = token_continuations.saturating_add(1);
                        step = step.saturating_add(1);
                        let nudge = if outcome.dropped_truncated_tools.is_empty() {
                            "Your previous response was cut off at max_tokens. Continue seamlessly from exactly where you stopped without repeating already-written content.".to_owned()
                        } else {
                            format!(
                                "Your previous response hit max_tokens and truncated the following incomplete tool call(s), which were dropped and NOT executed: {}. Retry with smaller edit_file/multi_edit chunks or break the change into smaller steps.",
                                outcome.dropped_truncated_tools.join(", ")
                            )
                        };
                        push_nudge(&mut pending_nudge, &nudge);
                        continue;
                    }
                    return (total_usage, StopReason::MaxTokens);
                }

                // 空回复或纯思考无正文回复：在未达恢复上限时跳过落盘并引导恢复；耗尽后已落盘兜底文本且继续检查 todo 收口
                if outcome.stop_reason == StopReason::EndTurn && !outcome.has_non_empty_text() {
                    if can_recover_empty {
                        consecutive_empty_recoveries =
                            consecutive_empty_recoveries.saturating_add(1);
                        total_empty_recoveries = total_empty_recoveries.saturating_add(1);
                        step = step.saturating_add(1);
                        push_nudge(
                            &mut pending_nudge,
                            "Your previous response contained no visible text or tool calls. Provide a clear answer to the user or invoke the next tool needed to complete the task.",
                        );
                        continue;
                    }
                } else {
                    consecutive_empty_recoveries = 0;
                }

                // 有界 Todo 收口提醒：若活跃任务清单仍有 Pending / InProgress 项，提醒模型完成验证或显式更新状态
                if outcome.stop_reason == StopReason::EndTurn
                    && todo_nudges < self.config.max_todo_closure_nudges
                    && let Some(todo_reminder) = self.build_unfinished_todo_nudge().await
                {
                    todo_nudges = todo_nudges.saturating_add(1);
                    step = step.saturating_add(1);
                    push_nudge(&mut pending_nudge, &todo_reminder);
                    continue;
                }

                return (total_usage, outcome.stop_reason);
            }

            consecutive_empty_recoveries = 0;
            let outcome_stop_reason = outcome.stop_reason;
            let executed_calls = outcome.tool_calls;
            let dropped_tools = outcome.dropped_truncated_tools;

            // 执行工具批次（并发只读 + 串行写屏障），同时遵守剩余墙钟时长上限
            let remaining_for_tools = self
                .config
                .max_turn_duration
                .map(|limit| limit.saturating_sub(turn_started_at.elapsed()));
            let tool_cancel = self.cancel.child_token();
            let (outcomes, failure, timed_out_in_tools) = self
                .execute_batches_bounded(
                    turn_id,
                    executed_calls.clone(),
                    &outcome.malformed_inputs,
                    &tool_cancel,
                    remaining_for_tools,
                )
                .await;

            let guardrail_verdict = doom_detector.observe_step(&executed_calls, &outcomes);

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

            if timed_out_in_tools && !self.cancel.is_cancelled() {
                return self
                    .finish_with_budget_exhausted(
                        turn_id,
                        turn_start,
                        total_usage,
                        "Time budget exhausted.",
                    )
                    .await;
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

            step = step.saturating_add(1);

            if !dropped_tools.is_empty() {
                if outcome_stop_reason == StopReason::MaxTokens {
                    token_continuations = token_continuations.saturating_add(1);
                    if token_continuations > self.config.max_token_continuations {
                        return self
                            .finish_with_synthesis(
                                turn_id,
                                turn_start,
                                total_usage,
                                "Max-tokens tool-call truncation limit exhausted.",
                                StopReason::MaxTokens,
                            )
                            .await;
                    }
                }
                let drop_note = format!(
                    "Your previous response hit max_tokens and truncated the following incomplete tool call(s), which were dropped and NOT executed: {}. Review the completed tool results and retry those calls with smaller chunks if still needed.",
                    dropped_tools.join(", ")
                );
                push_nudge(&mut pending_nudge, &drop_note);
            }

            match guardrail_verdict {
                GuardrailVerdict::Continue => {}
                GuardrailVerdict::Warn(warn_msg) => {
                    push_nudge(&mut pending_nudge, &warn_msg);
                }
                GuardrailVerdict::Break(diagnostic) => {
                    let _ = self
                        .emit_and_persist_notice(turn_id, &diagnostic, StopReason::EndTurn)
                        .await;
                    return (total_usage, StopReason::EndTurn);
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments, reason = "internal bounded step runner")]
    async fn run_single_step_bounded(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
        countdown_reminder: Option<&str>,
        step_nudge: Option<&str>,
        can_continue_max_tokens: bool,
        allow_skip_empty: bool,
        step_cancel: &CancellationToken,
        remaining_duration: Option<Duration>,
    ) -> StepExecution {
        let fut = self.run_single_step(
            turn_id,
            turn_start,
            countdown_reminder,
            step_nudge,
            can_continue_max_tokens,
            allow_skip_empty,
            step_cancel,
        );
        let Some(timeout) = remaining_duration else {
            return StepExecution::Completed(fut.await);
        };
        tokio::select! {
            res = fut => StepExecution::Completed(res),
            () = tokio::time::sleep(timeout) => {
                step_cancel.cancel();
                StepExecution::TimedOut
            }
        }
    }

    async fn execute_batches_bounded(
        &self,
        turn_id: TurnId,
        calls: Vec<medal_protocol::ToolCall>,
        malformed_inputs: &crate::pipeline::MalformedInputMap,
        tool_cancel: &CancellationToken,
        remaining_duration: Option<Duration>,
    ) -> (
        Vec<crate::pipeline::ToolCallOutcome>,
        Option<CoreError>,
        bool,
    ) {
        let Some(timeout) = remaining_duration else {
            let (outcomes, failure) = self
                .pipeline
                .execute_batches(turn_id, calls, malformed_inputs, tool_cancel.clone())
                .await;
            return (outcomes, failure, false);
        };

        // 剩余预算已归零时在同步路径立即取消令牌，杜绝定时器任务调度竞态放行越期写入工具
        if timeout.is_zero() {
            tool_cancel.cancel();
            let (outcomes, failure) = self
                .pipeline
                .execute_batches(turn_id, calls, malformed_inputs, tool_cancel.clone())
                .await;
            return (outcomes, failure, true);
        }

        let timed_out = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let timer_flag = Arc::clone(&timed_out);
        let timer_cancel = tool_cancel.clone();
        let timer_task = tokio::spawn(async move {
            tokio::time::sleep(timeout).await;
            timer_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            timer_cancel.cancel();
        });

        let (outcomes, failure) = self
            .pipeline
            .execute_batches(turn_id, calls, malformed_inputs, tool_cancel.clone())
            .await;
        timer_task.abort();
        let did_timeout = timed_out.load(std::sync::atomic::Ordering::SeqCst);
        (outcomes, failure, did_timeout)
    }

    async fn finish_with_budget_exhausted(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
        total_usage: TokenUsage,
        reason: &str,
    ) -> (TokenUsage, StopReason) {
        self.finish_with_synthesis(
            turn_id,
            turn_start,
            total_usage,
            reason,
            StopReason::MaxSteps,
        )
        .await
    }

    async fn finish_with_synthesis(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
        mut total_usage: TokenUsage,
        reason: &str,
        final_stop_reason: StopReason,
    ) -> (TokenUsage, StopReason) {
        if self.config.synthesize_on_max_steps && !self.cancel.is_cancelled() {
            let synth_usage = self
                .run_max_steps_synthesis(turn_id, turn_start, reason, final_stop_reason)
                .await;
            total_usage.accumulate(&synth_usage);
        }
        (total_usage, final_stop_reason)
    }

    async fn run_max_steps_synthesis(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
        reason: &str,
        final_stop_reason: StopReason,
    ) -> TokenUsage {
        let synthesis_prompt = format!(
            "[System notice: {reason} Do not call any tools. Synthesize everything you observed into a concise, concrete final report citing file paths, findings, and any remaining gaps.]"
        );

        let synthesis_cancel = self.cancel.child_token();
        let synth_fut = self.invoke_with_overflow_recovery(
            turn_id,
            turn_start,
            &synthesis_cancel,
            false,
            |req| {
                // 保留既有 tools 规格以维持 Prompt Cache 前缀稳定并兼容 Anthropic 对历史 tool_use 的校验；
                // 若末尾已是 User 消息（如 ToolResults）则合并为同一条 User 消息避免连续 User 角色冲突。
                match req.messages.last_mut() {
                    Some(last) if last.role == Role::User => {
                        last.content
                            .push(ContentBlock::text(synthesis_prompt.clone()));
                    }
                    _ => {
                        req.messages
                            .push(Message::user_text(synthesis_prompt.clone()));
                    }
                }
            },
        );
        let result = if self.config.max_turn_duration.is_some() {
            if let Ok(res) = tokio::time::timeout(Duration::from_secs(30), synth_fut).await {
                res
            } else {
                synthesis_cancel.cancel();
                Err(CoreError::Provider(ProviderError::Transient {
                    status: None,
                    message: "synthesis step timed out".to_owned(),
                }))
            }
        } else {
            synth_fut.await
        };

        match result {
            Ok((outcome, compaction_usage)) => {
                let mut total = compaction_usage;
                total.accumulate(&outcome.usage);
                // 总结步不执行任何后续工具调用：过滤潜在的 ToolUse 块以防 DAG 出现悬空调用。
                let safe_blocks: Vec<ContentBlock> = outcome
                    .assistant_blocks
                    .into_iter()
                    .filter(|b| !matches!(b, ContentBlock::ToolUse { .. }))
                    .collect();
                let has_text = safe_blocks.iter().any(|b| match b {
                    ContentBlock::Text { text } => !text.trim().is_empty(),
                    _ => false,
                });
                if has_text {
                    let _ = self
                        .journal
                        .append_payload(EntryPayload::AssistantMessage {
                            turn_id,
                            content: safe_blocks,
                            usage: outcome.usage,
                            stop_reason: final_stop_reason,
                        })
                        .await;
                } else {
                    let fallback = format!(
                        "[Turn stopped: {reason} Final synthesis produced no summary text; review the tool outputs above.]"
                    );
                    let _ = self
                        .emit_and_persist_notice(turn_id, &fallback, final_stop_reason)
                        .await;
                }
                total
            }
            Err(err) => {
                tracing::warn!(error = %err, "max-steps synthesis step failed; emitting fallback summary");
                let fallback = format!(
                    "[Turn stopped: {reason} Final synthesis could not complete ({err}); review the partial progress above.]"
                );
                let _ = self
                    .emit_and_persist_notice(turn_id, &fallback, final_stop_reason)
                    .await;
                TokenUsage::default()
            }
        }
    }

    async fn emit_and_persist_notice(
        &self,
        turn_id: TurnId,
        text: &str,
        stop_reason: StopReason,
    ) -> Result<(), CoreError> {
        let _ = self
            .event_tx
            .send(AgentEvent::ModelTextDelta {
                turn_id,
                delta: text.to_owned(),
            })
            .await;
        self.journal
            .append_payload(EntryPayload::AssistantMessage {
                turn_id,
                content: vec![ContentBlock::text(text)],
                usage: TokenUsage::default(),
                stop_reason,
            })
            .await?;
        Ok(())
    }

    async fn build_unfinished_todo_nudge(&self) -> Option<String> {
        let todos = self.journal.with_state(|s| s.todos().to_vec()).await;
        let unfinished: Vec<_> = todos
            .into_iter()
            .filter(|item| matches!(item.status, TodoStatus::Pending | TodoStatus::InProgress))
            .collect();
        if unfinished.is_empty() {
            return None;
        }
        let mut msg = String::from("You still have unfinished items in your todo list:\n");
        for item in &unfinished {
            let status = match item.status {
                TodoStatus::Pending => "pending",
                TodoStatus::InProgress => "in_progress",
                TodoStatus::Completed => "completed",
                TodoStatus::Cancelled => "cancelled",
            };
            let _ = writeln!(msg, "- [{status}] ({}) {}", item.id, item.content);
        }
        msg.push_str(
            "Complete and verify these items before concluding, or explicitly update their status via todo_write (completed/cancelled) if they are already done or blocked.",
        );
        Some(msg)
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
    #[expect(clippy::too_many_arguments, reason = "internal step execution")]
    async fn run_single_step(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
        countdown_reminder: Option<&str>,
        step_nudge: Option<&str>,
        can_continue_max_tokens: bool,
        allow_skip_empty: bool,
        step_cancel: &CancellationToken,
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

        let (outcome, overflow_usage) = self
            .invoke_with_overflow_recovery(
                turn_id,
                turn_start,
                step_cancel,
                can_continue_max_tokens,
                |req| {
                    apply_step_reminders(req, countdown_reminder, step_nudge);
                },
            )
            .await?;
        compaction_usage.accumulate(&overflow_usage);

        // 仅在仍允许空回复恢复时跳过空/纯思考 EndTurn 落盘；恢复次数耗尽时必须落盘有效文本，
        // 避免会话 DAG 丢失本轮助手节点或绕过后续 Todo 收口检查。
        let is_empty_end_turn = outcome.tool_calls.is_empty()
            && outcome.stop_reason == StopReason::EndTurn
            && !outcome.has_non_empty_text();
        let skip_empty_end_turn = allow_skip_empty && is_empty_end_turn;
        let skip_empty_continuation = outcome.tool_calls.is_empty()
            && outcome.stop_reason == StopReason::MaxTokens
            && !outcome.has_non_empty_text()
            && can_continue_max_tokens;

        if !skip_empty_end_turn && !skip_empty_continuation {
            let mut content = outcome.assistant_blocks.clone();
            if is_empty_end_turn {
                let notice = "[Model returned an empty response]";
                let _ = self
                    .event_tx
                    .send(AgentEvent::ModelTextDelta {
                        turn_id,
                        delta: notice.to_owned(),
                    })
                    .await;
                content.push(ContentBlock::text(notice));
            }
            self.journal
                .append_payload(EntryPayload::AssistantMessage {
                    turn_id,
                    content,
                    usage: outcome.usage,
                    stop_reason: outcome.stop_reason,
                })
                .await?;
        }

        Ok((outcome, compaction_usage))
    }

    async fn invoke_projected_once<F>(
        &self,
        turn_id: TurnId,
        step_cancel: &CancellationToken,
        can_continue_max_tokens: bool,
        decorate_request: &mut F,
    ) -> Result<ModelStepOutcome, CoreError>
    where
        F: FnMut(&mut ModelRequest),
    {
        let mut projected = self.project_current().await?;
        decorate_request(&mut projected.request);
        self.run_before_model_hooks(turn_id, &projected.request)
            .await?;
        self.invoke_model_with_retry(
            turn_id,
            projected.request,
            can_continue_max_tokens,
            step_cancel,
        )
        .await
    }

    async fn invoke_with_overflow_recovery<F>(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
        step_cancel: &CancellationToken,
        can_continue_max_tokens: bool,
        mut decorate_request: F,
    ) -> Result<(ModelStepOutcome, TokenUsage), CoreError>
    where
        F: FnMut(&mut ModelRequest),
    {
        let mut compaction_usage = TokenUsage::default();
        match self
            .invoke_projected_once(
                turn_id,
                step_cancel,
                can_continue_max_tokens,
                &mut decorate_request,
            )
            .await
        {
            Ok(out) => return Ok((out, compaction_usage)),
            Err(CoreError::Provider(ProviderError::ContextOverflow { .. })) => {}
            Err(err) => return Err(err),
        }

        // 阶段 1：优先压缩触发本步之前的历史并保留最新用户输入/工具结果（OverflowPreserveTail）
        if let Some(cp) = self
            .compact_active_branch(
                None,
                CompactionMode::OverflowPreserveTail(turn_start),
                false,
                true,
            )
            .await?
        {
            compaction_usage.accumulate(&checkpoint_usage(&cp));
            self.emit_compacted_event(&cp).await;

            match self
                .invoke_projected_once(
                    turn_id,
                    step_cancel,
                    can_continue_max_tokens,
                    &mut decorate_request,
                )
                .await
            {
                Ok(out) => return Ok((out, compaction_usage)),
                Err(CoreError::Provider(ProviderError::ContextOverflow { .. })) => {}
                Err(err) => return Err(err),
            }
        }

        // 阶段 2：在回退全量压缩前，尝试折叠最新一批超大 ToolResults，保住本轮用户目标与 spill_path
        if let Some(pruned_entry) = self.try_emergency_tail_prune().await? {
            self.emit_pruned_event(&pruned_entry).await;
            match self
                .invoke_projected_once(
                    turn_id,
                    step_cancel,
                    can_continue_max_tokens,
                    &mut decorate_request,
                )
                .await
            {
                Ok(out) => return Ok((out, compaction_usage)),
                Err(CoreError::Provider(ProviderError::ContextOverflow { .. })) => {}
                Err(err) => return Err(err),
            }
        }

        // 阶段 3：仍溢出且存在未压缩尾部时，兜底执行全量压缩（Full）
        if let Some(cp) = self
            .compact_active_branch(None, CompactionMode::Full, false, true)
            .await?
        {
            compaction_usage.accumulate(&checkpoint_usage(&cp));
            self.emit_compacted_event(&cp).await;
            let out = self
                .invoke_projected_once(
                    turn_id,
                    step_cancel,
                    can_continue_max_tokens,
                    &mut decorate_request,
                )
                .await?;
            return Ok((out, compaction_usage));
        }

        Err(CoreError::Provider(ProviderError::ContextOverflow {
            prompt_tokens: None,
            limit: None,
            message: "context remained over limit after compaction".to_owned(),
        }))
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
        can_continue_max_tokens: bool,
        step_cancel: &CancellationToken,
    ) -> Result<ModelStepOutcome, CoreError> {
        let backoff = RetryBackoff {
            max_retries: self.config.max_provider_retries,
            base_delay: self.config.retry_base_delay,
            max_delay: self.config.max_retry_delay,
        };
        let mut attempt: u32 = 0;

        loop {
            if step_cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }

            let stream_res = tokio::select! {
                () = step_cancel.cancelled() => return Err(CoreError::Cancelled),
                res = self.provider.stream(request.clone()) => res,
            };

            let stream = match stream_res {
                Ok(s) => s,
                Err(err) if err.is_retryable() && attempt < self.config.max_provider_retries => {
                    let delay = backoff.delay_for(attempt, err.retry_after());
                    tracing::warn!(
                        %turn_id,
                        attempt = attempt + 1,
                        max_attempts = self.config.max_provider_retries,
                        delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                        error = %err,
                        "retrying provider stream creation after retryable error"
                    );
                    RetryBackoff::sleep_duration(step_cancel, delay).await?;
                    attempt = attempt.saturating_add(1);
                    continue;
                }
                Err(err) => return Err(CoreError::Provider(err)),
            };

            match self
                .consume_model_stream(turn_id, stream, can_continue_max_tokens, step_cancel)
                .await
            {
                Ok(outcome) => return Ok(outcome),
                Err((CoreError::Provider(err), emitted_any_delta))
                    if err.is_retryable() && attempt < self.config.max_provider_retries =>
                {
                    let delay = backoff.delay_for(attempt, err.retry_after());
                    let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
                    let next_attempt = attempt.saturating_add(1);
                    tracing::warn!(
                        %turn_id,
                        attempt = next_attempt,
                        max_attempts = self.config.max_provider_retries,
                        emitted_any_delta,
                        delay_ms,
                        error = %err,
                        "retrying provider step after mid-stream retryable error"
                    );
                    // 若已向外发射过增量片段，必须在退避重试前发射 StepRetry 通知前端丢弃未落盘缓冲
                    if emitted_any_delta {
                        let _ = self
                            .event_tx
                            .send(AgentEvent::StepRetry {
                                turn_id,
                                attempt: next_attempt,
                                max_attempts: self.config.max_provider_retries,
                                reason: err.to_string(),
                                delay_ms,
                            })
                            .await;
                    }
                    RetryBackoff::sleep_duration(step_cancel, delay).await?;
                    attempt = next_attempt;
                }
                Err((err, _)) => return Err(err),
            }
        }
    }

    async fn consume_model_stream(
        &self,
        turn_id: TurnId,
        mut stream: crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
        can_continue_max_tokens: bool,
        step_cancel: &CancellationToken,
    ) -> Result<ModelStepOutcome, (CoreError, bool)> {
        let mut acc = StreamAccumulator::default();

        loop {
            tokio::select! {
                () = step_cancel.cancelled() => return Err((CoreError::Cancelled, acc.emitted_any_delta)),
                maybe_item = stream.next() => {
                    match maybe_item {
                        None => return Err((CoreError::Provider(ProviderError::StreamInterrupted {
                            message: "stream ended before Done".to_owned(),
                        }), acc.emitted_any_delta)),
                        Some(Err(err)) => return Err((CoreError::Provider(err), acc.emitted_any_delta)),
                        Some(Ok(ModelStreamEvent::Done { stop_reason })) => {
                            if !acc.tool_map.is_empty() {
                                if stop_reason == StopReason::MaxTokens {
                                    // 输出触及 max_tokens 截断：丢弃未闭合或 JSON 不完整的工具调用，
                                    // 通知观测面移除对应占位，并保留完整文本/思考与已完整闭合的工具调用。
                                    let dropped_pairs = acc.drop_incomplete_tool_calls();
                                    let mut dropped_tools = Vec::with_capacity(dropped_pairs.len());
                                    for (call_id, label) in dropped_pairs {
                                        let _ = self
                                            .event_tx
                                            .send(AgentEvent::ModelToolCallDropped {
                                                turn_id,
                                                call_id,
                                            })
                                            .await;
                                        dropped_tools.push(label);
                                    }
                                    if !dropped_tools.is_empty() {
                                        tracing::warn!(
                                            dropped = ?dropped_tools,
                                            remaining = acc.tool_map.len(),
                                            "dropped truncated tool call(s) on StopReason::MaxTokens"
                                        );
                                        if acc.tool_map.is_empty()
                                            && acc.text_buf.trim().is_empty()
                                            && !can_continue_max_tokens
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
                                    return Ok(acc.finalize(StopReason::MaxTokens, dropped_tools));
                                }

                                let all_complete_valid = acc.all_tool_calls_complete_and_valid();
                                if matches!(
                                    stop_reason,
                                    StopReason::EndTurn | StopReason::StopSequence
                                ) && all_complete_valid
                                {
                                    // 兼容部分网关随完整 tool call 返回 finish_reason: "stop" 的行为
                                    return Ok(acc.finalize(StopReason::ToolUse, Vec::new()));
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
                            return Ok(acc.finalize(stop_reason, Vec::new()));
                        }
                        Some(Ok(evt)) => {
                            let stalled = (self.event_tx.capacity() == 0).then(std::time::Instant::now);
                            acc.apply_event(turn_id, evt, &self.event_tx).await;
                            if let Some(start) = stalled {
                                tracing::debug!(
                                    capacity = self.event_tx.max_capacity(),
                                    elapsed_us = start.elapsed().as_micros(),
                                    "stream event processed with full queue"
                                );
                            }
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

    async fn try_emergency_tail_prune(&self) -> Result<Option<SessionEntry>, CoreError> {
        let Some(plan) = self.journal.with_state(plan_emergency_tail_prune).await? else {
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

    pub(super) async fn compact_active_branch(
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
            self.build_compaction_cache_prefix(
                &plan.entries_to_compact,
                plan.prune_up_to,
                &plan.pre_checkpoint_todos,
            )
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
        pre_checkpoint_todos: &[medal_protocol::TodoItem],
    ) -> Option<CompactionCachePrefix> {
        let messages = project_messages_slice(entries, prune_up_to, pre_checkpoint_todos);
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

enum StepExecution {
    Completed(Result<(ModelStepOutcome, TokenUsage), CoreError>),
    TimedOut,
}

fn push_nudge(slot: &mut Option<String>, addition: &str) {
    let trimmed = addition.trim();
    if trimmed.is_empty() {
        return;
    }
    match slot {
        Some(existing) => {
            existing.push_str("\n\n");
            existing.push_str(trimmed);
        }
        None => *slot = Some(trimmed.to_owned()),
    }
}

fn apply_step_reminders(
    request: &mut ModelRequest,
    countdown_reminder: Option<&str>,
    step_nudge: Option<&str>,
) {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(c) = countdown_reminder.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(c);
    }
    if let Some(n) = step_nudge.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(n);
    }
    if parts.is_empty() {
        return;
    }
    let body = parts.join("\n\n");
    let block = ContentBlock::text(format!("<system_reminder>\n{body}\n</system_reminder>"));
    match request.messages.last_mut() {
        Some(last) if last.role == Role::User => {
            last.content.push(block);
        }
        Some(last) if last.role == Role::Tool => {
            request.messages.push(Message::new(Role::User, vec![block]));
        }
        Some(_) if step_nudge.is_some() => {
            // 续写、空回复恢复与未完成 Todo 收口提醒紧跟在 AssistantMessage 后，必须以独立 User 提醒消息触发续跑
            request.messages.push(Message::new(Role::User, vec![block]));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use medal_protocol::{
        CapabilityKind, ConcurrencySafety, SessionId, ToolCall, ToolCallId, ToolSpec,
    };
    use serde_json::{Value, json};
    use tokio::sync::watch;

    use super::*;
    use crate::context::HeuristicTokenEstimator;
    use crate::error::{SandboxError, StoreError, ToolError};
    use crate::pipeline::{ApprovalBroker, MalformedInputMap};
    use crate::policy::PolicyEngine;
    use crate::ports::{
        CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProviderCapabilities,
        SessionStore, Tool, ToolContext, ToolOutput, UserQuestionBroker,
    };
    use crate::state::SessionState;
    use crate::tool::ToolRegistry;

    struct NoopStore;
    #[async_trait]
    impl SessionStore for NoopStore {
        async fn append(&self, _: &SessionId, _: &SessionEntry) -> Result<(), StoreError> {
            Ok(())
        }
        async fn load_entries(&self, id: &SessionId) -> Result<Vec<SessionEntry>, StoreError> {
            Err(StoreError::SessionNotFound(*id))
        }
        async fn list_sessions(&self) -> Result<Vec<medal_protocol::SessionMeta>, StoreError> {
            Ok(Vec::new())
        }
    }

    struct NoopSandbox;
    #[async_trait]
    impl ExecutionSandbox for NoopSandbox {
        fn validate_path(
            &self,
            path: &std::path::Path,
            _: PathAccess,
        ) -> Result<PathBuf, SandboxError> {
            Ok(path.to_path_buf())
        }
        async fn exec(
            &self,
            _: CommandSpec,
            _: CancellationToken,
        ) -> Result<CommandOutput, SandboxError> {
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
            })
        }
    }

    struct DummyProvider;
    #[async_trait]
    impl ModelProvider for DummyProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::default()
        }
        async fn stream(
            &self,
            _: ModelRequest,
        ) -> Result<
            crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
            ProviderError,
        > {
            Ok(Box::pin(futures::stream::empty()))
        }
    }

    struct MutCounterTool(Arc<AtomicUsize>);
    #[async_trait]
    impl Tool for MutCounterTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "mut_counter".to_owned(),
                description: "counts executions".to_owned(),
                input_schema: json!({}),
                concurrency: ConcurrencySafety::MutatingSerial,
                capability: CapabilityKind::FsWrite,
            }
        }
        async fn execute(&self, _: ToolContext, _: Value) -> Result<ToolOutput, ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ToolOutput::text("ran"))
        }
    }

    #[tokio::test]
    async fn execute_batches_bounded_short_circuits_synchronously_on_zero_duration() {
        let executed = Arc::new(AtomicUsize::new(0));
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(MutCounterTool(Arc::clone(&executed))))
            .unwrap();
        let (event_tx, _event_rx) = mpsc::channel(16);
        let (rev_tx, _rev_rx) = watch::channel(0_u64);
        let sid = SessionId::new();
        let runner = TurnRunner {
            config: RuntimeConfig::default(),
            provider: Arc::new(DummyProvider),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
            journal: SessionJournal::new(SessionState::new(sid), Arc::new(NoopStore)),
            pipeline: ToolPipeline {
                session_id: sid,
                workspace_root: PathBuf::from("/tmp"),
                is_subagent: false,
                allow_user_questions: false,
                sandbox_enabled: true,
                default_tool_timeout: Duration::from_secs(5),
                truncation: crate::truncation::TruncationConfig::default(),
                max_batch_inline_bytes: 96 * 1024,
                registry: Arc::new(reg),
                sandbox: Arc::new(NoopSandbox),
                policy: Arc::new(RwLock::new(
                    PolicyEngine::safe_defaults()
                        .with_mode(medal_protocol::PolicyMode::BypassApprovals),
                )),
                policy_revision: Arc::new(rev_tx),
                hooks: Arc::new(Vec::new()),
                approvals: ApprovalBroker::new(),
                questions: UserQuestionBroker::new(),
                event_tx: event_tx.clone(),
            },
            thinking: Arc::new(RwLock::new(ThinkingConfig::default())),
            usage_anchor_after: Arc::new(RwLock::new(None)),
            hooks: Arc::new(Vec::new()),
            steer_queue: Arc::new(Mutex::new(VecDeque::new())),
            event_tx,
            cancel: CancellationToken::new(),
        };

        let tool_cancel = CancellationToken::new();
        let calls = vec![ToolCall {
            id: ToolCallId::new("c_zero").unwrap(),
            name: "mut_counter".to_owned(),
            input: json!({}),
        }];
        let (outcomes, failure, timed_out) = runner
            .execute_batches_bounded(
                TurnId::new(),
                calls,
                &MalformedInputMap::new(),
                &tool_cancel,
                Some(Duration::ZERO),
            )
            .await;

        assert!(timed_out);
        assert!(tool_cancel.is_cancelled());
        assert!(matches!(failure, Some(CoreError::Cancelled)));
        assert_eq!(outcomes.len(), 1);
        assert_eq!(
            executed.load(Ordering::SeqCst),
            0,
            "Duration::ZERO must cancel synchronously before any tool executes"
        );
    }
}
