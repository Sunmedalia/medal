//! 压缩覆盖点规划、滑动窗口保留计算、模式投影规则与时间戳工具。

use std::time::{SystemTime, UNIX_EPOCH};

use medal_protocol::{
    EntryId, EntryPayload, ErrorCode, PolicyMode, SessionEntry, TodoItem, TokenUsage,
};

use crate::context::{ProjectionConfig, find_active_prune_watermark};
use crate::error::{CoreError, ProviderError, StateError};
use crate::state::SessionState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompactionMode {
    ProactiveKeepTail(EntryId),
    OverflowPreserveTail(EntryId),
    Full,
}

pub(super) struct CompactionPlan {
    pub(super) model: String,
    pub(super) entries_to_compact: Vec<SessionEntry>,
    pub(super) covers_up_to: EntryId,
    pub(super) original_entry_count: usize,
    pub(super) prune_up_to: Option<EntryId>,
    pub(super) pre_checkpoint_todos: Vec<TodoItem>,
}

const PLAN_MODE_SYSTEM_GUIDANCE: &str = "\
You are currently in read-only Plan mode. Inspect the codebase using read-only tools and present a clear, actionable implementation plan. Do not attempt to modify files or run mutating commands until Plan mode is exited.";

pub(super) fn effective_projection_for_mode(
    base: &ProjectionConfig,
    mode: PolicyMode,
) -> ProjectionConfig {
    if mode != PolicyMode::Plan {
        return base.clone();
    }
    let mut cfg = base.clone();
    let reminder = match cfg
        .trailing_user_reminder
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(existing) if existing.contains("read-only Plan mode") => existing.to_owned(),
        Some(existing) => format!("{existing}\n\n{PLAN_MODE_SYSTEM_GUIDANCE}"),
        None => PLAN_MODE_SYSTEM_GUIDANCE.to_owned(),
    };
    cfg.trailing_user_reminder = Some(reminder);
    cfg
}

pub(super) const MIN_KEEP_RECENT_TOOL_STEPS: usize = 2;

pub(super) const fn checkpoint_usage(entry: &SessionEntry) -> TokenUsage {
    match entry.payload {
        EntryPayload::CompactionCheckpoint { usage, .. } => usage,
        _ => TokenUsage {
            input_tokens: 0,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        },
    }
}

const fn is_conversational(payload: &EntryPayload) -> bool {
    matches!(
        payload,
        EntryPayload::UserMessage { .. }
            | EntryPayload::AssistantMessage { .. }
            | EntryPayload::ToolResults { .. }
    )
}

pub(super) fn find_safe_proactive_cut(
    active_tail: &[&SessionEntry],
    turn_start: EntryId,
) -> Option<usize> {
    // 1. 若 turn_start 仍在活跃尾部中，优先跨轮切割；
    //    即使前一轮因中断遗留了无 ToolResults 的孤儿 ToolUse，turn_start 本身已是新的 UserMessage，
    //    在 cut 处切割可安全将旧轮连同孤儿 ToolUse 一并压入摘要，避免主动压缩永久卡死。
    let intra_turn_start = if let Some(cut) = active_tail.iter().position(|e| e.id == turn_start) {
        if active_tail[..cut]
            .iter()
            .any(|e| is_conversational(&e.payload))
        {
            return Some(cut);
        }
        cut
    } else {
        0
    };

    // 2. 长单轮步边界切割（Turn 1 或紧接上次压缩后的长多步工具循环）：
    //    至少累积 3 批完整 ToolResults 时，保留最近 2 批工作记忆，将更早步骤压入检查点。
    let tool_result_positions: Vec<usize> = active_tail
        .iter()
        .enumerate()
        .skip(intra_turn_start)
        .filter_map(|(idx, e)| matches!(e.payload, EntryPayload::ToolResults { .. }).then_some(idx))
        .collect();
    if tool_result_positions.len() > MIN_KEEP_RECENT_TOOL_STEPS {
        let cutoff_idx =
            tool_result_positions[tool_result_positions.len() - MIN_KEEP_RECENT_TOOL_STEPS - 1];
        return Some(cutoff_idx + 1);
    }

    None
}

pub(super) fn find_safe_overflow_cut(
    active_tail: &[&SessionEntry],
    turn_start: EntryId,
) -> Option<usize> {
    // 1. 存在跨轮历史时，保留触发溢出的整个当前轮（从 turn_start 起）
    if let Some(cut) = active_tail.iter().position(|e| e.id == turn_start)
        && cut > 0
        && active_tail[..cut]
            .iter()
            .any(|e| is_conversational(&e.payload))
    {
        return Some(cut);
    }

    // 2. 单轮多步工具调用溢出时，至少保留最新一批触发溢出的 Assistant(ToolUse) + ToolResults
    let tool_result_positions: Vec<usize> = active_tail
        .iter()
        .enumerate()
        .filter_map(|(idx, e)| matches!(e.payload, EntryPayload::ToolResults { .. }).then_some(idx))
        .collect();
    if tool_result_positions.len() >= 2 {
        let cutoff_idx = tool_result_positions[tool_result_positions.len() - 2];
        return Some(cutoff_idx + 1);
    }

    // 3. 若尾部存在最新追加的 Steer / UserMessage，保留该触发消息
    if let Some(last_user_idx) = active_tail
        .iter()
        .rposition(|e| matches!(e.payload, EntryPayload::UserMessage { .. }))
        && last_user_idx > 0
        && active_tail[..last_user_idx]
            .iter()
            .any(|e| is_conversational(&e.payload))
    {
        return Some(last_user_idx);
    }

    // 4. 无可保留尾部之前的前置历史时返回 None，交由调用方先尝试应急微压缩再回退 Full 压缩
    None
}

