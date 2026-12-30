//! 粘性微压缩与陈旧大型工具输出裁剪。

use std::collections::HashMap;
use std::fmt::Write as _;

use medal_protocol::{
    ContentBlock, EntryId, EntryPayload, SessionEntry, ToolCallId, ToolOutputBlock,
};

use crate::error::CoreError;
use crate::state::SessionState;

use super::MicroCompactionPlan;
use super::projection::find_active_checkpoint_start;

/// 粘性微压缩折叠单个工具输出的最小字节门槛（低于此值的小结果保持原样，避免丢失精炼 Diff 或短输出）。
pub(crate) const MICRO_COMPACT_MIN_BYTES: usize = 2_048;
/// 触发粘性微压缩至少需释放的原始字节数，避免微不足道的折叠不必要地变动缓存前缀。
pub(crate) const MICRO_COMPACT_MIN_SAVED_BYTES: usize = 4_096;

/// 纯函数：计算是否值得写入一条新的粘性微压缩水位节点（折叠陈旧大型工具输出，保留最近 `keep_recent_batches` 批原文）。
pub(crate) fn plan_micro_compaction(
    state: &SessionState,
    keep_recent_batches: usize,
) -> Result<Option<MicroCompactionPlan>, CoreError> {
    plan_micro_compaction_with_threshold(state, keep_recent_batches, MICRO_COMPACT_MIN_SAVED_BYTES)
}

/// 应急溢出恢复专用：折叠活跃分支截至最新一批（含最新 `ToolResults`）的超长工具输出，
/// 尽量避免在单批工具结果过大时直接回退为全量压缩丢失本轮上下文结构。
pub(crate) fn plan_emergency_tail_prune(
    state: &SessionState,
) -> Result<Option<MicroCompactionPlan>, CoreError> {
    plan_micro_compaction_with_threshold(state, 0, 1)
}

fn plan_micro_compaction_with_threshold(
    state: &SessionState,
    keep_recent_batches: usize,
    min_saved_bytes: usize,
) -> Result<Option<MicroCompactionPlan>, CoreError> {
    let branch = state.active_branch()?;
    if branch.is_empty() {
        return Ok(None);
    }

    let (start_idx, _, _) = find_active_checkpoint_start(&branch);
    let (prev_prune_end, _) = find_active_prune_watermark(&branch, start_idx);

    let tool_result_positions: Vec<usize> = branch
        .iter()
        .enumerate()
        .skip(start_idx)
        .filter_map(|(idx, entry)| {
            matches!(entry.payload, EntryPayload::ToolResults { .. }).then_some(idx)
        })
        .collect();

    if tool_result_positions.len() <= keep_recent_batches {
        return Ok(None);
    }

    let cutoff_idx = tool_result_positions[tool_result_positions.len() - keep_recent_batches - 1];
    if prev_prune_end.is_some_and(|prev| cutoff_idx <= prev) {
        return Ok(None);
    }

    let scan_from = prev_prune_end.map_or(start_idx, |prev| prev + 1);
    let mut tool_call_hints: HashMap<ToolCallId, String> = HashMap::new();
    for entry in branch
        .iter()
        .skip(start_idx)
        .take(cutoff_idx + 1 - start_idx)
    {
        if let EntryPayload::AssistantMessage { content, .. } = &entry.payload {
            record_tool_call_hints(content, &mut tool_call_hints);
        }
    }

    let mut pruned_count = 0usize;
    let mut saved_bytes = 0usize;
    for entry in branch
        .iter()
        .skip(scan_from)
        .take(cutoff_idx + 1 - scan_from)
    {
        if let EntryPayload::ToolResults { results, .. } = &entry.payload {
            for block in results {
                if let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } = block
                {
                    let raw_bytes = tool_output_payload_bytes(content);
                    if raw_bytes > MICRO_COMPACT_MIN_BYTES {
                        let stub = build_pruned_stub(
                            tool_use_id,
                            content,
                            *is_error,
                            raw_bytes,
                            &tool_call_hints,
                        );
                        pruned_count += 1;
                        saved_bytes =
                            saved_bytes.saturating_add(raw_bytes.saturating_sub(stub.len()));
                    }
                }
            }
        }
    }

    if pruned_count == 0 || saved_bytes < min_saved_bytes {
        return Ok(None);
    }

    Ok(Some(MicroCompactionPlan {
        covers_up_to: branch[cutoff_idx].id,
        pruned_count,
        saved_bytes,
    }))
}

