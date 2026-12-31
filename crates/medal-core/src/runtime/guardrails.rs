//! Per-turn 任务收敛安全护栏（Doom-Loop 重复失败检测、无进展成功重复检测与滚动错误步熔断器）。
//!
//! # 设计定位
//! 取代僵硬的固定步数天花板：对真正推进任务的数百步长链路绝不误伤，
//! 仅在模型陷入以下失控态时先发策略变更提醒（warn），仍无改观再干净熔断（break）：
//! 1. **重复失败调用（Doom-Loop）**：独立失败滑窗跟踪 `(tool_name, canonical_args, error_prefix)`，
//!    绝不被同批次成功只读调用挤出窗口；
//! 2. **无进展成功重复（No-Progress）**：独立成功滑窗跟踪 `(tool_name, canonical_args, result_hash)`，
//!    防止模型反复以相同参数读取同一不变文件无限空转；
//! 3. **连续/高错误率错误步熔断**：同时跟踪连续全错步、连续含错步与滚动窗口错误占比，
//!    防止穿插无害只读调用绕过连续错误计数，同时不误伤正常开发中的偶发报错修复周期。

use std::collections::VecDeque;

use medal_protocol::{ContentBlock, ToolCall, ToolOutputBlock};
use serde_json::Value;

use crate::pipeline::ToolCallOutcome;

const MIN_ERROR_WINDOW: usize = 20;
const MIN_SUCCESS_WINDOW: usize = 24;
const ERROR_PREFIX_MAX_CHARS: usize = 120;

