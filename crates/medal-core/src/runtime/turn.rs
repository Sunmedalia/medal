//! 单轮 Turn 推理执行器（`TurnRunner`）：模型流式调用、中断重试、护栏与渐进式溢出自恢复。

mod compaction;
mod finalize;
mod model_call;

#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use medal_protocol::{
    AgentEvent, ContentBlock, EntryId, EntryPayload, ErrorCode, StopReason, ThinkingConfig,
    TokenUsage, TurnId,
};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::context::TokenEstimator;
use crate::error::{CoreError, ProviderError};
use crate::pipeline::ToolPipeline;
use crate::ports::{CompactionStrategy, Hook, ModelProvider};

use super::actor::SessionActor;
use super::compaction_plan::map_error_code;
use super::config::RuntimeConfig;
use super::guardrails::{DoomLoopDetector, GuardrailVerdict};
use super::journal::SessionJournal;
use super::stream::ModelStepOutcome;
use finalize::{apply_step_reminders, push_nudge};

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
            user_intent: String::new(),
            recent_tools: Vec::new(),
            session_id: actor.journal.session_id,
            workspace_root: actor.config.workspace_root.clone(),
            is_subagent: actor.config.is_subagent,
            allow_user_questions: actor.config.allow_user_questions,
            sandbox_enabled: actor.config.sandbox_enabled,
            read_only_locked: actor.config.read_only_locked,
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
        mut self,
        turn_id: TurnId,
        initial_prompt: Vec<ContentBlock>,
    ) -> (TokenUsage, StopReason) {
        if self.pipeline.approvals.router.is_some() {
            self.pipeline.user_intent = initial_prompt
                .iter()
                .filter_map(|block| match block {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
        let session_id = self.journal.session_id;
        let span = tracing::info_span!("turn", session_id = %session_id, turn_id = %turn_id);

        async move {
            let _ = self
                .event_tx
                .send(AgentEvent::TurnStarted { turn_id })
                .await;

            let (total_usage, stop_reason) = self.run_loop(turn_id, initial_prompt).await;
            self.run_after_turn_hooks(turn_id, total_usage, stop_reason)
                .await;

            (total_usage, stop_reason)
        }
        .instrument(span)
        .await
    }

    #[allow(clippy::too_many_lines)]
    async fn run_loop(
        &mut self,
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

            if self.pipeline.approvals.router.is_some() {
                let recent = &mut self.pipeline.recent_tools;
                recent.extend(executed_calls.iter().map(|call| call.name.clone()));
                recent.drain(..recent.len().saturating_sub(8));
            }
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

    async fn append_steered_messages(
        &mut self,
        turn_id: TurnId,
        steered: Vec<Vec<ContentBlock>>,
    ) -> bool {
        for content in steered {
            if self.pipeline.approvals.router.is_some() {
                for block in &content {
                    if let ContentBlock::Text { text } = block {
                        self.pipeline.user_intent.push('\n');
                        self.pipeline.user_intent.push_str(text);
                    }
                }
            }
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
        let (prepared, mut compaction_usage) = self.prepare_step_request(turn_start).await?;

        let (outcome, overflow_usage) = self
            .invoke_with_overflow_recovery(
                turn_id,
                turn_start,
                step_cancel,
                can_continue_max_tokens,
                prepared,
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

    async fn persist_tool_outcomes(
        &self,
        turn_id: TurnId,
        outcomes: Vec<crate::pipeline::ToolCallOutcome>,
    ) -> Result<TokenUsage, CoreError> {
        let mut results = Vec::with_capacity(outcomes.len());
        let mut delegated_usage = TokenUsage::default();
        let mut todo_updates = Vec::new();

        for outcome in outcomes {
            for rec in outcome
                .approval_record
                .into_iter()
                .chain(outcome.extra_approval_records)
            {
                self.journal
                    .append_payload(EntryPayload::ApprovalRecorded {
                        turn_id: rec.turn_id,
                        call_id: rec.call_id,
                        tool_name: rec.tool_name,
                        decision: rec.decision,
                        review: rec.review,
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
