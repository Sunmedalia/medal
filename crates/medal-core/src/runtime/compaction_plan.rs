//! 压缩覆盖点规划、滑动窗口保留计算、模式投影规则与时间戳工具。

use std::time::{SystemTime, UNIX_EPOCH};

use medal_protocol::{
    ContentBlock, EntryId, EntryPayload, ErrorCode, PolicyMode, SessionEntry, TokenUsage,
};

use crate::context::{ProjectionConfig, find_active_prune_watermark};
use crate::error::{CoreError, ProviderError, StateError};
use crate::state::SessionState;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompactionMode {
    ProactiveKeepTail(EntryId),
    Full,
}

pub(super) struct CompactionPlan {
    pub(super) model: String,
    pub(super) entries_to_compact: Vec<SessionEntry>,
    pub(super) covers_up_to: EntryId,
    pub(super) original_entry_count: usize,
    pub(super) prune_up_to: Option<EntryId>,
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
    let suffix = match cfg
        .system_prompt_suffix
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(existing) if existing.contains("read-only Plan mode") => existing.to_owned(),
        Some(existing) => format!("{existing}\n\n{PLAN_MODE_SYSTEM_GUIDANCE}"),
        None => PLAN_MODE_SYSTEM_GUIDANCE.to_owned(),
    };
    cfg.system_prompt_suffix = Some(suffix);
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
    //    若 turn_start 已被同轮先前的主动检查点覆盖，则整个 active_tail 均属于本轮，从 0 开始做步边界切割。
    let intra_turn_start = if let Some(cut) = active_tail.iter().position(|e| e.id == turn_start) {
        if let Some(previous) = active_tail[..cut]
            .iter()
            .rev()
            .find(|e| is_conversational(&e.payload))
        {
            if let EntryPayload::AssistantMessage { content, .. } = &previous.payload
                && content
                    .iter()
                    .any(|b| matches!(b, ContentBlock::ToolUse { .. }))
            {
                return None;
            }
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
