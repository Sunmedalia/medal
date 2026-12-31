//! 批次内联输出水位计算、中断兜底结果与有界工具入参摘要。

use medal_protocol::{ContentBlock, TokenUsage, ToolCallId, ToolOutputBlock};
use serde_json::Value;

use crate::ports::ToolOutput;

use super::ToolCallOutcome;

pub(super) fn inline_text_bytes(output: &ToolOutput) -> usize {
    let mut bytes = 0usize;
    let mut has_non_empty = false;
    for block in &output.content {
        if let ToolOutputBlock::Text { text } = block {
            if has_non_empty {
                bytes = bytes.saturating_add(1);
            }
            bytes = bytes.saturating_add(text.len());
            if !text.is_empty() {
                has_non_empty = true;
            }
        }
    }
    bytes
}

/// 按水位填充算法计算并行批次的单调用内联字节上限：
/// 保留小输出原样不截断，仅把超出公平水位的超大输出统一压低至同一水位线，确保批次总字节 `<= budget`。
pub(super) fn compute_water_level(sizes: &[usize], budget: usize) -> usize {
    let mut sorted = sizes.to_vec();
    sorted.sort_unstable();
    let mut remaining_budget = budget;
    let len = sorted.len();
    for (idx, &size) in sorted.iter().enumerate() {
        let remaining_count = len - idx;
        let fair_share = remaining_budget / remaining_count;
        if size <= fair_share {
            remaining_budget = remaining_budget.saturating_sub(size);
        } else {
            return fair_share;
        }
    }
    budget
}

pub(super) fn interrupted_outcome(call_id: ToolCallId) -> ToolCallOutcome {
    ToolCallOutcome {
        result_block: ContentBlock::tool_result_text(
            call_id.clone(),
            "Tool call interrupted or skipped. Verify side effects before retrying.",
            true,
        ),
        call_id,
        approval_record: None,
        extra_approval_records: Vec::new(),
        delegated_usage: TokenUsage::default(),
        todo_update: None,
    }
}

const MAX_TOOL_INPUT_LEAF_BYTES: usize = 16 * 1024;
pub(super) const MAX_TOOL_INPUT_TOTAL_BYTES: usize = 32 * 1024;

pub(super) fn summarize_tool_input(input: &Value) -> Value {
    summarize_tool_input_bounded(input, MAX_TOOL_INPUT_TOTAL_BYTES).map_or_else(
        || Value::String("[truncated]".to_owned()),
        |(value, _)| value,
    )
}

// 与紧凑 JSON 编码一致，包含引号、转义、分隔符及截断提示。只扫描预算内的前缀。
fn json_prefix(text: &str, budget: usize) -> (&str, usize) {
    let mut used = 0;
    for (idx, ch) in text.char_indices() {
        let bytes = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
            '\x00'..='\x1f' => 6,
            _ => ch.len_utf8(),
        };
        if used + bytes > budget {
            return (&text[..idx], used);
        }
        used += bytes;
    }
    (text, used)
}

fn unique_truncated_key(map: &serde_json::Map<String, Value>) -> String {
    if !map.contains_key("_truncated") {
        return "_truncated".to_owned();
    }
    for n in 1usize.. {
        let candidate = format!("_truncated_{n}");
        if !map.contains_key(&candidate) {
            return candidate;
        }
    }
    unreachable!("unbounded range cannot exhaust")
}

pub(super) fn summarize_tool_input_bounded(input: &Value, budget: usize) -> Option<(Value, usize)> {
    match input {
        Value::Null | Value::Bool(_) | Value::Number(_) => {
            let len = input.to_string().len();
            (len <= budget).then(|| (input.clone(), len))
        }
        Value::String(s) => {
            let cap = budget.checked_sub(2)?.min(MAX_TOOL_INPUT_LEAF_BYTES);
            let (prefix, len) = json_prefix(s, cap);
            if prefix.len() == s.len() {
                return Some((input.clone(), len + 2));
            }
            let suffix = format!("... [{} bytes]", s.len());
            let (prefix, len) = json_prefix(s, cap.checked_sub(suffix.len())?);
            Some((
                Value::String(format!("{prefix}{suffix}")),
                len + suffix.len() + 2,
            ))
        }
        Value::Array(items) => {
            let mut left = budget.checked_sub(2)?;
            let mut out = Vec::new();
            for (idx, item) in items.iter().enumerate() {
                left = left.checked_sub(usize::from(idx > 0))?;
                let rem = items.len() - idx;
                let unit = if rem == 1 { "item" } else { "items" };
                let marker = format!("... [{rem} more {unit}]");
                let reserve = if idx + 1 < items.len() {
                    marker.len() + 3
                } else {
                    0
                };
                if let Some((value, size)) = left
                    .checked_sub(reserve)
                    .and_then(|cap| summarize_tool_input_bounded(item, cap))
                {
                    left -= size;
                    out.push(value);
                } else {
                    left = left.checked_sub(marker.len() + 2)?;
                    out.push(Value::String(marker));
                    break;
                }
            }
            Some((Value::Array(out), budget - left))
        }
        Value::Object(map) => {
            let mut left = budget.checked_sub(2)?;
            let mut out = serde_json::Map::new();
            let trunc_key = unique_truncated_key(map);
            for (idx, (key, val)) in map.iter().enumerate() {
                left = left.checked_sub(usize::from(idx > 0))?;
                let marker = format!("{} more field(s)", map.len() - idx);
                let marker_size = trunc_key.len() + marker.len() + 5;
                let reserve = if idx + 1 < map.len() {
                    marker_size + 1
                } else {
                    0
                };
                let (prefix, len) = json_prefix(key, left);
                let child = left
                    .checked_sub(reserve + len + 3)
                    .filter(|_| prefix.len() == key.len())
                    .and_then(|cap| summarize_tool_input_bounded(val, cap));
                if let Some((value, size)) = child {
                    left -= len + 3 + size;
                    out.insert(key.clone(), value);
                } else {
                    left = left.checked_sub(marker_size)?;
                    out.insert(trunc_key, Value::String(marker));
                    break;
                }
            }
            Some((Value::Object(out), budget - left))
        }
    }
}
