//! One bounded model step. Persist the assistant blocks once and keep only the
//! information required for tool dispatch or a continuation decision.
use super::{
    AgentEvent, CancellationToken, ContentBlock, Continuation, CoreError, Duration, EntryId,
    EntryPayload, StepAction, StopReason, TokenUsage, TurnId, TurnProgress, TurnRunner,
    apply_step_reminders,
};
use medal_protocol::ToolCall;

pub(super) struct StepPlan {
    pub(super) countdown: Option<String>,
    pub(super) nudge: Option<String>,
    pub(super) can_continue_max_tokens: bool,
    pub(super) can_recover_empty: bool,
    pub(super) remaining: Option<Duration>,
}

pub(super) struct CompletedStep {
    pub(super) usage: TokenUsage,
    pub(super) stop_reason: StopReason,
    pub(super) has_text: bool,
    pub(super) tool_calls: Vec<ToolCall>,
    pub(super) malformed_inputs: crate::pipeline::MalformedInputMap,
    pub(super) dropped_truncated_tools: Vec<String>,
}

pub(super) enum StepExecution {
    Completed(Result<CompletedStep, CoreError>),
    TimedOut,
}

impl TurnRunner {
    pub(super) async fn run_single_step_bounded(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
        plan: &StepPlan,
    ) -> StepExecution {
        let step_cancel = self.cancel.child_token();
        let fut = self.run_single_step(turn_id, turn_start, plan, &step_cancel);
        let Some(timeout) = plan.remaining else {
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

    async fn run_single_step(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
        plan: &StepPlan,
        step_cancel: &CancellationToken,
    ) -> Result<CompletedStep, CoreError> {
        let (prepared, mut compaction_usage) = self.prepare_step_request(turn_start).await?;

        let (outcome, overflow_usage) = self
            .invoke_with_overflow_recovery(
                turn_id,
                turn_start,
                step_cancel,
                plan.can_continue_max_tokens,
                prepared,
                |req| {
                    apply_step_reminders(req, plan.countdown.as_deref(), plan.nudge.as_deref());
                },
            )
            .await?;
        compaction_usage.accumulate(&overflow_usage);

        let has_text = outcome.has_non_empty_text();
        let empty = outcome.tool_calls.is_empty() && !has_text;
        let retry_empty = empty
            && match outcome.stop_reason {
                StopReason::EndTurn => plan.can_recover_empty,
                StopReason::MaxTokens => plan.can_continue_max_tokens,
                _ => false,
            };
        if !retry_empty {
            let mut content = outcome.assistant_blocks;
            if empty && outcome.stop_reason == StopReason::EndTurn {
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

        compaction_usage.accumulate(&outcome.usage);
        Ok(CompletedStep {
            usage: compaction_usage,
            stop_reason: outcome.stop_reason,
            has_text,
            tool_calls: outcome.tool_calls,
            malformed_inputs: outcome.malformed_inputs,
            dropped_truncated_tools: outcome.dropped_truncated_tools,
        })
    }

    pub(super) async fn finish_response(
        &mut self,
        turn_id: TurnId,
        step: CompletedStep,
        plan: &StepPlan,
        progress: &mut TurnProgress,
    ) -> StepAction {
        let steered = self.drain_steer_messages().await;
        if !steered.is_empty() {
            if !self.append_steered_messages(turn_id, steered).await {
                return StepAction::Stop(StopReason::Failed);
            }
            progress.advance();
            return StepAction::Continue;
        }
        match progress.after_response(&step, plan.can_continue_max_tokens, plan.can_recover_empty) {
            Continuation::Retry => return StepAction::Continue,
            Continuation::Stop => return StepAction::Stop(step.stop_reason),
            Continuation::CheckTodos => {}
        }
        if step.stop_reason == StopReason::EndTurn
            && progress.can_nudge_todos(&self.config)
            && let Some(reminder) = self.build_unfinished_todo_nudge().await
        {
            progress.nudge_todos(&reminder);
            return StepAction::Continue;
        }
        StepAction::Stop(step.stop_reason)
    }
}
