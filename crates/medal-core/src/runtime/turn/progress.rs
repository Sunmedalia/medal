//! Per-turn budgets and continuation decisions.
use super::{
    COUNTDOWN_WARN_REMAINING_STEPS, CompletedStep, Duration, GuardrailVerdict,
    MAX_EMPTY_RECOVERIES, MAX_PAUSE_TURNS, MAX_TOTAL_EMPTY_RECOVERIES, RuntimeConfig, StepAction,
    StepPlan, StopReason, push_nudge,
};

#[derive(Default)]
pub(super) struct TurnProgress {
    step: usize,
    pause_turn_count: usize,
    token_continuations: usize,
    consecutive_empty_recoveries: usize,
    total_empty_recoveries: usize,
    todo_nudges: usize,
    pending_nudge: Option<String>,
}
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Continuation {
    Retry,
    Stop,
    CheckTodos,
}
impl TurnProgress {
    pub(super) fn plan(
        &mut self,
        config: &RuntimeConfig,
        elapsed: Duration,
    ) -> Result<StepPlan, &'static str> {
        let max_steps = config.effective_max_turn_steps();
        if max_steps.is_some_and(|limit| self.step >= limit) {
            return Err("Step budget exhausted.");
        }
        let remaining = config
            .max_turn_duration
            .map(|limit| limit.saturating_sub(elapsed));
        if remaining.is_some_and(|rem| rem.is_zero()) {
            return Err("Time budget exhausted.");
        }
        let countdown_reminder = max_steps.and_then(|limit| {
            let remaining = limit.saturating_sub(self.step);
            (remaining > 0 && remaining <= COUNTDOWN_WARN_REMAINING_STEPS).then(|| {
                format!(
                    "Step budget notice: {remaining} step(s) remaining in this turn. Complete verification and present your final response."
                )
            })
        });
        Ok(StepPlan {
            countdown: countdown_reminder,
            nudge: self.pending_nudge.take(),
            can_continue_max_tokens: self.token_continuations < config.max_token_continuations,
            can_recover_empty: self.consecutive_empty_recoveries < MAX_EMPTY_RECOVERIES
                && self.total_empty_recoveries < MAX_TOTAL_EMPTY_RECOVERIES,
            remaining,
        })
    }

    pub(super) fn advance(&mut self) {
        self.consecutive_empty_recoveries = 0;
        self.step = self.step.saturating_add(1);
    }

    pub(super) fn can_nudge_todos(&self, config: &RuntimeConfig) -> bool {
        self.todo_nudges < config.max_todo_closure_nudges
    }

    pub(super) fn nudge_todos(&mut self, reminder: &str) {
        self.todo_nudges = self.todo_nudges.saturating_add(1);
        self.step = self.step.saturating_add(1);
        push_nudge(&mut self.pending_nudge, reminder);
    }

    pub(super) fn after_tools(
        &mut self,
        stop: StopReason,
        dropped_tools: &[String],
        max_token_continuations: usize,
        verdict: GuardrailVerdict,
    ) -> StepAction {
        self.advance();
        if !dropped_tools.is_empty() {
            if stop == StopReason::MaxTokens {
                self.token_continuations = self.token_continuations.saturating_add(1);
                if self.token_continuations > max_token_continuations {
                    return StepAction::Truncated;
                }
            }
            let drop_note = format!(
                "Your previous response hit max_tokens and truncated the following incomplete tool call(s), which were dropped and NOT executed: {}. Review the completed tool results and retry those calls with smaller chunks if still needed.",
                dropped_tools.join(", ")
            );
            push_nudge(&mut self.pending_nudge, &drop_note);
        }

        match verdict {
            GuardrailVerdict::Continue => {}
            GuardrailVerdict::Warn(message) => push_nudge(&mut self.pending_nudge, &message),
            GuardrailVerdict::Break(diagnostic) => return StepAction::Guardrail(diagnostic),
        }
        StepAction::Continue
    }

    pub(super) fn after_response(
        &mut self,
        outcome: &CompletedStep,
        can_continue_max_tokens: bool,
        can_recover_empty: bool,
    ) -> Continuation {
        // 服务端多步暂停（如 Anthropic pause_turn）独立计数且不占用常规推理步数
        if outcome.stop_reason == StopReason::PauseTurn {
            self.pause_turn_count = self.pause_turn_count.saturating_add(1);
            if self.pause_turn_count <= MAX_PAUSE_TURNS {
                return Continuation::Retry;
            }
            return Continuation::Stop;
        }

        // MaxTokens 自动续写或引导拆分过大的工具调用参数
        if outcome.stop_reason == StopReason::MaxTokens {
            if can_continue_max_tokens {
                self.token_continuations = self.token_continuations.saturating_add(1);
                self.step = self.step.saturating_add(1);
                let nudge = if outcome.dropped_truncated_tools.is_empty() {
                    "Your previous response was cut off at max_tokens. Continue seamlessly from exactly where you stopped without repeating already-written content.".to_owned()
                } else {
                    format!(
                        "Your previous response hit max_tokens and truncated the following incomplete tool call(s), which were dropped and NOT executed: {}. Retry with smaller edit_file/multi_edit chunks or break the change into smaller steps.",
                        outcome.dropped_truncated_tools.join(", ")
                    )
                };
                push_nudge(&mut self.pending_nudge, &nudge);
                return Continuation::Retry;
            }
            return Continuation::Stop;
        }

        // 空回复或纯思考无正文回复：在未达恢复上限时跳过落盘并引导恢复；耗尽后已落盘兜底文本且继续检查 todo 收口
        if outcome.stop_reason == StopReason::EndTurn && !outcome.has_text {
            if can_recover_empty {
                self.consecutive_empty_recoveries =
                    self.consecutive_empty_recoveries.saturating_add(1);
                self.total_empty_recoveries = self.total_empty_recoveries.saturating_add(1);
                self.step = self.step.saturating_add(1);
                push_nudge(
                    &mut self.pending_nudge,
                    "Your previous response contained no visible text or tool calls. Provide a clear answer to the user or invoke the next tool needed to complete the task.",
                );
                return Continuation::Retry;
            }
        } else {
            self.consecutive_empty_recoveries = 0;
        }

        Continuation::CheckTodos
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pauses_preserve_step_budget_and_truncation_consumes_it() {
        let mut p = TurnProgress::default();
        let mut response = CompletedStep {
            has_text: false,
            tool_calls: vec![],
            malformed_inputs: std::collections::HashMap::default(),
            dropped_truncated_tools: vec![],
            usage: medal_protocol::TokenUsage::default(),
            stop_reason: StopReason::PauseTurn,
        };
        for _ in 0..MAX_PAUSE_TURNS {
            assert_eq!(p.after_response(&response, true, true), Continuation::Retry);
        }
        assert_eq!(p.after_response(&response, true, true), Continuation::Stop);
        assert_eq!(p.step, 0);
        response.stop_reason = StopReason::MaxTokens;
        assert_eq!(p.after_response(&response, true, true), Continuation::Retry);
        assert_eq!(p.step, 1);
        assert_eq!(p.after_response(&response, false, true), Continuation::Stop);
        assert_eq!(p.step, 1);
    }

    #[test]
    fn budget_checks_preserve_nudges_and_observe_step_before_time_limits() {
        let config = RuntimeConfig {
            max_turn_steps: Some(1),
            max_turn_duration: Some(Duration::from_secs(1)),
            ..RuntimeConfig::default()
        };
        let mut progress = TurnProgress::default();
        progress.nudge_todos("finish task");
        assert_eq!(
            progress.plan(&config, Duration::from_secs(1)).err(),
            Some("Step budget exhausted.")
        );
        let unlimited = RuntimeConfig {
            max_turn_steps: Some(0),
            ..config
        };
        assert_eq!(
            progress.plan(&unlimited, Duration::from_secs(1)).err(),
            Some("Time budget exhausted.")
        );
        let plan = progress.plan(&unlimited, Duration::ZERO).unwrap();
        assert_eq!(plan.nudge.as_deref(), Some("finish task"));
        assert!(plan.countdown.is_none());
        assert!(
            progress
                .plan(&unlimited, Duration::ZERO)
                .unwrap()
                .nudge
                .is_none()
        );
    }

    #[test]
    fn incomplete_tools_share_the_continuation_limit_and_keep_guardrail_warnings() {
        let mut progress = TurnProgress::default();
        let dropped = ["edit_file".to_owned()];
        let action = progress.after_tools(
            StopReason::MaxTokens,
            &dropped,
            1,
            GuardrailVerdict::Warn("change approach".into()),
        );
        assert!(matches!(action, StepAction::Continue));
        let nudge = progress.pending_nudge.as_deref().unwrap();
        assert!(nudge.contains("edit_file") && nudge.contains("change approach"));
        let action = progress.after_tools(
            StopReason::MaxTokens,
            &dropped,
            1,
            GuardrailVerdict::Break("loop".into()),
        );
        assert!(matches!(action, StepAction::Truncated));
        assert_eq!(progress.step, 2);
    }
}
