use super::{
    AgentEvent, Arc, CancellationToken, CoreError, Duration, EntryPayload, TokenUsage, TurnId,
    TurnRunner,
};
impl TurnRunner {
    pub(super) async fn run_tool_step(
        &mut self,
        turn_id: TurnId,
        started: tokio::time::Instant,
        step: super::CompletedStep,
        progress: &mut super::TurnProgress,
        detector: &mut super::DoomLoopDetector,
        total_usage: &mut TokenUsage,
    ) -> super::StepAction {
        use super::{ErrorCode, StepAction, StopReason, map_error_code};
        let remaining = self
            .config
            .max_turn_duration
            .map(|limit| limit.saturating_sub(started.elapsed()));
        let tool_cancel = self.cancel.child_token();
        let observed_calls: Vec<crate::runtime::guardrails::ObservedToolCall> = step
            .tool_calls
            .iter()
            .map(crate::runtime::guardrails::ObservedToolCall::from_call)
            .collect();
        let (outcomes, failure, timed_out) = self
            .execute_batches_bounded(
                turn_id,
                step.tool_calls,
                &step.malformed_inputs,
                &tool_cancel,
                remaining,
            )
            .await;
        if self.pipeline.approvals.router.is_some() {
            let recent = &mut self.pipeline.recent_tools;
            recent.extend(observed_calls.iter().map(|call| call.name.clone()));
            recent.drain(..recent.len().saturating_sub(8));
        }
        let verdict = detector.observe_prepared_step(&observed_calls, &outcomes);

        // Even an interrupted batch must close every ToolUse before a new user message.
        let delegated = match self.persist_tool_outcomes(turn_id, outcomes).await {
            Ok(usage) => usage,
            Err(err) => {
                self.emit_turn_error(turn_id, ErrorCode::Store, err.to_string())
                    .await;
                return StepAction::Stop(StopReason::Failed);
            }
        };
        total_usage.accumulate(&delegated);
        if timed_out && !self.cancel.is_cancelled() {
            return StepAction::TimeLimit;
        }
        if let Some(err) = failure {
            if matches!(err, CoreError::Cancelled) {
                return StepAction::Stop(StopReason::Cancelled);
            }
            self.emit_turn_error(turn_id, map_error_code(&err), err.to_string())
                .await;
            return StepAction::Stop(StopReason::Failed);
        }
        if self.cancel.is_cancelled() {
            return StepAction::Stop(StopReason::Cancelled);
        }
        let steered = self.drain_steer_messages().await;
        if !self.append_steered_messages(turn_id, steered).await {
            return StepAction::Stop(StopReason::Failed);
        }
        progress.after_tools(
            step.stop_reason,
            &step.dropped_truncated_tools,
            self.config.max_token_continuations,
            verdict,
        )
    }

    pub(super) async fn execute_batches_bounded(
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

    pub(super) async fn persist_tool_outcomes(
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
}
