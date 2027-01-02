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
use std::fmt::Write as _;

use medal_protocol::{ContentBlock, ToolCall, ToolOutputBlock};
use serde_json::Value;

use crate::pipeline::ToolCallOutcome;

const MIN_ERROR_WINDOW: usize = 20;
const MIN_SUCCESS_WINDOW: usize = 24;
const ERROR_PREFIX_MAX_CHARS: usize = 120;
const MURMUR3_C1: u64 = 0x87c3_7b91_1142_53d5;
const MURMUR3_C2: u64 = 0x4cf5_ad43_2745_937f;

/// 工具调用进入执行管线前提取的轻量摘要（仅保留工具名与规范化入参 128-bit 指纹，避免深拷贝大 JSON 入参）。
#[derive(Debug, Clone)]
pub(super) struct ObservedToolCall {
    pub(super) name: String,
    args_hash: u128,
}

impl ObservedToolCall {
    pub(super) fn from_call(call: &ToolCall) -> Self {
        Self {
            name: call.name.clone(),
            args_hash: hash_canonical_json(&call.input),
        }
    }
}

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
    args_hash: u128,
    error_prefix: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SuccessCallSignature {
    tool_name: String,
    args_hash: u128,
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
    #[cfg(test)]
    pub(super) fn observe_step(
        &mut self,
        calls: &[ToolCall],
        outcomes: &[ToolCallOutcome],
    ) -> GuardrailVerdict {
        if calls.is_empty() || outcomes.is_empty() {
            return GuardrailVerdict::Continue;
        }
        self.observe_entries(
            calls
                .iter()
                .map(|call| (call.name.as_str(), hash_canonical_json(&call.input))),
            outcomes,
        )
    }

    /// 吸收执行前预提取的轻量调用摘要与工具结果，避免整步深拷贝大 JSON 入参。
    pub(super) fn observe_prepared_step(
        &mut self,
        calls: &[ObservedToolCall],
        outcomes: &[ToolCallOutcome],
    ) -> GuardrailVerdict {
        if calls.is_empty() || outcomes.is_empty() {
            return GuardrailVerdict::Continue;
        }
        self.observe_entries(
            calls
                .iter()
                .map(|call| (call.name.as_str(), call.args_hash)),
            outcomes,
        )
    }

    #[allow(clippy::too_many_lines)]
    fn observe_entries<'a>(
        &mut self,
        calls: impl Iterator<Item = (&'a str, u128)>,
        outcomes: &[ToolCallOutcome],
    ) -> GuardrailVerdict {
        let mut all_errored = true;
        let mut step_had_error = false;
        let mut step_failing_sigs: Vec<ErrorCallSignature> = Vec::new();
        let mut step_success_sigs: Vec<SuccessCallSignature> = Vec::new();

        for ((tool_name, args_hash), outcome) in calls.zip(outcomes.iter()) {
            let (is_error, error_prefix) = extract_tool_result_summary(&outcome.result_block);
            if is_error {
                step_had_error = true;
                let sig = ErrorCallSignature {
                    tool_name: tool_name.to_owned(),
                    args_hash,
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
                    tool_name: tool_name.to_owned(),
                    args_hash,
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

/// 确定性 128-bit 内容指纹（MurmurHash3-x64-128，零外部依赖、跨运行稳定），用于检测无进展重复成功调用。
fn hash_tool_result(block: &ContentBlock) -> u128 {
    let mut hasher = Hasher128::new();

    let ContentBlock::ToolResult { content, .. } = block else {
        return hasher.finish();
    };
    for item in content {
        match item {
            ToolOutputBlock::Text { text } => {
                hasher.write_byte(0x01);
                hasher.write_len_prefixed(text.as_bytes());
            }
            ToolOutputBlock::Image {
                media_type,
                source,
                alt_text,
            } => {
                hasher.write_byte(0x02);
                hasher.write_len_prefixed(media_type.as_bytes());
                hasher.write_bytes(&(source.approx_byte_len() as u64).to_le_bytes());
                hasher.write_opt_str(alt_text.as_deref());
            }
            ToolOutputBlock::Resource {
                uri,
                media_type,
                title,
                text,
                source,
            } => {
                hasher.write_byte(0x03);
                hasher.write_len_prefixed(uri.as_bytes());
                hasher.write_len_prefixed(media_type.as_bytes());
                hasher.write_opt_str(title.as_deref());
                hasher.write_opt_str(text.as_deref());
                if let Some(src) = source {
                    hasher.write_byte(1);
                    hasher.write_bytes(&(src.approx_byte_len() as u64).to_le_bytes());
                } else {
                    hasher.write_byte(0);
                }
            }
            ToolOutputBlock::TruncatedNotice {
                original_bytes,
                kept_bytes,
                spill_path,
            } => {
                hasher.write_byte(0x04);
                hasher.write_bytes(&(*original_bytes as u64).to_le_bytes());
                hasher.write_bytes(&(*kept_bytes as u64).to_le_bytes());
                hasher.write_opt_str(spill_path.as_deref());
            }
            _ => hasher.write_byte(0x05),
        }
    }
    hasher.finish()
}

/// 纯安全 Rust 流式 128-bit MurmurHash3-x64 哈希器（按 16 字节块吞吐，无堆分配、跨运行确定）。
struct Hasher128 {
    h1: u64,
    h2: u64,
    buf: [u8; 16],
    buf_len: usize,
    total_len: u64,
}

impl Hasher128 {
    const fn new() -> Self {
        Self {
            h1: 0,
            h2: 0,
            buf: [0; 16],
            buf_len: 0,
            total_len: 0,
        }
    }

    #[inline]
    fn mix_block(&mut self, block: [u8; 16]) {
        let mut k1 = u64::from_le_bytes([
            block[0], block[1], block[2], block[3], block[4], block[5], block[6], block[7],
        ]);
        let mut k2 = u64::from_le_bytes([
            block[8], block[9], block[10], block[11], block[12], block[13], block[14], block[15],
        ]);

        k1 = k1
            .wrapping_mul(MURMUR3_C1)
            .rotate_left(31)
            .wrapping_mul(MURMUR3_C2);
        self.h1 ^= k1;
        self.h1 = self
            .h1
            .rotate_left(27)
            .wrapping_add(self.h2)
            .wrapping_mul(5)
            .wrapping_add(0x52dc_e729);

        k2 = k2
            .wrapping_mul(MURMUR3_C2)
            .rotate_left(33)
            .wrapping_mul(MURMUR3_C1);
        self.h2 ^= k2;
        self.h2 = self
            .h2
            .rotate_left(31)
            .wrapping_add(self.h1)
            .wrapping_mul(5)
            .wrapping_add(0x3849_5ab5);
    }

    #[inline]
    fn write_byte(&mut self, byte: u8) {
        self.total_len = self.total_len.wrapping_add(1);
        self.buf[self.buf_len] = byte;
        self.buf_len += 1;
        if self.buf_len == 16 {
            let block = self.buf;
            self.buf_len = 0;
            self.mix_block(block);
        }
    }

    #[inline]
    fn write_bytes(&mut self, mut bytes: &[u8]) {
        self.total_len = self.total_len.wrapping_add(bytes.len() as u64);
        if self.buf_len > 0 {
            let need = 16 - self.buf_len;
            if bytes.len() < need {
                self.buf[self.buf_len..self.buf_len + bytes.len()].copy_from_slice(bytes);
                self.buf_len += bytes.len();
                return;
            }
            self.buf[self.buf_len..16].copy_from_slice(&bytes[..need]);
            let block = self.buf;
            self.buf_len = 0;
            self.mix_block(block);
            bytes = &bytes[need..];
        }
        let mut chunks = bytes.chunks_exact(16);
        for chunk in &mut chunks {
            if let Ok(block) = <[u8; 16]>::try_from(chunk) {
                self.mix_block(block);
            }
        }
        let rem = chunks.remainder();
        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.buf_len = rem.len();
        }
    }

    #[inline]
    fn write_len_prefixed(&mut self, bytes: &[u8]) {
        self.write_bytes(&(bytes.len() as u64).to_le_bytes());
        self.write_bytes(bytes);
    }

    #[inline]
    fn write_opt_str(&mut self, text: Option<&str>) {
        if let Some(s) = text {
            self.write_byte(1);
            self.write_len_prefixed(s.as_bytes());
        } else {
            self.write_byte(0);
        }
    }

    #[inline]
    fn finish(mut self) -> u128 {
        if self.buf_len > 0 {
            let mut tail = [0u8; 16];
            tail[..self.buf_len].copy_from_slice(&self.buf[..self.buf_len]);
            let k1 = u64::from_le_bytes([
                tail[0], tail[1], tail[2], tail[3], tail[4], tail[5], tail[6], tail[7],
            ]);
            let k2 = u64::from_le_bytes([
                tail[8], tail[9], tail[10], tail[11], tail[12], tail[13], tail[14], tail[15],
            ]);
            if self.buf_len > 8 {
                self.h2 ^= k2
                    .wrapping_mul(MURMUR3_C2)
                    .rotate_left(33)
                    .wrapping_mul(MURMUR3_C1);
            }
            self.h1 ^= k1
                .wrapping_mul(MURMUR3_C1)
                .rotate_left(31)
                .wrapping_mul(MURMUR3_C2);
        }
        self.h1 ^= self.total_len;
        self.h2 ^= self.total_len;
        self.h1 = self.h1.wrapping_add(self.h2);
        self.h2 = self.h2.wrapping_add(self.h1);
        self.h1 = fmix64(self.h1);
        self.h2 = fmix64(self.h2);
        self.h1 = self.h1.wrapping_add(self.h2);
        self.h2 = self.h2.wrapping_add(self.h1);
        (u128::from(self.h2) << 64) | u128::from(self.h1)
    }
}

#[inline]
const fn fmix64(mut k: u64) -> u64 {
    k ^= k >> 33;
    k = k.wrapping_mul(0xff51_afd7_ed55_8ccd);
    k ^= k >> 33;
    k = k.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    k ^= k >> 33;
    k
}

struct StackNumBuf {
    buf: [u8; 32],
    len: usize,
    overflowed: bool,
}

impl StackNumBuf {
    const fn new() -> Self {
        Self {
            buf: [0; 32],
            len: 0,
            overflowed: false,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl std::fmt::Write for StackNumBuf {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        if self.len.saturating_add(bytes.len()) > self.buf.len() {
            self.overflowed = true;
            return Ok(());
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        Ok(())
    }
}

/// 确定性 128-bit 规范化 JSON 结构指纹（零 `Value` 克隆、零序列化字符串分配）。
///
/// 每个 JSON 类型均携带唯一类型标签与显式长度前缀，杜绝不同结构/类型间边界拼接碰撞
/// （如 `{"a":"bc"}` vs `{"ab":"c"}`、`1` vs `"1"`、`[1,2]` vs `[[1],2]`、`null` vs `false`），
/// 同时严格保持键序无关性与 `serde_json::Number` 规范数值语义。
pub(super) fn hash_canonical_json(value: &Value) -> u128 {
    let mut hasher = Hasher128::new();
    feed_canonical_json(value, &mut hasher);
    hasher.finish()
}

fn feed_canonical_json(value: &Value, hasher: &mut Hasher128) {
    match value {
        Value::Null => hasher.write_byte(0x01),
        Value::Bool(false) => hasher.write_byte(0x02),
        Value::Bool(true) => hasher.write_byte(0x03),
        Value::Number(num) => {
            hasher.write_byte(0x04);
            let mut stack_buf = StackNumBuf::new();
            let _ = write!(&mut stack_buf, "{num}");
            if stack_buf.overflowed {
                let owned = num.to_string();
                hasher.write_len_prefixed(owned.as_bytes());
            } else {
                hasher.write_len_prefixed(stack_buf.as_bytes());
            }
        }
        Value::String(s) => {
            hasher.write_byte(0x05);
            hasher.write_len_prefixed(s.as_bytes());
        }
        Value::Array(items) => {
            hasher.write_byte(0x06);
            hasher.write_bytes(&(items.len() as u64).to_le_bytes());
            for item in items {
                feed_canonical_json(item, hasher);
            }
        }
        Value::Object(map) => {
            hasher.write_byte(0x07);
            hasher.write_bytes(&(map.len() as u64).to_le_bytes());
            let mut prev_key: Option<&str> = None;
            let mut already_sorted = true;
            for key in map.keys() {
                if let Some(prev) = prev_key
                    && key.as_str() < prev
                {
                    already_sorted = false;
                    break;
                }
                prev_key = Some(key.as_str());
            }
            if already_sorted {
                for (k, v) in map {
                    hasher.write_len_prefixed(k.as_bytes());
                    feed_canonical_json(v, hasher);
                }
            } else {
                let mut entries: Vec<(&str, &Value)> =
                    map.iter().map(|(k, v)| (k.as_str(), v)).collect();
                entries.sort_unstable_by_key(|(k, _)| *k);
                for (k, v) in entries {
                    hasher.write_len_prefixed(k.as_bytes());
                    feed_canonical_json(v, hasher);
                }
            }
        }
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

    #[test]
    #[ignore = "micro-benchmark for perf comparison"]
    fn bench_doom_loop_observe_step() {
        use std::hint::black_box;
        use std::time::Instant;

        let big_body = "fn generated_line(x: usize) -> usize { x.wrapping_mul(31) }\n".repeat(550);
        let steps: Vec<(Vec<ToolCall>, Vec<ToolCallOutcome>)> = (0..250)
            .map(|i| {
                let c1 = mk_call(
                    &format!("w_{i}"),
                    "write_file",
                    json!({
                        "path": format!("src/gen_{i}.rs"),
                        "content": format!("// step {i}\n{big_body}"),
                        "create_dirs": true,
                        "meta": {"z": i, "a": "alpha", "m": [1, 2, 3]}
                    }),
                );
                let c2 = mk_call(
                    &format!("e_{i}"),
                    "multi_edit",
                    json!({
                        "path": format!("src/edit_{i}.rs"),
                        "edits": [
                            {"old_text": "foo", "new_text": format!("bar_{i}")},
                            {"old_text": "baz", "new_text": &big_body[..4096]}
                        ]
                    }),
                );
                let o1 = mk_outcome(&format!("w_{i}"), &format!("wrote file {i}"), false);
                let o2 = mk_outcome(&format!("e_{i}"), &format!("edited file {i}"), false);
                (vec![c1, c2], vec![o1, o2])
            })
            .collect();

        let mut samples = Vec::with_capacity(11);
        for _ in 0..11 {
            let mut detector = DoomLoopDetector::new(3, 5, 6, 10, 8);
            let start = Instant::now();
            for (calls, outcomes) in &steps {
                black_box(detector.observe_step(black_box(calls), black_box(outcomes)));
            }
            samples.push(start.elapsed().as_nanos());
        }
        samples.sort_unstable();
        println!(
            "BENCH doom_loop_250steps_x2_32k_p50_ns={}",
            samples[samples.len() / 2]
        );
    }

    #[test]
    fn hash_canonical_json_avoids_structural_collisions_and_is_key_order_invariant() {
        let distinct_pairs = [
            (json!({"a": "bc"}), json!({"ab": "c"})),
            (json!(1), json!("1")),
            (json!(1), json!(1.0)),
            (json!([1, 2]), json!([[1], 2])),
            (json!(null), json!(false)),
            (json!(false), json!(true)),
            (json!([]), json!({})),
            (json!({"a": 1, "b": 2}), json!({"a": 12})),
            (json!(["ab", "c"]), json!(["a", "bc"])),
            (json!({"a": null}), json!({})),
            (json!([1, 2, 3]), json!([1, 3, 2])),
        ];
        for (lhs, rhs) in &distinct_pairs {
            assert_ne!(
                hash_canonical_json(lhs),
                hash_canonical_json(rhs),
                "unexpected hash collision between {lhs} and {rhs}"
            );
        }

        // Key-order invariance across nested objects (both sorted and unsorted insertion order)
        let mut obj_sorted = serde_json::Map::new();
        obj_sorted.insert("a".to_owned(), json!({"x": 1, "y": [true, null, "ok"]}));
        obj_sorted.insert("b".to_owned(), json!(42));
        obj_sorted.insert("c".to_owned(), json!("tail"));

        let mut obj_unsorted = serde_json::Map::new();
        obj_unsorted.insert("c".to_owned(), json!("tail"));
        let mut nested_unsorted = serde_json::Map::new();
        nested_unsorted.insert("y".to_owned(), json!([true, null, "ok"]));
        nested_unsorted.insert("x".to_owned(), json!(1));
        obj_unsorted.insert("a".to_owned(), Value::Object(nested_unsorted));
        obj_unsorted.insert("b".to_owned(), json!(42));

        assert_eq!(
            hash_canonical_json(&Value::Object(obj_sorted)),
            hash_canonical_json(&Value::Object(obj_unsorted)),
        );
    }

    #[test]
    fn observe_prepared_step_matches_observe_step_across_verdicts() {
        let mut det_raw = DoomLoopDetector::new(3, 5, 4, 6, 8);
        let mut det_prep = DoomLoopDetector::new(3, 5, 4, 6, 8);

        let steps = vec![
            (
                vec![mk_call("1", "read_file", json!({"b": 2, "a": 1}))],
                vec![mk_outcome("1", "same", false)],
            ),
            (
                vec![mk_call("2", "read_file", json!({"a": 1, "b": 2}))],
                vec![mk_outcome("2", "same", false)],
            ),
            (
                vec![mk_call("3", "read_file", json!({"b": 2, "a": 1}))],
                vec![mk_outcome("3", "same", false)],
            ),
            (
                vec![mk_call("4", "read_file", json!({"a": 1, "b": 2}))],
                vec![mk_outcome("4", "same", false)],
            ),
            (
                vec![mk_call("5", "edit_file", json!({"path": "a.rs", "x": 1}))],
                vec![mk_outcome("5", "not found", true)],
            ),
            (
                vec![mk_call("6", "edit_file", json!({"x": 1, "path": "a.rs"}))],
                vec![mk_outcome("6", "not found", true)],
            ),
            (
                vec![mk_call("7", "edit_file", json!({"path": "a.rs", "x": 1}))],
                vec![mk_outcome("7", "not found", true)],
            ),
        ];

        for (calls, outcomes) in &steps {
            let prepared: Vec<ObservedToolCall> =
                calls.iter().map(ObservedToolCall::from_call).collect();
            assert_eq!(
                det_prep.observe_prepared_step(&prepared, outcomes),
                det_raw.observe_step(calls, outcomes),
            );
        }
    }
}
