//! Per-turn counters and decisions for model steps without executable tools.
use super::{MAX_PAUSE_TURNS, ModelStepOutcome, StopReason, push_nudge};

#[derive(Default)]
pub(super) struct TurnProgress {
    pub(super) step: usize,
    pub(super) pause_turn_count: usize,
    pub(super) token_continuations: usize,
    pub(super) consecutive_empty_recoveries: usize,
    pub(super) total_empty_recoveries: usize,
    pub(super) todo_nudges: usize,

    pub(super) pending_nudge: Option<String>,
}
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Continuation {
    Retry,
    Stop,
    CheckTodos,
}
impl TurnProgress {
    pub(super) fn after_response(
        &mut self,
        outcome: &ModelStepOutcome,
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
        if outcome.stop_reason == StopReason::EndTurn && !outcome.has_non_empty_text() {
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
        let mut response = ModelStepOutcome {
            assistant_blocks: vec![],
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
}
