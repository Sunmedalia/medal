//! 会话 DAG 切片与消息投影辅助函数。

use std::collections::HashMap;
use std::fmt::Write as _;

use medal_protocol::{
    ContentBlock, EntryId, EntryPayload, Message, Role, SessionEntry, TodoItem, TodoStatus,
    ToolCallId,
};

use crate::state::SessionState;

use super::ProjectionConfig;
use super::micro_compact::{
    find_active_prune_watermark, prune_tool_result_blocks, record_tool_call_hints,
};

/// 将指定有序条目列表投影为与主请求字节一致的消息列表（供 Cache-Warm 压缩构建热缓存前缀）。
///
/// 当活跃分支的 `ToolResultsPruned` 节点位于待压缩切片之后时，调用方可通过 `external_prune_up_to`
/// 传入对应裁剪截止节点；当待压缩切片以历史 `CompactionCheckpoint` 开头且其之前的分支存在
/// `TodoListUpdated` 时，可通过 `pre_checkpoint_todos` 传入对应任务列表，确保热前缀首条消息
/// 与 [`super::ContextProjector::project`] 保持字节完全一致而不击穿 Prompt Cache。
pub(crate) fn project_messages_slice(
    entries: &[SessionEntry],
    external_prune_up_to: Option<EntryId>,
    pre_checkpoint_todos: &[TodoItem],
) -> Vec<Message> {
    let refs: Vec<&SessionEntry> = entries.iter().collect();
    let (start_idx, _, summary_text) = find_active_checkpoint_start(&refs);
    let (mut prune_end_idx, _) = find_active_prune_watermark(&refs, start_idx);
    if let Some(target_id) = external_prune_up_to
        && let Some(ext_pos) = refs
            .iter()
            .enumerate()
            .skip(start_idx)
            .find_map(|(idx, entry)| (entry.id == target_id).then_some(idx))
    {
        prune_end_idx = Some(prune_end_idx.map_or(ext_pos, |cur| cur.max(ext_pos)));
    }

    let summary = summary_text.map(|text| {
        let todos = find_latest_todos_in_slice(&refs[..start_idx])
            .or_else(|| (!pre_checkpoint_todos.is_empty()).then_some(pre_checkpoint_todos));
        (text, todos)
    });
    project_messages(
        &refs[start_idx..],
        summary,
        prune_end_idx.map(|end| end - start_idx),
        None,
    )
    .0
}

/// Only materialize the retained tail. The checkpoint itself can follow retained
/// messages, so its position is not the boundary for a sliding compaction.
pub(super) struct ActiveWindow<'a> {
    pub(super) entries: Vec<&'a SessionEntry>,
    pub(super) start: usize,
    pub(super) checkpoint: Option<(EntryId, &'a str)>,
}

impl<'a> ActiveWindow<'a> {
    pub(super) fn new(state: &'a SessionState) -> Result<Self, crate::StateError> {
        let (start, checkpoint) = match state.latest_compaction()? {
            Some(SessionEntry {
                id,
                payload:
                    EntryPayload::CompactionCheckpoint {
                        summary,
                        covers_up_to,
                        ..
                    },
                ..
            }) => {
                // Legacy checkpoints can reference an entry absent from this branch.
                let covered = state
                    .active_position(*covers_up_to)
                    .or_else(|| state.active_position(*id))
                    .ok_or(crate::StateError::UnknownEntry(*id))?;
                (covered + 1, Some((*id, summary.as_str())))
            }
            _ => (0, None),
        };
        Ok(Self {
            entries: state.active_suffix(start),
            start,
            checkpoint,
        })
    }
}

