//! Per-turn 任务收敛安全护栏（Doom-Loop 重复失败检测与连续错误步熔断器）。
//!
//! # 设计定位
//! 取代僵硬的固定步数天花板：对真正推进任务的数百步长链路绝不误伤，
//! 仅在模型陷入“相同工具 + 相同入参 + 相同错误”死循环或连续多步全部工具报错时，
//! 先发策略变更提醒（warn），仍无改观时再干净熔断（break）。

use std::collections::VecDeque;

use medal_protocol::{ContentBlock, ToolCall, ToolOutputBlock};
use serde_json::Value;

use crate::pipeline::ToolCallOutcome;

const MIN_SLIDING_WINDOW: usize = 12;
const ERROR_PREFIX_MAX_CHARS: usize = 120;

/// 单步工具执行完后的护栏裁决。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GuardrailVerdict {
    /// 正常推进下一推理步。
    Continue,
    /// 检测到潜在死循环，向下一推理步注入策略切换 `<system_reminder>`。
    Warn(String),
    /// 命中硬熔断条件，携带面向用户的清晰诊断文本干净终止本轮。
    Break(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CallSignature {
    tool_name: String,
    canonical_args: String,
    is_error: bool,
    error_prefix: String,
}

/// 跟踪单个 Turn 内工具调用历史与连续错误步的纯状态检测器。
#[derive(Debug, Clone)]
pub(super) struct DoomLoopDetector {
    warn_threshold: usize,
    break_threshold: usize,
    max_consecutive_error_steps: usize,
    window_cap: usize,
    window: VecDeque<CallSignature>,
    consecutive_error_steps: usize,
}

impl DoomLoopDetector {
    pub(super) fn new(
        warn_threshold: usize,
        break_threshold: usize,
        max_consecutive_error_steps: usize,
    ) -> Self {
        let window_cap = break_threshold
            .saturating_mul(2)
            .max(warn_threshold.saturating_mul(2))
            .max(MIN_SLIDING_WINDOW);
        Self {
            warn_threshold,
            break_threshold,
            max_consecutive_error_steps,
            window_cap,
            window: VecDeque::with_capacity(window_cap),
            consecutive_error_steps: 0,
        }
    }

    /// 吸收单步已执行的工具调用与其结果，更新滑窗与连续错误步计数并返回护栏裁决。
    pub(super) fn observe_step(
        &mut self,
        calls: &[ToolCall],
        outcomes: &[ToolCallOutcome],
    ) -> GuardrailVerdict {
        if calls.is_empty() || outcomes.is_empty() {
            return GuardrailVerdict::Continue;
        }

        let mut all_errored = true;
        let mut step_failing_sigs: Vec<CallSignature> = Vec::new();

        for (call, outcome) in calls.iter().zip(outcomes.iter()) {
            let (is_error, error_prefix) = extract_tool_result_summary(&outcome.result_block);
            if !is_error {
                all_errored = false;
            }
            let sig = CallSignature {
                tool_name: call.name.clone(),
                canonical_args: canonical_json(&call.input),
                is_error,
                error_prefix,
            };
            if self.window.len() >= self.window_cap {
                self.window.pop_front();
            }
            if sig.is_error {
                step_failing_sigs.push(sig.clone());
            }
            self.window.push_back(sig);
        }

        if all_errored {
            self.consecutive_error_steps = self.consecutive_error_steps.saturating_add(1);
        } else {
            self.consecutive_error_steps = 0;
        }

        let mut worst_repeat: Option<(usize, &CallSignature)> = None;
        for sig in &step_failing_sigs {
            let count = self.window.iter().filter(|entry| *entry == sig).count();
            if worst_repeat.is_none_or(|(best, _)| count > best) {
                worst_repeat = Some((count, sig));
            }
        }

        if self.break_threshold > 0
            && let Some((count, sig)) = worst_repeat
            && count >= self.break_threshold
        {
            return GuardrailVerdict::Break(format!(
                "Stopped turn to prevent an infinite retry loop: tool '{}' failed {} times with identical arguments and error ({}). Please inspect the failure or adjust the instructions.",
                sig.tool_name, count, sig.error_prefix
            ));
        }

        if self.max_consecutive_error_steps > 0
            && self.consecutive_error_steps >= self.max_consecutive_error_steps
        {
            return GuardrailVerdict::Break(format!(
                "Stopped turn after {} consecutive tool steps failed with no successful steps in between. Please review the tool errors above before continuing.",
                self.consecutive_error_steps
            ));
        }

        if self.warn_threshold > 0
            && let Some((count, sig)) = worst_repeat
            && count >= self.warn_threshold
        {
            return GuardrailVerdict::Warn(format!(
                "Loop warning: tool '{}' has now failed {} times with identical arguments and error ({}). Do NOT repeat the exact same call again — diagnose the root cause, switch strategy, or explain the blocker clearly to the user.",
                sig.tool_name, count, sig.error_prefix
            ));
        }

        GuardrailVerdict::Continue
    }
}

fn extract_tool_result_summary(block: &ContentBlock) -> (bool, String) {
    let ContentBlock::ToolResult {
        content, is_error, ..
    } = block
    else {
        return (false, String::new());
    };
    if !*is_error {
        return (false, String::new());
    }
    let mut text_buf = String::new();
    for item in content {
        if let ToolOutputBlock::Text { text } = item {
            if !text_buf.is_empty() {
                text_buf.push(' ');
            }
            text_buf.push_str(text);
        }
    }
    let prefix = medal_protocol::collapse_whitespace_preview(&text_buf, ERROR_PREFIX_MAX_CHARS);
    (
        true,
        if prefix.is_empty() {
            "tool error".to_owned()
        } else {
            prefix
        },
    )
}

fn canonical_json(value: &Value) -> String {
    let normalized = sort_json_keys(value);
    serde_json::to_string(&normalized).unwrap_or_default()
}

fn sort_json_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            let mut sorted = serde_json::Map::with_capacity(entries.len());
            for (k, v) in entries {
                sorted.insert(k.clone(), sort_json_keys(v));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_keys).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use medal_protocol::{TokenUsage, ToolCallId};
    use serde_json::json;

    use super::*;

    fn mk_call(id: &str, name: &str, input: Value) -> ToolCall {
        ToolCall {
            id: ToolCallId::new(id).unwrap(),
            name: name.to_owned(),
            input,
        }
    }

    fn mk_outcome(id: &str, text: &str, is_error: bool) -> ToolCallOutcome {
        let cid = ToolCallId::new(id).unwrap();
        ToolCallOutcome {
            call_id: cid.clone(),
            result_block: ContentBlock::tool_result_text(cid, text, is_error),
            approval_record: None,
            delegated_usage: TokenUsage::default(),
            todo_update: None,
        }
    }

    #[test]
    fn warns_at_3_and_breaks_at_5_on_identical_failing_calls() {
        let mut detector = DoomLoopDetector::new(3, 5, 8);
        for i in 1..=5 {
            // 交替字段顺序验证规范化 JSON 去重
            let args = if i % 2 == 0 {
                json!({"b": 2, "a": 1})
            } else {
                json!({"a": 1, "b": 2})
            };
            let call = mk_call(&format!("c{i}"), "edit_file", args);
            let out = mk_outcome(&format!("c{i}"), "old_text not found in file", true);
            let verdict = detector.observe_step(&[call], &[out]);
            match i {
                1 | 2 => assert_eq!(verdict, GuardrailVerdict::Continue),
                3 | 4 => assert!(
                    matches!(verdict, GuardrailVerdict::Warn(ref msg) if msg.contains("edit_file")),
                    "step {i}: {verdict:?}"
                ),
                5 => assert!(
                    matches!(verdict, GuardrailVerdict::Break(ref msg) if msg.contains("5 times")),
                    "step {i}: {verdict:?}"
                ),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn consecutive_error_streak_breaks_at_threshold_and_resets_on_success() {
        let mut detector = DoomLoopDetector::new(3, 5, 4);

        // 3 次不同错误步，不触发 doom-loop 也不触发 4 步熔断
        for i in 1..=3 {
            let call = mk_call(&format!("e{i}"), "shell_exec", json!({"cmd": i}));
            let out = mk_outcome(&format!("e{i}"), &format!("err {i}"), true);
            assert_eq!(
                detector.observe_step(&[call], &[out]),
                GuardrailVerdict::Continue
            );
        }

        // 1 次成功步清零连续错误计数
        let ok_call = mk_call("ok", "read_file", json!({"path": "lib.rs"}));
        let ok_out = mk_outcome("ok", "fn main() {}", false);
        assert_eq!(
            detector.observe_step(&[ok_call], &[ok_out]),
            GuardrailVerdict::Continue
        );

        // 再次连续 4 次失败才触发熔断
        for i in 1..=4 {
            let call = mk_call(&format!("f{i}"), "shell_exec", json!({"cmd": 100 + i}));
            let out = mk_outcome(&format!("f{i}"), &format!("fail {i}"), true);
            let verdict = detector.observe_step(&[call], &[out]);
            if i < 4 {
                assert_eq!(verdict, GuardrailVerdict::Continue);
            } else {
                assert!(matches!(
                    verdict,
                    GuardrailVerdict::Break(ref msg) if msg.contains("4 consecutive tool steps")
                ));
            }
        }
    }

    #[test]
    fn successful_repeated_calls_never_trigger_doom_loop() {
        let mut detector = DoomLoopDetector::new(3, 5, 8);
        for i in 1..=10 {
            let call = mk_call(&format!("s{i}"), "read_file", json!({"path": "status.txt"}));
            let out = mk_outcome(&format!("s{i}"), "running", false);
            assert_eq!(
                detector.observe_step(&[call], &[out]),
                GuardrailVerdict::Continue
            );
        }
    }
}