pub(crate) fn find_active_prune_watermark(
    branch: &[&SessionEntry],
    start_idx: usize,
) -> (Option<usize>, Option<EntryId>) {
    let latest_prune = branch
        .iter()
        .enumerate()
        .skip(start_idx)
        .rev()
        .find_map(|(_, entry)| {
            if let EntryPayload::ToolResultsPruned { covers_up_to, .. } = &entry.payload {
                Some(*covers_up_to)
            } else {
                None
            }
        });

    let Some(target_id) = latest_prune else {
        return (None, None);
    };
    let pos = branch
        .iter()
        .enumerate()
        .skip(start_idx)
        .find_map(|(idx, entry)| (entry.id == target_id).then_some(idx));
    (pos, pos.map(|_| target_id))
}

pub(super) fn record_tool_call_hints(
    blocks: &[ContentBlock],
    hints: &mut HashMap<ToolCallId, String>,
) {
    for block in blocks {
        if let ContentBlock::ToolUse { id, name, input } = block {
            let arg_hint = input
                .get("path")
                .or_else(|| input.get("command"))
                .or_else(|| input.get("pattern"))
                .or_else(|| input.get("base_dir"))
                .or_else(|| input.get("prompt"))
                .and_then(serde_json::Value::as_str)
                .map(|s| medal_protocol::collapse_whitespace_preview(s, 60));
            let label = match arg_hint {
                Some(arg) if !arg.is_empty() => format!("{name}({arg})"),
                _ => name.clone(),
            };
            hints.insert(id.clone(), label);
        }
    }
}

fn tool_output_payload_bytes(blocks: &[ToolOutputBlock]) -> usize {
    blocks
        .iter()
        .map(|b| match b {
            ToolOutputBlock::Text { text } => text.len(),
            ToolOutputBlock::Image { source, .. } => source.approx_byte_len(),
            ToolOutputBlock::Resource { text, source, .. } => {
                text.as_deref().map_or(0, str::len)
                    + source
                        .as_ref()
                        .map_or(0, medal_protocol::MediaSource::approx_byte_len)
            }
            _ => 0,
        })
        .sum()
}

fn build_pruned_stub(
    tool_use_id: &ToolCallId,
    content: &[ToolOutputBlock],
    is_error: bool,
    raw_bytes: usize,
    hints: &HashMap<ToolCallId, String>,
) -> String {
    let label = hints
        .get(tool_use_id)
        .map_or(tool_use_id.as_str(), String::as_str);
    let spill_path = content.iter().find_map(|b| match b {
        ToolOutputBlock::TruncatedNotice { spill_path, .. } => spill_path.as_deref(),
        _ => None,
    });
    let err_tag = if is_error { ", error" } else { "" };
    let mut stub = String::new();
    let _ = write!(
        stub,
        "[Tool result cleared to save context: {label}, {raw_bytes} bytes{err_tag}"
    );
    if let Some(path) = spill_path {
        let _ = write!(stub, "; full output saved at {path}");
    } else {
        stub.push_str("; re-run tool if details are needed");
    }
    stub.push(']');
    stub
}

pub(super) fn prune_tool_result_blocks(
    results: &[ContentBlock],
    hints: &HashMap<ToolCallId, String>,
) -> Vec<ContentBlock> {
    results
        .iter()
        .map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let raw_bytes = tool_output_payload_bytes(content);
                if raw_bytes > MICRO_COMPACT_MIN_BYTES {
                    let stub = build_pruned_stub(tool_use_id, content, *is_error, raw_bytes, hints);
                    ContentBlock::tool_result_text(tool_use_id.clone(), stub, *is_error)
                } else {
                    block.clone()
                }
            }
            other => other.clone(),
        })
        .collect()
}