/// 单步工具执行完后的护栏裁决。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum GuardrailVerdict {
    /// 正常推进下一推理步。
    Continue,
    /// 检测到潜在死循环或无进展空转，向下一推理步注入策略切换 `<system_reminder>`。
    Warn(String),
    /// 命中硬熔断条件，携带面向用户的清晰诊断文本干净终止本轮。
    Break(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ErrorCallSignature {
    tool_name: String,
    canonical_args: String,
    error_prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SuccessCallSignature {
    tool_name: String,
    canonical_args: String,
    result_hash: u128,
}

/// 跟踪单个 Turn 内工具调用历史、无进展重复与滚动错误步的纯状态检测器。
#[derive(Debug, Clone)]
pub(super) struct DoomLoopDetector {
    warn_threshold: usize,
    break_threshold: usize,
    no_progress_warn_threshold: usize,
    no_progress_break_threshold: usize,
    max_consecutive_error_steps: usize,
    error_window_cap: usize,
    error_window: VecDeque<ErrorCallSignature>,
    success_window_cap: usize,
    success_window: VecDeque<SuccessCallSignature>,
    consecutive_error_steps: usize,
    consecutive_partial_error_steps: usize,
    rolling_step_cap: usize,
    recent_step_errors: VecDeque<bool>,
}

impl DoomLoopDetector {
    pub(super) fn new(
        warn_threshold: usize,
        break_threshold: usize,
        no_progress_warn_threshold: usize,
        no_progress_break_threshold: usize,
        max_consecutive_error_steps: usize,
    ) -> Self {
        let error_window_cap = break_threshold
            .saturating_mul(4)
            .max(warn_threshold.saturating_mul(4))
            .max(MIN_ERROR_WINDOW);
        let success_window_cap = no_progress_break_threshold
            .saturating_mul(2)
            .max(no_progress_warn_threshold.saturating_mul(2))
            .max(MIN_SUCCESS_WINDOW);
        let rolling_step_cap = max_consecutive_error_steps.saturating_mul(2);
        Self {
            warn_threshold,
            break_threshold,
            no_progress_warn_threshold,
            no_progress_break_threshold,
            max_consecutive_error_steps,
            error_window_cap,
            error_window: VecDeque::with_capacity(error_window_cap),
            success_window_cap,
            success_window: VecDeque::with_capacity(success_window_cap),
            consecutive_error_steps: 0,
            consecutive_partial_error_steps: 0,
            rolling_step_cap,
            recent_step_errors: VecDeque::with_capacity(rolling_step_cap),
        }
    }

    /// 吸收单步已执行的工具调用与其结果，更新滑窗与错误步统计并返回护栏裁决。
    #[allow(clippy::too_many_lines)]
    pub(super) fn observe_step(
        &mut self,
        calls: &[ToolCall],
        outcomes: &[ToolCallOutcome],
    ) -> GuardrailVerdict {
        if calls.is_empty() || outcomes.is_empty() {
            return GuardrailVerdict::Continue;
        }

        let mut all_errored = true;
        let mut step_had_error = false;
        let mut step_failing_sigs: Vec<ErrorCallSignature> = Vec::new();
        let mut step_success_sigs: Vec<SuccessCallSignature> = Vec::new();

        for (call, outcome) in calls.iter().zip(outcomes.iter()) {
            let (is_error, error_prefix) = extract_tool_result_summary(&outcome.result_block);
            let canonical_args = canonical_json(&call.input);
            if is_error {
                step_had_error = true;
                let sig = ErrorCallSignature {
                    tool_name: call.name.clone(),
                    canonical_args,
                    error_prefix,
                };
                if self.error_window.len() >= self.error_window_cap {
                    self.error_window.pop_front();
                }
                step_failing_sigs.push(sig.clone());
                self.error_window.push_back(sig);
            } else {
                all_errored = false;
                let sig = SuccessCallSignature {
                    tool_name: call.name.clone(),
                    canonical_args,
                    result_hash: hash_tool_result(&outcome.result_block),
                };
                if self.success_window.len() >= self.success_window_cap {
                    self.success_window.pop_front();
                }
                step_success_sigs.push(sig.clone());
                self.success_window.push_back(sig);
            }
        }

        if all_errored {
            self.consecutive_error_steps = self.consecutive_error_steps.saturating_add(1);
        } else {
            self.consecutive_error_steps = 0;
        }

        if step_had_error {
            self.consecutive_partial_error_steps =
                self.consecutive_partial_error_steps.saturating_add(1);
        } else {
            self.consecutive_partial_error_steps = 0;
        }

        if self.rolling_step_cap > 0 {
            if self.recent_step_errors.len() >= self.rolling_step_cap {
                self.recent_step_errors.pop_front();
            }
            self.recent_step_errors.push_back(step_had_error);
        }

        let worst_error_repeat = step_failing_sigs
            .iter()
            .map(|sig| {
                (
                    self.error_window
                        .iter()
                        .filter(|entry| *entry == sig)
                        .count(),
                    sig,
                )
            })
            .max_by_key(|(count, _)| *count);

        if self.break_threshold > 0
            && let Some((count, sig)) = worst_error_repeat
            && count >= self.break_threshold
        {
            return GuardrailVerdict::Break(format!(
                "Stopped turn to prevent an infinite retry loop: tool '{}' failed {} times with identical arguments and error ({}). Please inspect the failure or adjust the instructions.",
                sig.tool_name, count, sig.error_prefix
            ));
        }

        if self.max_consecutive_error_steps > 0 {
            if self.consecutive_error_steps >= self.max_consecutive_error_steps {
                return GuardrailVerdict::Break(format!(
                    "Stopped turn after {} consecutive tool steps failed with no successful steps in between. Please review the tool errors above before continuing.",
                    self.consecutive_error_steps
                ));
            }
            if self.consecutive_partial_error_steps >= self.max_consecutive_error_steps {
                return GuardrailVerdict::Break(format!(
                    "Stopped turn after {} consecutive tool steps each produced tool errors without a clean step in between. Please review the tool errors above before continuing.",
                    self.consecutive_partial_error_steps
                ));
            }
            if step_had_error && self.recent_step_errors.len() >= self.rolling_step_cap {
                let error_steps = self
                    .recent_step_errors
                    .iter()
                    .filter(|&&had_err| had_err)
                    .count();
                if error_steps >= self.max_consecutive_error_steps {
                    return GuardrailVerdict::Break(format!(
                        "Stopped turn after {} of the last {} tool steps produced errors with no sustained clean recovery. Please review the tool errors above before continuing.",
                        error_steps,
                        self.recent_step_errors.len()
                    ));
                }
            }
        }

        let worst_success_repeat = step_success_sigs
            .iter()
            .map(|sig| {
                (
                    self.success_window
                        .iter()
                        .filter(|entry| *entry == sig)
                        .count(),
                    sig,
                )
            })
            .max_by_key(|(count, _)| *count);

        if self.no_progress_break_threshold > 0
            && let Some((count, sig)) = worst_success_repeat
            && count >= self.no_progress_break_threshold
        {
            return GuardrailVerdict::Break(format!(
                "Stopped turn due to no progress: tool '{}' was called {} times with identical arguments and returned identical output each time. Review the existing output or adjust the instructions.",
                sig.tool_name, count
            ));
        }

        if self.warn_threshold > 0
            && let Some((count, sig)) = worst_error_repeat
            && count >= self.warn_threshold
        {
            return GuardrailVerdict::Warn(format!(
                "Loop warning: tool '{}' has now failed {} times with identical arguments and error ({}). Do NOT repeat the exact same call again — diagnose the root cause, switch strategy, or explain the blocker clearly to the user.",
                sig.tool_name, count, sig.error_prefix
            ));
        }

        if self.no_progress_warn_threshold > 0
            && let Some((count, sig)) = worst_success_repeat
            && count >= self.no_progress_warn_threshold
        {
            return GuardrailVerdict::Warn(format!(
                "No-progress warning: tool '{}' has returned identical output {} times for the exact same arguments. Do NOT keep repeating this identical call — use the data you already have, change your approach, or present your conclusion.",
                sig.tool_name, count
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

/// 确定性 128-bit FNV-1a 内容指纹（零外部依赖、跨运行稳定），用于检测无进展重复成功调用。
fn hash_tool_result(block: &ContentBlock) -> u128 {
    const FNV_OFFSET_BASIS_128: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const FNV_PRIME_128: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

    let mut hash = FNV_OFFSET_BASIS_128;
    let mut feed = |bytes: &[u8]| {
        for &b in bytes {
            hash ^= u128::from(b);
            hash = hash.wrapping_mul(FNV_PRIME_128);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(FNV_PRIME_128);
    };

    let ContentBlock::ToolResult { content, .. } = block else {
        return hash;
    };
    for item in content {
        match item {
            ToolOutputBlock::Text { text } => {
                feed(b"text");
                feed(text.as_bytes());
            }
            ToolOutputBlock::Image {
                media_type,
                source,
                alt_text,
            } => {
                feed(b"image");
                feed(media_type.as_bytes());
                feed(&source.approx_byte_len().to_le_bytes());
                if let Some(alt) = alt_text {
                    feed(alt.as_bytes());
                }
            }
            ToolOutputBlock::Resource {
                uri,
                media_type,
                title,
                text,
                source,
            } => {
                feed(b"resource");
                feed(uri.as_bytes());
                feed(media_type.as_bytes());
                if let Some(t) = title {
                    feed(t.as_bytes());
                }
                if let Some(body) = text {
                    feed(body.as_bytes());
                }
                if let Some(src) = source {
                    feed(&src.approx_byte_len().to_le_bytes());
                }
            }
            ToolOutputBlock::TruncatedNotice {
                original_bytes,
                kept_bytes,
                spill_path,
            } => {
                feed(b"truncated");
                feed(&original_bytes.to_le_bytes());
                feed(&kept_bytes.to_le_bytes());
                if let Some(path) = spill_path {
                    feed(path.as_bytes());
                }
            }
            _ => feed(b"other"),
        }
    }
    hash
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
            extra_approval_records: Vec::new(),
            delegated_usage: TokenUsage::default(),
            todo_update: None,
        }
    }

    #[test]
    fn warns_at_3_and_breaks_at_5_on_identical_failing_calls() {
        let mut detector = DoomLoopDetector::new(3, 5, 6, 10, 8);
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
        let mut detector = DoomLoopDetector::new(3, 5, 6, 10, 4);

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
    fn succeeding_no_progress_detector_warns_at_6_breaks_at_10_and_allows_changing_outputs() {
        let mut detector = DoomLoopDetector::new(3, 5, 6, 10, 8);
        for i in 1..=10 {
            let call = mk_call(&format!("s{i}"), "read_file", json!({"path": "status.txt"}));
            let out = mk_outcome(&format!("s{i}"), "running", false);
            let verdict = detector.observe_step(&[call], &[out]);
            match i {
                1..=5 => assert_eq!(verdict, GuardrailVerdict::Continue, "step {i}"),
                6..=9 => assert!(
                    matches!(verdict, GuardrailVerdict::Warn(ref msg) if msg.contains("No-progress")),
                    "step {i}: {verdict:?}"
                ),
                10 => assert!(
                    matches!(verdict, GuardrailVerdict::Break(ref msg) if msg.contains("no progress")),
                    "step {i}: {verdict:?}"
                ),
                _ => unreachable!(),
            }
        }

        // 若输出每次都在推进变化（如轮询构建进度），则绝不误报无进展
        let mut polling_detector = DoomLoopDetector::new(3, 5, 6, 10, 8);
        for i in 1..=12 {
            let call = mk_call(&format!("p{i}"), "read_file", json!({"path": "status.txt"}));
            let out = mk_outcome(&format!("p{i}"), &format!("progress {i}%"), false);
            assert_eq!(
                polling_detector.observe_step(&[call], &[out]),
                GuardrailVerdict::Continue
            );
        }
    }

    #[test]
    fn succeeding_sibling_calls_cannot_evict_failing_calls_from_error_window() {
        let mut detector = DoomLoopDetector::new(3, 5, 6, 10, 8);
        // 每步混入 1 个相同失败编辑 + 4 个不同成功读取，验证失败滑窗不会被成功调用挤出
        for i in 1..=5 {
            let calls = vec![
                mk_call(&format!("fail_{i}"), "edit_file", json!({"path": "a.rs"})),
                mk_call(
                    &format!("r1_{i}"),
                    "read_file",
                    json!({"path": format!("f{i}_1.rs")}),
                ),
                mk_call(
                    &format!("r2_{i}"),
                    "read_file",
                    json!({"path": format!("f{i}_2.rs")}),
                ),
                mk_call(
                    &format!("r3_{i}"),
                    "read_file",
                    json!({"path": format!("f{i}_3.rs")}),
                ),
                mk_call(
                    &format!("r4_{i}"),
                    "read_file",
                    json!({"path": format!("f{i}_4.rs")}),
                ),
            ];
            let outcomes = vec![
                mk_outcome(&format!("fail_{i}"), "old_text not found", true),
                mk_outcome(&format!("r1_{i}"), "ok1", false),
                mk_outcome(&format!("r2_{i}"), "ok2", false),
                mk_outcome(&format!("r3_{i}"), "ok3", false),
                mk_outcome(&format!("r4_{i}"), "ok4", false),
            ];
            let verdict = detector.observe_step(&calls, &outcomes);
            match i {
                1 | 2 => assert_eq!(verdict, GuardrailVerdict::Continue, "step {i}"),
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
    fn rolling_error_step_breaker_catches_alternating_errors_without_false_positives() {
        // 1. 交替 [fail_i] -> [read_file]：无法靠穿插单次成功读绕过错误熔断
        let mut alt_detector = DoomLoopDetector::new(3, 5, 6, 10, 8);
        let mut broke = false;
        for i in 1..=9 {
            let f_call = mk_call(&format!("af{i}"), "shell_exec", json!({"cmd": i}));
            let f_out = mk_outcome(&format!("af{i}"), &format!("err {i}"), true);
            if matches!(
                alt_detector.observe_step(&[f_call], &[f_out]),
                GuardrailVerdict::Break(ref msg) if msg.contains("of the last 16 tool steps")
            ) {
                broke = true;
                break;
            }
            let r_call = mk_call(
                &format!("ar{i}"),
                "read_file",
                json!({"path": format!("r{i}.rs")}),
            );
            let r_out = mk_outcome(&format!("ar{i}"), &format!("body {i}"), false);
            assert_eq!(
                alt_detector.observe_step(&[r_call], &[r_out]),
                GuardrailVerdict::Continue
            );
        }
        assert!(
            broke,
            "alternating fail/read loop must trigger rolling error breaker"
        );

        // 2. 正常开发流（每 4 次干净步骤间偶发 2 次不同测试失败）绝不误触发
        let mut normal_detector = DoomLoopDetector::new(3, 5, 6, 10, 8);
        for cycle in 0..4 {
            for fail_idx in 0..2 {
                let id = format!("nf_{cycle}_{fail_idx}");
                let c = mk_call(
                    &id,
                    "shell_exec",
                    json!({"test": format!("{cycle}_{fail_idx}")}),
                );
                let o = mk_outcome(&id, &format!("test failed {cycle}_{fail_idx}"), true);
                assert_eq!(
                    normal_detector.observe_step(&[c], &[o]),
                    GuardrailVerdict::Continue
                );
            }
            for ok_idx in 0..4 {
                let id = format!("nok_{cycle}_{ok_idx}");
                let c = mk_call(
                    &id,
                    "read_file",
                    json!({"path": format!("c{cycle}_{ok_idx}.rs")}),
                );
                let o = mk_outcome(&id, &format!("code {cycle}_{ok_idx}"), false);
                assert_eq!(
                    normal_detector.observe_step(&[c], &[o]),
                    GuardrailVerdict::Continue
                );
            }
        }
    }
}