/// Live requests and cache-warm compaction prefixes must agree byte for byte.
pub(super) fn project_messages(
    branch: &[&SessionEntry],
    summary: Option<(&str, Option<&[TodoItem]>)>,
    prune_end_idx: Option<usize>,
    anchor_min_idx: Option<usize>,
) -> (Vec<Message>, Option<(usize, u64)>) {
    let mut messages = Vec::new();
    if let Some((text, todos)) = summary {
        messages.push(build_compaction_summary_message(text, todos));
    }
    let mut tool_call_hints: HashMap<ToolCallId, String> = HashMap::new();
    let mut usage_anchor: Option<(usize, u64)> = None;

    for (idx, entry) in branch.iter().enumerate() {
        match &entry.payload {
            EntryPayload::UserMessage { content } => {
                append_tool_results(&mut messages, Vec::new());
                messages.push(Message::new(Role::User, content.clone()));
            }
            EntryPayload::AssistantMessage { content, usage, .. } => {
                append_tool_results(&mut messages, Vec::new());
                if prune_end_idx.is_some_and(|end| idx <= end) {
                    record_tool_call_hints(content, &mut tool_call_hints);
                }
                let msg_idx = push_assistant_message(&mut messages, content.clone());
                let actual_input = usage.total_input_tokens();
                if actual_input > 0 && anchor_min_idx.is_none_or(|min_idx| idx > min_idx) {
                    usage_anchor = Some((msg_idx, actual_input));
                }
            }
            EntryPayload::ToolResults { results, .. } => {
                let effective_results = if prune_end_idx.is_some_and(|end| idx <= end) {
                    prune_tool_result_blocks(results, &tool_call_hints)
                } else {
                    results.clone()
                };
                append_tool_results(&mut messages, effective_results);
            }
            EntryPayload::ModelChanged { .. }
            | EntryPayload::ModelAndPolicyChanged { .. }
            | EntryPayload::ToolResultsPruned { .. }
            | EntryPayload::CompactionCheckpoint { .. }
            | EntryPayload::ThinkingChanged { .. }
            | EntryPayload::PolicyModeChanged { .. } => {
                // 模型/思考/策略模式切换、微压缩水位推进或检查点落盘均会改变上下文开销，丢弃旧锚点
                usage_anchor = None;
            }
            _ => {}
        }
    }

    append_tool_results(&mut messages, Vec::new());
    (messages, usage_anchor)
}

fn has_thinking_block(blocks: &[ContentBlock]) -> bool {
    blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::Thinking { .. }))
}

/// 推入 `Role::Assistant` 消息并在必要时插入最小合成用户边界，
/// 防止来自 `todo_nudges` 或 `MaxTokens` 续写的连续助手消息在下游合并时把新的 `Thinking` 块排在旧正文之后。
pub(super) fn push_assistant_message(
    messages: &mut Vec<Message>,
    content: Vec<ContentBlock>,
) -> usize {
    if let Some(prev) = messages.last()
        && prev.role == Role::Assistant
        && has_thinking_block(&content)
    {
        messages.push(Message::user_text("Continue."));
    }
    let msg_idx = messages.len();
    messages.push(Message::new(Role::Assistant, content));
    msg_idx
}

pub(super) fn resolve_usage_anchor_min_idx(
    state: &SessionState,
    config: &ProjectionConfig,
) -> Option<usize> {
    let has_prompt_override =
        config.system_prompt_override.is_some() || config.system_prompt_suffix.is_some();
    match config.usage_anchor_after {
        Some(after_id) => Some(
            state
                .active_position(after_id)
                .unwrap_or(state.active_len()),
        ),
        None if has_prompt_override => Some(state.active_len()),
        None => None,
    }
}

pub(super) fn inject_trailing_user_reminder(messages: &mut Vec<Message>, reminder: Option<&str>) {
    let Some(reminder) = reminder.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let reminder_block =
        ContentBlock::text(format!("<system_reminder>\n{reminder}\n</system_reminder>"));
    match messages.last_mut() {
        Some(last) if last.role == Role::User => {
            // 始终作为独立 ContentBlock::Text 追加到尾部用户消息，绝不与前序文本块合并，
            // 使 Anthropic 适配器能将 cache_control 断点精确落在 <system_reminder> 之前。
            last.content.push(reminder_block);
        }
        Some(last) if last.role == Role::Tool => {
            messages.push(Message::new(Role::User, vec![reminder_block]));
        }
        // 空对话或末尾为 Assistant（如空闲 /context 检视或 PauseTurn 续跑）时绝不追加幽灵用户消息
        _ => {}
    }
}