pub(super) fn plan_compaction(
    state: &SessionState,
    mode: CompactionMode,
    fallback_model: &str,
    model_override: Option<&str>,
) -> Result<Option<CompactionPlan>, CoreError> {
    let branch = state.active_branch()?;
    if branch.is_empty() {
        return Ok(None);
    }

    let latest_cp = branch
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, e)| match &e.payload {
            EntryPayload::CompactionCheckpoint { covers_up_to, .. } => {
                Some((idx, *e, *covers_up_to))
            }
            _ => None,
        });

    let (after_covered, prior_cp) = match latest_cp {
        Some((cp_idx, cp_entry, covers_up_to)) => {
            let pos = branch
                .iter()
                .position(|e| e.id == covers_up_to)
                .map_or(cp_idx + 1, |p| p + 1);
            (pos, Some(cp_entry.clone()))
        }
        None => (0, None),
    };

    let active_tail: Vec<&SessionEntry> = branch
        .iter()
        .skip(after_covered)
        .copied()
        .filter(|e| {
            !matches!(
                e.payload,
                EntryPayload::SessionCreated { .. } | EntryPayload::CompactionCheckpoint { .. }
            )
        })
        .collect();

    if !active_tail.iter().any(|e| is_conversational(&e.payload)) {
        return Ok(None);
    }

    let prefix_len = match mode {
        CompactionMode::Full => active_tail.len(),
        CompactionMode::OverflowPreserveTail(turn_start) => {
            let Some(cut) = find_safe_overflow_cut(&active_tail, turn_start) else {
                return Ok(None);
            };
            cut
        }
        CompactionMode::ProactiveKeepTail(turn_start) => {
            let Some(cut) = find_safe_proactive_cut(&active_tail, turn_start) else {
                return Ok(None);
            };
            cut
        }
    };

    let covers_up_to = active_tail
        .get(prefix_len.saturating_sub(1))
        .map(|e| e.id)
        .ok_or(CoreError::State(StateError::EmptySession))?;

    // 计算当前活跃分支上位于待压缩区间内的有效微压缩水位（供 Cache-Warm 热前缀保持字节一致）
    let prune_up_to = find_active_prune_watermark(&branch, after_covered)
        .0
        .and_then(|prune_pos| {
            let compact_end_pos = branch.iter().position(|e| e.id == covers_up_to)?;
            Some(branch[prune_pos.min(compact_end_pos)].id)
        });

    let pre_checkpoint_todos = if prior_cp.is_some() {
        branch[..after_covered]
            .iter()
            .rev()
            .find_map(|entry| match &entry.payload {
                EntryPayload::TodoListUpdated { items } => Some(items.clone()),
                _ => None,
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut entries_to_compact = Vec::with_capacity(usize::from(prior_cp.is_some()) + prefix_len);
    if let Some(cp) = prior_cp {
        entries_to_compact.push(cp);
    }
    for entry in active_tail.into_iter().take(prefix_len) {
        entries_to_compact.push(entry.clone());
    }

    let original_entry_count = entries_to_compact.len();
    let model = model_override
        .map(str::to_owned)
        .or_else(|| state.model().map(str::to_owned))
        .unwrap_or_else(|| fallback_model.to_owned());

    Ok(Some(CompactionPlan {
        model,
        entries_to_compact,
        covers_up_to,
        original_entry_count,
        prune_up_to,
        pre_checkpoint_todos,
    }))
}

pub(super) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub(super) const fn map_error_code(err: &CoreError) -> ErrorCode {
    match err {
        CoreError::Provider(ProviderError::ContextOverflow { .. }) => ErrorCode::ContextOverflow,
        CoreError::Provider(_) => ErrorCode::Provider,
        CoreError::Store(_) => ErrorCode::Store,
        CoreError::Sandbox(_) => ErrorCode::Sandbox,
        CoreError::Tool(_) => ErrorCode::Tool,
        CoreError::HookBlocked { .. } => ErrorCode::Policy,
        CoreError::State(_) | CoreError::DuplicateTool { .. } | CoreError::Config { .. } => {
            ErrorCode::InvalidState
        }
        CoreError::Cancelled => ErrorCode::Cancelled,
        CoreError::SchemaGeneration { .. } => ErrorCode::Internal,
    }
}