pub(crate) fn format_todos_summary(items: &[TodoItem]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let mut out = String::new();
    for item in items {
        let status = match item.status {
            TodoStatus::Pending => "pending",
            TodoStatus::InProgress => "in_progress",
            TodoStatus::Completed => "completed",
            TodoStatus::Cancelled => "cancelled",
        };
        let _ = writeln!(out, "- [{status}] ({}) {}", item.id, item.content);
    }
    Some(out.trim_end().to_owned())
}

pub(super) fn find_latest_todos_in_slice<'a>(
    entries: &[&'a SessionEntry],
) -> Option<&'a [TodoItem]> {
    entries.iter().rev().find_map(|entry| match &entry.payload {
        EntryPayload::TodoListUpdated { items } => Some(items.as_slice()),
        _ => None,
    })
}

pub(super) fn build_compaction_summary_message(
    summary: &str,
    todos: Option<&[TodoItem]>,
) -> Message {
    let mut body = format!("[Conversation Summary — prior context compacted]\n{summary}");
    if let Some(items) = todos
        && let Some(formatted) = format_todos_summary(items)
    {
        body.push_str("\n\n[Active Todo List]\n");
        body.push_str(&formatted);
    }
    Message::user_text(body)
}

pub(crate) fn resolve_effective_system_prompt(
    state: &SessionState,
    config: &ProjectionConfig,
) -> String {
    let mut system_prompt = config
        .system_prompt_override
        .clone()
        .or_else(|| state.system_prompt().map(str::to_owned))
        .unwrap_or_default();

    if let Some(extra) = config
        .system_prompt_suffix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !system_prompt.is_empty() {
            system_prompt.push_str("\n\n");
        }
        system_prompt.push_str(extra);
    }
    system_prompt
}

pub(super) fn find_active_checkpoint_start<'a>(
    branch: &'a [&'a SessionEntry],
) -> (usize, Option<EntryId>, Option<&'a str>) {
    let latest_cp = branch.iter().enumerate().rev().find_map(|(idx, entry)| {
        if let EntryPayload::CompactionCheckpoint {
            summary,
            covers_up_to,
            ..
        } = &entry.payload
        {
            Some((idx, entry.id, summary.as_str(), *covers_up_to))
        } else {
            None
        }
    });

    match latest_cp {
        Some((cp_idx, cp_id, summary, covers_up_to)) => {
            let after_covered = branch
                .iter()
                .position(|e| e.id == covers_up_to)
                .map_or(cp_idx + 1, |pos| pos + 1);
            (after_covered, Some(cp_id), Some(summary))
        }
        None => (0, None, None),
    }
}

// 旧版取消、进程意外退出或恰好在 ToolUse 处分叉时可能缺失或孤立结果。
// 仅在投影视图中按紧邻 Assistant 的 ToolUse 顺序补齐/过滤，绝不重放工具或发送无主 Role::Tool。
pub(super) fn append_tool_results(messages: &mut Vec<Message>, results: Vec<ContentBlock>) {
    let Some(previous) = messages.last().filter(|msg| msg.role == Role::Assistant) else {
        return;
    };

    let expected_ids: Vec<&ToolCallId> = previous
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse { id, .. } => Some(id),
            _ => None,
        })
        .collect();

    if expected_ids.is_empty() {
        return;
    }

    let mut by_id: HashMap<ToolCallId, ContentBlock> = HashMap::with_capacity(results.len());
    for block in results {
        if let ContentBlock::ToolResult {
            ref tool_use_id, ..
        } = block
        {
            by_id.entry(tool_use_id.clone()).or_insert(block);
        }
    }

    let mut ordered_results = Vec::with_capacity(expected_ids.len());
    for id in expected_ids {
        if let Some(matched) = by_id.remove(id) {
            ordered_results.push(matched);
        } else {
            ordered_results.push(ContentBlock::tool_result_text(
                id.clone(),
                "Tool result missing after interruption. Verify side effects before retrying.",
                true,
            ));
        }
    }

    messages.push(Message::tool_results(ordered_results));
}
