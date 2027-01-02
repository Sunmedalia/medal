//! Active-branch [`SessionEntry`] transcript hydrator, tool header formatters, and unified diff
//! extraction helpers for Medal Desktop.
//!
//! Pure data transformations with zero GPU or I/O dependencies.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use medal_protocol::{
    ContentBlock, EntryPayload, MediaSource, ModelPricing, ReasoningEffort, SessionEntry,
    StopReason, ThinkingConfig, ThinkingMode, TokenUsage, ToolCallId, ToolOutputBlock, TurnId,
    collapse_whitespace_preview,
};
use serde_json::Value;

use crate::runtime::protocol::AttachmentDraft;
use crate::state::types::{DesktopTranscriptItem, ToolCardState, ToolStatus, UserAttachmentChip};

/// Maximum decoded byte length accepted for a single inline Base64 image preview during hydration.
const MAX_INLINE_IMAGE_PREVIEW_BYTES: usize = 8 * 1024 * 1024;

/// Rolling session-wide RAM budget across all retained inline `UserAttachmentChip::preview_bytes`.
/// Older messages drop their decoded preview bytes first while preserving metadata chips.
pub const MAX_SESSION_IMAGE_PREVIEW_BYTES: usize = 8 * 1024 * 1024;

/// Maximum UTF-8 byte length retained per JSON string leaf inside a settled non-diff tool card's
/// `input` (prevents 200 KiB `write_file` payloads from staying resident forever in transcript RAM).
pub const MAX_SETTLED_INPUT_STRING_BYTES: usize = 4 * 1024;

/// Maximum UTF-8 byte length retained per JSON string leaf inside a settled diff-bearing tool card
/// (the diff itself is already rendered; short metadata like `path` is preserved).
const MAX_SETTLED_DIFF_INPUT_STRING_BYTES: usize = 256;

/// Maximum character width for single-line output previews stored on collapsed tool cards.
const MAX_OUTPUT_PREVIEW_CHARS: usize = 160;

/// Maximum character width for compaction summary previews rendered on divider rows.
const MAX_COMPACTION_PREVIEW_CHARS: usize = 140;

#[derive(Debug)]
struct PendingHydratedTool {
    turn_id: TurnId,
    tool_name: String,
    input: Option<Value>,
}

/// Reconstruct [`DesktopTranscriptItem`] rows from persisted active-branch [`SessionEntry`] records.
///
/// Mirrors `crates/medal-tui/src/transcript/hydrate.rs` semantics while additionally reconstructing
/// multimodal [`UserAttachmentChip`]s, redacted thinking markers, [`DesktopTranscriptItem::CompactionDivider`]
/// checkpoints, unified diff payloads, and inline `+N -M` line change statistics.
pub fn hydrate_entries(
    entries: &[SessionEntry],
    pricing: Option<ModelPricing>,
) -> Vec<DesktopTranscriptItem> {
    let mut next_id = 1_u64;
    hydrate_entries_with_id_start(entries, pricing, &mut next_id)
}

/// Reconstruct [`DesktopTranscriptItem`] rows starting item IDs from `*next_id` and advancing it
/// monotonically so subsequent live streaming items never collide with hydrated IDs.
#[allow(clippy::too_many_lines)]
pub fn hydrate_entries_with_id_start(
    entries: &[SessionEntry],
    pricing: Option<ModelPricing>,
    next_id: &mut u64,
) -> Vec<DesktopTranscriptItem> {
    let mut out = Vec::new();
    let mut pending_tools: HashMap<ToolCallId, PendingHydratedTool> = HashMap::new();
    let mut turn_usage: HashMap<TurnId, TokenUsage> = HashMap::new();
    let mut open_turn: Option<(TurnId, StopReason)> = None;

    let flush_open_turn = |open_turn: &mut Option<(TurnId, StopReason)>,
                           turn_usage: &mut HashMap<TurnId, TokenUsage>,
                           out: &mut Vec<DesktopTranscriptItem>,
                           next_id: &mut u64| {
        if let Some((turn_id, stop_reason)) = open_turn.take() {
            let total_usage = turn_usage.remove(&turn_id).unwrap_or_default();
            let estimated_cost_usd = pricing.map(|p| p.estimate_cost_usd(total_usage));
            let resolved_stop = if stop_reason == StopReason::ToolUse {
                StopReason::Cancelled
            } else {
                stop_reason
            };
            out.push(DesktopTranscriptItem::TurnFooter {
                id: alloc_id(next_id),
                turn_id,
                usage: total_usage,
                stop_reason: resolved_stop,
                duration_ms: None,
                estimated_cost_usd,
            });
        }
    };

    for (idx, entry) in entries.iter().enumerate() {
        match &entry.payload {
            EntryPayload::UserMessage { content } => {
                // Keep `open_turn` open only for an intra-turn steer whose next assistant message
                // continues the same `TurnId`; otherwise flush so cancelled `ToolUse` turns never
                // leak their footer below a subsequent turn's user bubble.
                let continues_same_turn = open_turn.is_some_and(|(open_id, _)| {
                    entries[idx + 1..]
                        .iter()
                        .take_while(|e| {
                            !matches!(e.payload, EntryPayload::CompactionCheckpoint { .. })
                        })
                        .find_map(|e| match e.payload {
                            EntryPayload::AssistantMessage { turn_id, .. } => Some(turn_id),
                            _ => None,
                        })
                        == Some(open_id)
                });
                if !continues_same_turn {
                    flush_open_turn(&mut open_turn, &mut turn_usage, &mut out, next_id);
                }
                hydrate_user_message(&mut out, entry, content, next_id);
            }
            EntryPayload::AssistantMessage {
                turn_id,
                content,
                usage,
                stop_reason,
            } => {
                if open_turn.is_some_and(|(prev_turn, _)| prev_turn != *turn_id) {
                    flush_open_turn(&mut open_turn, &mut turn_usage, &mut out, next_id);
                }
                hydrate_assistant_message(
                    &mut out,
                    &mut pending_tools,
                    &mut turn_usage,
                    *turn_id,
                    content,
                    *usage,
                    next_id,
                );
                open_turn = Some((*turn_id, *stop_reason));
            }
            EntryPayload::ToolResults {
                turn_id,
                results,
                delegated_usage,
                ..
            } => {
                turn_usage
                    .entry(*turn_id)
                    .or_default()
                    .accumulate(delegated_usage);
                hydrate_tool_results(&mut out, &mut pending_tools, *turn_id, results, next_id);
            }
            EntryPayload::CompactionCheckpoint {
                summary,
                estimated_tokens,
                ..
            } => {
                flush_open_turn(&mut open_turn, &mut turn_usage, &mut out, next_id);
                let preview = collapse_whitespace_preview(summary, MAX_COMPACTION_PREVIEW_CHARS);
                out.push(DesktopTranscriptItem::CompactionDivider {
                    id: alloc_id(next_id),
                    checkpoint_id: entry.id,
                    estimated_tokens: *estimated_tokens,
                    summary_preview: (!preview.is_empty()).then_some(preview),
                });
            }
            EntryPayload::ToolResultsPruned {
                pruned_count,
                saved_bytes,
                ..
            } => {
                let kb = saved_bytes / 1024;
                push_notice(
                    &mut out,
                    format!("pruned {pruned_count} stale tool output(s) (~{kb} KB freed)"),
                    false,
                    next_id,
                );
            }
            EntryPayload::ModelChanged {
                previous,
                current,
                provider,
            } => {
                if open_turn.is_some_and(|(_, sr)| sr != StopReason::ToolUse) {
                    flush_open_turn(&mut open_turn, &mut turn_usage, &mut out, next_id);
                }
                hydrate_model_change(&mut out, previous, current, provider.as_deref(), next_id);
            }
            EntryPayload::ModelAndPolicyChanged {
                previous,
                current,
                provider,
                previous_mode,
                current_mode,
            } => {
                if open_turn.is_some_and(|(_, sr)| sr != StopReason::ToolUse) {
                    flush_open_turn(&mut open_turn, &mut turn_usage, &mut out, next_id);
                }
                hydrate_model_change(&mut out, previous, current, provider.as_deref(), next_id);
                push_notice(
                    &mut out,
                    format!("policy mode: {previous_mode:?} -> {current_mode:?}"),
                    false,
                    next_id,
                );
            }
            EntryPayload::ThinkingChanged { thinking } => {
                if open_turn.is_some_and(|(_, sr)| sr != StopReason::ToolUse) {
                    flush_open_turn(&mut open_turn, &mut turn_usage, &mut out, next_id);
                }
                let desc = format_thinking_label(thinking);
                push_notice(&mut out, format!("thinking effort: {desc}"), false, next_id);
            }
            EntryPayload::PolicyModeChanged { previous, current } => {
                if open_turn.is_some_and(|(_, sr)| sr != StopReason::ToolUse) {
                    flush_open_turn(&mut open_turn, &mut turn_usage, &mut out, next_id);
                }
                push_notice(
                    &mut out,
                    format!("policy mode: {previous:?} -> {current:?}"),
                    false,
                    next_id,
                );
            }
            EntryPayload::SessionRenamed { title } => {
                if open_turn.is_some_and(|(_, sr)| sr != StopReason::ToolUse) {
                    flush_open_turn(&mut open_turn, &mut turn_usage, &mut out, next_id);
                }
                push_notice(&mut out, format!("session title: {title}"), false, next_id);
            }
            _ => {}
        }
    }

    flush_open_turn(&mut open_turn, &mut turn_usage, &mut out, next_id);
    enforce_image_preview_budget(&mut out, MAX_SESSION_IMAGE_PREVIEW_BYTES);
    out
}

/// Enforce a rolling byte cap across all `UserAttachmentChip::preview_bytes` in `items`,
/// retaining previews for the newest messages and evicting the oldest once `max_bytes` is reached.
pub(crate) fn enforce_image_preview_budget(items: &mut [DesktopTranscriptItem], max_bytes: usize) {
    let mut used = 0usize;
    for item in items.iter_mut().rev() {
        let DesktopTranscriptItem::UserMessage { attachments, .. } = item else {
            continue;
        };
        for chip in attachments.iter_mut().rev() {
            let Some(bytes) = chip.preview_bytes.as_ref() else {
                continue;
            };
            let len = bytes.len();
            if len > max_bytes || used.saturating_add(len) > max_bytes {
                chip.preview_bytes = None;
            } else {
                used = used.saturating_add(len);
            }
        }
    }
}

/// Trim oversized string blobs from a settled tool call's `input` JSON while preserving keys and
/// concise metadata (`path`, `command`, `pattern`, line ranges, etc.).
pub(crate) fn trim_settled_tool_input(input: Option<Value>, has_diff: bool) -> Option<Value> {
    let mut val = input?;
    let max_str_bytes = if has_diff {
        MAX_SETTLED_DIFF_INPUT_STRING_BYTES
    } else {
        MAX_SETTLED_INPUT_STRING_BYTES
    };
    trim_json_value_strings(&mut val, max_str_bytes);
    Some(val)
}

fn trim_json_value_strings(val: &mut Value, max_str_bytes: usize) {
    match val {
        Value::String(s) if s.len() > max_str_bytes => {
            let original = s.len();
            let (prefix, _) = medal_protocol::truncate_utf8_prefix(s, max_str_bytes);
            let trimmed = format!("{prefix}… [trimmed {original} bytes]");
            *s = trimmed;
        }
        Value::Array(items) => {
            for item in items {
                trim_json_value_strings(item, max_str_bytes);
            }
        }
        Value::Object(map) => {
            for (_, v) in map.iter_mut() {
                trim_json_value_strings(v, max_str_bytes);
            }
        }
        _ => {}
    }
}

/// Format a concise human-readable label for a [`ThinkingConfig`].
pub fn format_thinking_label(thinking: &ThinkingConfig) -> String {
    if let Some(effort) = thinking.effort {
        return effort.as_str().to_owned();
    }
    match thinking.mode {
        ThinkingMode::Disabled => "disabled".to_owned(),
        ThinkingMode::Adaptive { .. } => ReasoningEffort::Medium.as_str().to_owned(),
        ThinkingMode::Budget { budget_tokens } => format!("budget ({budget_tokens})"),
    }
}

/// Extract a concise single-line target summary from a tool name and its structured JSON arguments.
///
/// Examples:
/// - `read_file` with `path="src/main.rs", start_line=1, end_line=50` -> `Some("src/main.rs:1-50")`
/// - `edit_file` with `path="src/main.rs"` -> `Some("src/main.rs")`
/// - `shell_exec` with `command="cargo test"` -> `Some("cargo test")`
pub fn format_tool_target(tool_name: &str, input: Option<&Value>) -> Option<String> {
    let val = input?;
    let str_field = |key: &str| -> Option<&str> {
        val.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let num_field = |key: &str| -> Option<u64> { val.get(key).and_then(Value::as_u64) };

    match tool_name {
        "read_file" => {
            let path = str_field("path")?;
            let formatted = match (num_field("start_line"), num_field("end_line")) {
                (Some(s), Some(e)) => format!("{path}:{s}-{e}"),
                (Some(s), None) => format!("{path}:{s}+"),
                _ => path.to_owned(),
            };
            Some(formatted)
        }
        "list_dir" => Some(str_field("path").unwrap_or(".").to_owned()),
        "edit_file" | "write_file" => str_field("path").map(str::to_owned),
        "multi_edit" => {
            let path = str_field("path")?;
            let count = val
                .get("edits")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            if count > 0 {
                Some(format!("{path} ({count} edits)"))
            } else {
                Some(path.to_owned())
            }
        }
        "glob" => {
            let pat = str_field("pattern").unwrap_or("*");
            match str_field("base_dir").or_else(|| str_field("path")) {
                Some(dir) if dir != "." => Some(format!("{pat} in {dir}")),
                _ => Some(pat.to_owned()),
            }
        }
        "grep" => {
            let pat = collapse_whitespace_preview(str_field("pattern")?, 48);
            match str_field("path") {
                Some(dir) if dir != "." => Some(format!("\"{pat}\" in {dir}")),
                _ => Some(format!("\"{pat}\"")),
            }
        }
        "shell_exec" | "shell_bg_start" => {
            let cmd = str_field("command")?;
            Some(collapse_whitespace_preview(cmd, 80))
        }
        "shell_bg_poll" => Some(str_field("job_id").unwrap_or("list").to_owned()),
        "shell_bg_stop" => str_field("job_id").map(str::to_owned),
        "todo_write" => {
            if let Some(items) = val.get("items").and_then(Value::as_array) {
                let done = items
                    .iter()
                    .filter(|it| it.get("status").and_then(Value::as_str) == Some("completed"))
                    .count();
                Some(format!("{done}/{} done", items.len()))
            } else {
                Some("update".to_owned())
            }
        }
        "ask_user" => {
            let q = str_field("question")?;
            Some(collapse_whitespace_preview(q, 64))
        }
        "spawn_subagent" => {
            let task = str_field("task").or_else(|| str_field("prompt"))?;
            Some(collapse_whitespace_preview(task, 64))
        }
        _ => {
            for key in ["path", "command", "query", "url", "pattern", "task", "name"] {
                if let Some(s) = str_field(key) {
                    return Some(collapse_whitespace_preview(s, 64));
                }
            }
            if val.as_object().is_some_and(serde_json::Map::is_empty) {
                None
            } else {
                let compact = collapse_whitespace_preview(&val.to_string(), 64);
                (!compact.is_empty()).then_some(compact)
            }
        }
    }
}

/// Format a concise single-line tool card header combining tool name and extracted target.
///
/// Examples:
/// - `edit_file src/main.rs`
/// - `shell_exec cargo test`
/// - `read_file src/main.rs:1-50`
pub fn format_tool_header(tool_name: &str, input: Option<&Value>) -> String {
    match format_tool_target(tool_name, input) {
        Some(target) if !target.is_empty() => format!("{tool_name} {target}"),
        _ => tool_name.to_owned(),
    }
}

/// Extract a unified diff payload and its hunk-tracked `(added_lines, removed_lines)` counts from
/// tool output text, if a valid unified diff is present.
///
/// Rejects non-diff section markers such as `--- stdout ---` / `--- stderr ---` unless followed
/// by a paired `+++ ` header or valid `@@ -old +new @@` hunk header.
pub fn extract_unified_diff(text: &str) -> Option<(String, usize, usize)> {
    let mut diff_start: Option<usize> = None;
    let mut has_hunk = false;

    let mut offset = 0usize;
    let mut lines = text.split_inclusive('\n').peekable();

    while let Some(raw_segment) = lines.next() {
        let line = raw_segment.trim_end_matches(['\r', '\n']);
        let next_line = lines.peek().map(|s| s.trim_end_matches(['\r', '\n']));

        if parse_hunk_header(line).is_some() {
            has_hunk = true;
            if diff_start.is_none() {
                diff_start = Some(offset);
            }
        } else if diff_start.is_none() {
            let is_git_header = line.starts_with("diff --git ");
            let is_file_header_pair = (line.starts_with("--- ") || line.starts_with("---\t"))
                && next_line.is_some_and(|n| n.starts_with("+++ ") || n.starts_with("+++\t"));
            if is_git_header || is_file_header_pair {
                diff_start = Some(offset);
            }
        }

        offset = offset.saturating_add(raw_segment.len());
    }

    let start = diff_start?;
    if !has_hunk {
        return None;
    }

    let raw_slice = text[start..].trim_end_matches(['\r', '\n']);
    if raw_slice.is_empty() {
        return None;
    }
    // Strip trailing non-diff truncation marker appended by tool output collection.
    let diff_slice = raw_slice.rfind("\n[truncated:").map_or(raw_slice, |pos| {
        raw_slice[..pos].trim_end_matches(['\r', '\n'])
    });
    if diff_slice.is_empty() {
        return None;
    }
    let (added, removed) = count_unified_diff_stats(diff_slice);
    Some((diff_slice.to_owned(), added, removed))
}

/// Count added and removed lines within valid unified diff hunks.
///
/// Tracks `@@ -old,count +new,count @@` line budgets so file headers (`--- a/foo`, `+++ b/foo`)
/// and trailing non-diff sections are never miscounted as additions or deletions.
pub fn count_unified_diff_stats(diff: &str) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut in_hunk = false;
    let mut old_rem = 0usize;
    let mut new_rem = 0usize;

    for line in diff.lines() {
        if line.starts_with("diff --git ")
            || (old_rem == 0
                && new_rem == 0
                && (line.starts_with("--- ") || line.starts_with("+++ ")))
        {
            in_hunk = false;
            old_rem = 0;
            new_rem = 0;
            continue;
        }
        if let Some((_, o_cnt, _, n_cnt)) = parse_hunk_header(line) {
            in_hunk = true;
            old_rem = o_cnt;
            new_rem = n_cnt;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if old_rem == 0 && new_rem == 0 {
            in_hunk = false;
            continue;
        }
        if line.starts_with('+') && new_rem > 0 {
            added = added.saturating_add(1);
            new_rem = new_rem.saturating_sub(1);
        } else if line.starts_with('-') && old_rem > 0 {
            removed = removed.saturating_add(1);
            old_rem = old_rem.saturating_sub(1);
        } else if line.starts_with(' ') || line.is_empty() {
            old_rem = old_rem.saturating_sub(1);
            new_rem = new_rem.saturating_sub(1);
        }
    }

    (added, removed)
}

/// Convert a staged composer [`AttachmentDraft`] into a displayable [`UserAttachmentChip`].
pub fn attachment_draft_to_chip(draft: &AttachmentDraft) -> UserAttachmentChip {
    match draft {
        AttachmentDraft::File {
            path,
            display_name,
            byte_len,
            mime_type,
        } => {
            let is_image = draft.is_image();
            let media_type = mime_type
                .clone()
                .unwrap_or_else(|| infer_mime_type(path, is_image));
            let size = byte_len.and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
            UserAttachmentChip {
                label: display_name.clone(),
                media_type,
                byte_len: size,
                is_image,
                preview_bytes: None,
            }
        }
        AttachmentDraft::ClipboardImage(img) => UserAttachmentChip {
            label: img.suggested_name.clone(),
            media_type: img.media_type.clone(),
            byte_len: img.bytes.len(),
            is_image: true,
            preview_bytes: Some(Arc::new(img.bytes.clone())),
        },
    }
}

/// Parse a unified diff hunk header (`@@ -old[,count] +new[,count] @@`).
pub(crate) fn parse_hunk_header(header: &str) -> Option<(usize, usize, usize, usize)> {
    let rest = header.strip_prefix("@@ -")?;
    let (old_part, after_old) = rest.split_once(' ')?;
    let (new_part, _) = after_old.strip_prefix('+')?.split_once(" @@")?;
    let (old_start, old_count) = match old_part.split_once(',') {
        Some((s, c)) => (s.parse().ok()?, c.parse().ok()?),
        None => (old_part.parse().ok()?, 1),
    };
    let (new_start, new_count) = match new_part.split_once(',') {
        Some((s, c)) => (s.parse().ok()?, c.parse().ok()?),
        None => (new_part.parse().ok()?, 1),
    };
    Some((old_start, old_count, new_start, new_count))
}

fn alloc_id(next_id: &mut u64) -> u64 {
    let id = *next_id;
    *next_id = next_id.saturating_add(1);
    id
}

fn push_notice(
    out: &mut Vec<DesktopTranscriptItem>,
    text: String,
    is_error: bool,
    next_id: &mut u64,
) {
    out.push(DesktopTranscriptItem::SystemNotice {
        id: alloc_id(next_id),
        text,
        is_error,
    });
}

fn hydrate_user_message(
    out: &mut Vec<DesktopTranscriptItem>,
    entry: &SessionEntry,
    content: &[ContentBlock],
    next_id: &mut u64,
) {
    let mut text = String::new();
    let mut attachments = Vec::new();

    for block in content {
        match block {
            ContentBlock::Text { text: part } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(part);
            }
            ContentBlock::Image {
                media_type, source, ..
            } => {
                attachments.push(hydrate_image_chip(media_type, source));
            }
            ContentBlock::Document {
                media_type,
                source,
                title,
                ..
            } => {
                attachments.push(hydrate_document_chip(media_type, source, title.as_deref()));
            }
            _ => {}
        }
    }

    if !text.trim().is_empty() || !attachments.is_empty() {
        out.push(DesktopTranscriptItem::UserMessage {
            id: alloc_id(next_id),
            entry_id: Some(entry.id),
            text,
            attachments,
            timestamp_ms: entry.timestamp_ms,
        });
    }
}

fn hydrate_image_chip(media_type: &str, source: &MediaSource) -> UserAttachmentChip {
    let label = media_source_label(source)
        .unwrap_or_else(|| format!("image.{}", mime_extension(media_type, "png")));
    let (byte_len, preview_bytes) = match source {
        MediaSource::Base64 { data } => {
            let approx = source.approx_byte_len();
            if approx <= MAX_INLINE_IMAGE_PREVIEW_BYTES {
                match base64::engine::general_purpose::STANDARD.decode(data) {
                    Ok(bytes) => (bytes.len(), Some(Arc::new(bytes))),
                    Err(_) => (approx, None),
                }
            } else {
                (approx, None)
            }
        }
        MediaSource::BlobRef { byte_len, .. } => (*byte_len, None),
        MediaSource::Url { .. } | _ => (source.approx_byte_len(), None),
    };

    UserAttachmentChip {
        label,
        media_type: media_type.to_owned(),
        byte_len,
        is_image: true,
        preview_bytes,
    }
}

fn hydrate_document_chip(
    media_type: &str,
    source: &MediaSource,
    title: Option<&str>,
) -> UserAttachmentChip {
    let label = title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| media_source_label(source))
        .unwrap_or_else(|| format!("document.{}", mime_extension(media_type, "bin")));

    UserAttachmentChip {
        label,
        media_type: media_type.to_owned(),
        byte_len: source.approx_byte_len(),
        is_image: false,
        preview_bytes: None,
    }
}

fn media_source_label(source: &MediaSource) -> Option<String> {
    match source {
        MediaSource::BlobRef {
            path: Some(raw_path),
            ..
        } => filename_or_raw(raw_path),
        MediaSource::Url { url } => url
            .rsplit('/')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        _ => None,
    }
}

fn filename_or_raw(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_owned)
        .or_else(|| Some(trimmed.to_owned()))
}

fn mime_extension(media_type: &str, fallback: &str) -> String {
    match media_type.to_ascii_lowercase().as_str() {
        "image/png" => "png".to_owned(),
        "image/jpeg" | "image/jpg" => "jpg".to_owned(),
        "image/webp" => "webp".to_owned(),
        "image/gif" => "gif".to_owned(),
        "application/pdf" => "pdf".to_owned(),
        "application/x-ipynb+json" => "ipynb".to_owned(),
        "text/plain" => "txt".to_owned(),
        "text/markdown" => "md".to_owned(),
        _ => fallback.to_owned(),
    }
}

fn infer_mime_type(path: &Path, is_image: bool) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("png") => "image/png".to_owned(),
        Some("jpg" | "jpeg") => "image/jpeg".to_owned(),
        Some("webp") => "image/webp".to_owned(),
        Some("gif") => "image/gif".to_owned(),
        Some("pdf") => "application/pdf".to_owned(),
        Some("ipynb") => "application/x-ipynb+json".to_owned(),
        Some("md" | "markdown") => "text/markdown".to_owned(),
        Some("json") => "application/json".to_owned(),
        _ if is_image => "image/png".to_owned(),
        _ => "application/octet-stream".to_owned(),
    }
}

fn hydrate_assistant_message(
    out: &mut Vec<DesktopTranscriptItem>,
    pending_tools: &mut HashMap<ToolCallId, PendingHydratedTool>,
    turn_usage: &mut HashMap<TurnId, TokenUsage>,
    turn_id: TurnId,
    content: &[ContentBlock],
    usage: TokenUsage,
    next_id: &mut u64,
) {
    turn_usage.entry(turn_id).or_default().accumulate(&usage);

    for block in content {
        match block {
            ContentBlock::Thinking { text, redacted, .. } => {
                if *redacted {
                    out.push(DesktopTranscriptItem::AssistantThinking {
                        id: alloc_id(next_id),
                        turn_id,
                        text: String::new(),
                        redacted: true,
                        collapsed: true,
                    });
                } else if !text.trim().is_empty() {
                    out.push(DesktopTranscriptItem::AssistantThinking {
                        id: alloc_id(next_id),
                        turn_id,
                        text: text.clone(),
                        redacted: false,
                        collapsed: true,
                    });
                }
            }
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                out.push(DesktopTranscriptItem::AssistantText {
                    id: alloc_id(next_id),
                    turn_id,
                    markdown: text.clone(),
                });
            }
            ContentBlock::ToolUse { id, name, input } => {
                pending_tools.insert(
                    id.clone(),
                    PendingHydratedTool {
                        turn_id,
                        tool_name: name.clone(),
                        input: Some(input.clone()),
                    },
                );
            }
            _ => {}
        }
    }
}

fn hydrate_model_change(
    out: &mut Vec<DesktopTranscriptItem>,
    previous: &str,
    current: &str,
    provider: Option<&str>,
    next_id: &mut u64,
) {
    if previous != current {
        push_notice(
            out,
            format!("model: {previous} -> {current}"),
            false,
            next_id,
        );
    } else if let Some(pid) = provider {
        push_notice(out, format!("model: {pid}/{current}"), false, next_id);
    }
}

fn collect_tool_output_blocks(
    blocks: &[ToolOutputBlock],
) -> (String, Option<String>, Option<usize>) {
    let mut full = String::new();
    let mut spill_path: Option<String> = None;
    let mut original_output_bytes: Option<usize> = None;

    for out_block in blocks {
        match out_block {
            ToolOutputBlock::Text { text } => append_output_line(&mut full, text),
            ToolOutputBlock::Image {
                media_type,
                alt_text,
                ..
            } => {
                let note = alt_text
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map_or_else(|| format!("[image: {media_type}]"), str::to_owned);
                append_output_line(&mut full, &note);
            }
            ToolOutputBlock::Resource {
                uri,
                media_type,
                title,
                text,
                ..
            } => {
                let chunk = text
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map_or_else(
                        || {
                            let label = title.as_deref().unwrap_or(uri.as_str());
                            format!("[resource: {label} ({media_type})]")
                        },
                        str::to_owned,
                    );
                append_output_line(&mut full, &chunk);
            }
            ToolOutputBlock::TruncatedNotice {
                original_bytes,
                kept_bytes,
                spill_path: path,
            } => {
                original_output_bytes = Some(*original_bytes);
                if let Some(p) = path {
                    spill_path = Some(p.clone());
                }
                let notice = match path {
                    Some(p) => format!(
                        "[truncated: kept {kept_bytes} of {original_bytes} bytes; full output saved to {p}]"
                    ),
                    None => format!("[truncated: kept {kept_bytes} of {original_bytes} bytes]"),
                };
                append_output_line(&mut full, &notice);
            }
            _ => {}
        }
    }

    (full, spill_path, original_output_bytes)
}

fn hydrate_tool_results(
    out: &mut Vec<DesktopTranscriptItem>,
    pending_tools: &mut HashMap<ToolCallId, PendingHydratedTool>,
    fallback_turn_id: TurnId,
    results: &[ContentBlock],
    next_id: &mut u64,
) {
    for block in results {
        let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } = block
        else {
            continue;
        };

        let (turn_id, tool_name, input) = match pending_tools.remove(tool_use_id) {
            Some(pending) => (pending.turn_id, pending.tool_name, pending.input),
            None => (fallback_turn_id, "tool".to_owned(), None),
        };

        let (full, spill_path, original_output_bytes) = collect_tool_output_blocks(content);
        let summary_target = format_tool_target(&tool_name, input.as_ref());
        let output_preview = first_non_empty_preview(&full);
        let (diff_text, added_lines, removed_lines) = extract_unified_diff(&full)
            .map_or((None, 0, 0), |(diff, added, removed)| {
                (Some(diff), added, removed)
            });
        let has_diff = diff_text.is_some();
        // Avoid storing two full owned copies of a unified diff in both `output` and `diff_text`.
        let output = (!has_diff && !full.trim().is_empty()).then_some(full);
        let trimmed_input = trim_settled_tool_input(input, has_diff);

        let card = ToolCardState {
            item_id: alloc_id(next_id),
            call_id: tool_use_id.clone(),
            turn_id,
            tool_name,
            status: if *is_error {
                ToolStatus::Failed
            } else {
                ToolStatus::Succeeded
            },
            input: trimmed_input,
            raw_args: String::new(),
            summary_target,
            progress_message: None,
            output_preview,
            output,
            diff_text,
            added_lines,
            removed_lines,
            spill_path,
            original_output_bytes,
            expanded: false,
            is_error: *is_error,
        };
        out.push(DesktopTranscriptItem::ToolCall(Box::new(card)));
    }
}

fn append_output_line(buf: &mut String, piece: &str) {
    if !buf.is_empty() {
        buf.push('\n');
    }
    buf.push_str(piece);
}

fn first_non_empty_preview(text: &str) -> Option<String> {
    let first_line = text.lines().find(|line| !line.trim().is_empty())?;
    let collapsed = collapse_whitespace_preview(first_line, MAX_OUTPUT_PREVIEW_CHARS);
    (!collapsed.is_empty()).then_some(collapsed)
}

#[cfg(test)]
mod tests {
    use medal_protocol::{PolicyMode, ReasoningEffort, ThinkingConfig};
    use serde_json::json;

    use super::*;
    use crate::runtime::protocol::ClipboardImageData;

    #[test]
    fn formats_concise_tool_headers_and_targets() {
        assert_eq!(
            format_tool_header("edit_file", Some(&json!({"path": "src/main.rs"}))),
            "edit_file src/main.rs"
        );
        assert_eq!(
            format_tool_header("shell_exec", Some(&json!({"command": "cargo test"}))),
            "shell_exec cargo test"
        );
        assert_eq!(
            format_tool_header(
                "read_file",
                Some(&json!({"path": "src/lib.rs", "start_line": 1, "end_line": 50}))
            ),
            "read_file src/lib.rs:1-50"
        );
        assert_eq!(
            format_tool_header(
                "read_file",
                Some(&json!({"path": "src/lib.rs", "start_line": 25}))
            ),
            "read_file src/lib.rs:25+"
        );
        assert_eq!(
            format_tool_header(
                "multi_edit",
                Some(&json!({"path": "src/app.rs", "edits": [{}, {}]}))
            ),
            "multi_edit src/app.rs (2 edits)"
        );
        assert_eq!(
            format_tool_header(
                "grep",
                Some(&json!({"pattern": "SessionModel", "path": "desktop"}))
            ),
            "grep \"SessionModel\" in desktop"
        );
        assert_eq!(
            format_tool_header(
                "todo_write",
                Some(&json!({"items": [
                    {"id": "1", "content": "A", "status": "completed"},
                    {"id": "2", "content": "B", "status": "in_progress"}
                ]}))
            ),
            "todo_write 1/2 done"
        );
        assert_eq!(format_tool_header("unknown_tool", None), "unknown_tool");
    }

    #[test]
    fn extracts_unified_diff_and_ignores_shell_section_markers() {
        let shell_out = "--- stdout ---\nhello world\n--- stderr ---\nwarning\n";
        assert!(extract_unified_diff(shell_out).is_none());

        let edit_out = "\
applied 1 edit(s) to 'src/main.rs':
--- src/main.rs
+++ src/main.rs
@@ -1,4 +1,5 @@
 fn main() {
-    println!(\"old\");
+    println!(\"new\");
+    println!(\"extra\");
 }";
        let (diff, added, removed) = extract_unified_diff(edit_out).expect("diff extracted");
        assert!(diff.starts_with("--- src/main.rs"));
        assert_eq!(added, 2);
        assert_eq!(removed, 1);

        let hunk_with_triple_dash = "\
--- a/doc.md
+++ b/doc.md
@@ -1,3 +1,3 @@
 keep
----
-old
+++added
+new";
        let (_, added, removed) = extract_unified_diff(hunk_with_triple_dash).expect("diff");
        assert_eq!(added, 2);
        assert_eq!(removed, 2);
    }

    #[test]
    fn hydrates_user_messages_with_images_documents_and_attachment_only() {
        let png_bytes = vec![0x89, 0x50, 0x4E, 0x47];
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(&png_bytes);

        let user_mixed = SessionEntry::new(
            None,
            2_000,
            EntryPayload::UserMessage {
                content: vec![
                    ContentBlock::text("Please fix this bug"),
                    ContentBlock::image_base64("image/png", png_b64),
                    ContentBlock::Document {
                        media_type: "application/pdf".to_owned(),
                        source: MediaSource::BlobRef {
                            blob_id: "abc".to_owned(),
                            byte_len: 4096,
                            path: Some("/repo/spec.pdf".to_owned()),
                        },
                        title: Some("spec.pdf".to_owned()),
                        extracted_text: None,
                    },
                ],
            },
        );
        let user_attachment_only = SessionEntry::new(
            Some(user_mixed.id),
            2_100,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::Image {
                    media_type: "image/jpeg".to_owned(),
                    source: MediaSource::Url {
                        url: "https://example.com/shots/fail.jpg".to_owned(),
                    },
                    detail: None,
                }],
            },
        );
        let user_blank = SessionEntry::new(
            Some(user_attachment_only.id),
            2_200,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("   \n\t ")],
            },
        );

        let items = hydrate_entries(&[user_mixed, user_attachment_only, user_blank], None);
        assert_eq!(items.len(), 2);

        match &items[0] {
            DesktopTranscriptItem::UserMessage {
                text,
                attachments,
                timestamp_ms,
                ..
            } => {
                assert_eq!(text, "Please fix this bug");
                assert_eq!(*timestamp_ms, 2_000);
                assert_eq!(attachments.len(), 2);
                assert!(attachments[0].is_image);
                assert_eq!(attachments[0].preview_bytes.as_deref(), Some(&png_bytes));
                assert!(!attachments[1].is_image);
                assert_eq!(attachments[1].label, "spec.pdf");
                assert_eq!(attachments[1].byte_len, 4096);
            }
            other => panic!("expected UserMessage, got {other:?}"),
        }

        match &items[1] {
            DesktopTranscriptItem::UserMessage {
                text, attachments, ..
            } => {
                assert_eq!(text, "");
                assert_eq!(attachments.len(), 1);
                assert_eq!(attachments[0].label, "fail.jpg");
                assert!(attachments[0].is_image);
            }
            other => panic!("expected attachment-only UserMessage, got {other:?}"),
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn hydrates_assistant_thinking_tools_diff_spill_and_multistep_footer() {
        let turn1 = TurnId::new();
        let edit_call = ToolCallId::new("call_edit").unwrap();
        let shell_call = ToolCallId::new("call_shell").unwrap();

        let step1 = SessionEntry::new(
            None,
            2_500,
            EntryPayload::AssistantMessage {
                turn_id: turn1,
                content: vec![
                    ContentBlock::Thinking {
                        text: "Inspecting code...".to_owned(),
                        signature: Some("sig".to_owned()),
                        redacted: false,
                    },
                    ContentBlock::Thinking {
                        text: String::new(),
                        signature: Some("sig2".to_owned()),
                        redacted: true,
                    },
                    ContentBlock::text("Applying fix now."),
                    ContentBlock::ToolUse {
                        id: edit_call.clone(),
                        name: "edit_file".to_owned(),
                        input: json!({"path": "src/main.rs"}),
                    },
                    ContentBlock::ToolUse {
                        id: shell_call.clone(),
                        name: "shell_exec".to_owned(),
                        input: json!({"command": "cargo test"}),
                    },
                ],
                usage: TokenUsage {
                    input_tokens: 1_000,
                    output_tokens: 200,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::ToolUse,
            },
        );
        let results = SessionEntry::new(
            Some(step1.id),
            3_000,
            EntryPayload::ToolResults {
                turn_id: turn1,
                results: vec![
                    ContentBlock::tool_result_text(
                        edit_call.clone(),
                        "applied 1 edit(s) to 'src/main.rs':\n--- src/main.rs\n+++ src/main.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n",
                        false,
                    ),
                    ContentBlock::ToolResult {
                        tool_use_id: shell_call.clone(),
                        content: vec![
                            ToolOutputBlock::text("test failed"),
                            ToolOutputBlock::TruncatedNotice {
                                original_bytes: 50_000,
                                kept_bytes: 1_024,
                                spill_path: Some("/tmp/spill-shell.log".to_owned()),
                            },
                        ],
                        is_error: true,
                    },
                ],
                delegated_usage: TokenUsage::default(),
            },
        );
        let step2 = SessionEntry::new(
            Some(results.id),
            3_500,
            EntryPayload::AssistantMessage {
                turn_id: turn1,
                content: vec![ContentBlock::text("All done.")],
                usage: TokenUsage {
                    input_tokens: 500,
                    output_tokens: 100,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                },
                stop_reason: StopReason::EndTurn,
            },
        );

        let pricing = Some(ModelPricing {
            input_per_mtok: 3.0,
            output_per_mtok: 15.0,
            cache_read_per_mtok: None,
            cache_write_per_mtok: None,
        });
        let items = hydrate_entries(&[step1, results, step2], pricing);

        assert!(matches!(
            &items[0],
            DesktopTranscriptItem::AssistantThinking {
                text,
                redacted: false,
                collapsed: true,
                ..
            } if text == "Inspecting code..."
        ));
        assert!(matches!(
            &items[1],
            DesktopTranscriptItem::AssistantThinking {
                redacted: true,
                collapsed: true,
                ..
            }
        ));
        assert!(matches!(
            &items[2],
            DesktopTranscriptItem::AssistantText { markdown, .. } if markdown == "Applying fix now."
        ));
        assert!(matches!(
            &items[3],
            DesktopTranscriptItem::ToolCall(card)
                if card.call_id == edit_call
                    && card.status == ToolStatus::Succeeded
                    && card.added_lines == 1
                    && card.removed_lines == 1
                    && card.has_diff()
        ));
        assert!(matches!(
            &items[4],
            DesktopTranscriptItem::ToolCall(card)
                if card.call_id == shell_call
                    && card.status == ToolStatus::Failed
                    && card.is_error
                    && card.spill_path.as_deref() == Some("/tmp/spill-shell.log")
                    && card.original_output_bytes == Some(50_000)
        ));
        assert!(matches!(
            &items[6],
            DesktopTranscriptItem::TurnFooter {
                usage,
                stop_reason: StopReason::EndTurn,
                estimated_cost_usd: Some(_),
                ..
            } if usage.input_tokens == 1_500 && usage.output_tokens == 300
        ));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn hydrates_compaction_pruned_model_mode_thinking_and_rename_notices() {
        let root = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-4".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/repo".to_owned()),
                thinking: None,
                policy_mode: None,
            },
        );
        let compacted = SessionEntry::new(
            Some(root.id),
            2_000,
            EntryPayload::CompactionCheckpoint {
                summary: "Fixed bug in main.rs\nand ran tests.".to_owned(),
                covers_up_to: root.id,
                original_entry_count: 4,
                estimated_tokens: 320,
                usage: TokenUsage::default(),
            },
        );
        let model_and_policy = SessionEntry::new(
            Some(compacted.id),
            2_100,
            EntryPayload::ModelAndPolicyChanged {
                previous: "claude-sonnet-4".to_owned(),
                current: "gpt-6.3".to_owned(),
                provider: Some("openai".to_owned()),
                previous_mode: PolicyMode::Standard,
                current_mode: PolicyMode::AutoEdit,
            },
        );
        let provider_only = SessionEntry::new(
            Some(model_and_policy.id),
            2_150,
            EntryPayload::ModelChanged {
                previous: "gpt-6.3".to_owned(),
                current: "gpt-6.3".to_owned(),
                provider: Some("openrouter".to_owned()),
            },
        );
        let thinking = SessionEntry::new(
            Some(provider_only.id),
            2_200,
            EntryPayload::ThinkingChanged {
                thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            },
        );
        let mode_changed = SessionEntry::new(
            Some(thinking.id),
            2_250,
            EntryPayload::PolicyModeChanged {
                previous: PolicyMode::AutoEdit,
                current: PolicyMode::Plan,
            },
        );
        let renamed = SessionEntry::new(
            Some(mode_changed.id),
            2_300,
            EntryPayload::SessionRenamed {
                title: "Bugfix session".to_owned(),
            },
        );
        let pruned = SessionEntry::new(
            Some(renamed.id),
            2_400,
            EntryPayload::ToolResultsPruned {
                covers_up_to: root.id,
                pruned_count: 2,
                saved_bytes: 20_480,
            },
        );

        let items = hydrate_entries(
            &[
                root,
                compacted,
                model_and_policy,
                provider_only,
                thinking,
                mode_changed,
                renamed,
                pruned,
            ],
            None,
        );
        assert_eq!(items.len(), 8);
        assert!(matches!(
            &items[0],
            DesktopTranscriptItem::CompactionDivider {
                estimated_tokens: 320,
                summary_preview: Some(preview),
                ..
            } if preview == "Fixed bug in main.rs and ran tests."
        ));
        assert!(matches!(
            &items[1],
            DesktopTranscriptItem::SystemNotice { text, .. }
                if text == "model: claude-sonnet-4 -> gpt-6.3"
        ));
        assert!(matches!(
            &items[2],
            DesktopTranscriptItem::SystemNotice { text, .. }
                if text == "policy mode: Standard -> AutoEdit"
        ));
        assert!(matches!(
            &items[3],
            DesktopTranscriptItem::SystemNotice { text, .. }
                if text == "model: openrouter/gpt-6.3"
        ));
        assert!(matches!(
            &items[4],
            DesktopTranscriptItem::SystemNotice { text, .. } if text == "thinking effort: high"
        ));
        assert!(matches!(
            &items[5],
            DesktopTranscriptItem::SystemNotice { text, .. }
                if text == "policy mode: AutoEdit -> Plan"
        ));
        assert!(matches!(
            &items[6],
            DesktopTranscriptItem::SystemNotice { text, .. }
                if text == "session title: Bugfix session"
        ));
        assert!(matches!(
            &items[7],
            DesktopTranscriptItem::SystemNotice { text, .. } if text.contains("20 KB freed")
        ));

        let ids: Vec<u64> = items.iter().map(DesktopTranscriptItem::item_id).collect();
        for pair in ids.windows(2) {
            assert!(pair[0] < pair[1], "IDs must strictly increase: {ids:?}");
        }
    }

    #[test]
    fn converts_attachment_drafts_to_chips() {
        let clipboard_draft = AttachmentDraft::ClipboardImage(ClipboardImageData {
            media_type: "image/png".to_owned(),
            bytes: vec![1, 2, 3],
            suggested_name: "clipboard-1.png".to_owned(),
        });
        let img_chip = attachment_draft_to_chip(&clipboard_draft);
        assert!(img_chip.is_image);
        assert_eq!(img_chip.label, "clipboard-1.png");
        assert_eq!(img_chip.byte_len, 3);
        assert!(img_chip.preview_bytes.is_some());

        let file = AttachmentDraft::File {
            path: std::path::PathBuf::from("/tmp/design.pdf"),
            display_name: "design.pdf".to_owned(),
            byte_len: Some(2048),
            mime_type: None,
        };
        let file_chip = attachment_draft_to_chip(&file);
        assert!(!file_chip.is_image);
        assert_eq!(file_chip.media_type, "application/pdf");
        assert_eq!(file_chip.byte_len, 2048);
    }

    #[test]
    fn enforces_rolling_image_preview_budget_and_deduplicates_diff_and_trims_input() {
        let mut items = vec![
            DesktopTranscriptItem::UserMessage {
                id: 1,
                entry_id: None,
                text: "old screenshot".to_owned(),
                attachments: vec![UserAttachmentChip {
                    label: "old.png".to_owned(),
                    media_type: "image/png".to_owned(),
                    byte_len: 100,
                    is_image: true,
                    preview_bytes: Some(Arc::new(vec![1u8; 100])),
                }],
                timestamp_ms: 1,
            },
            DesktopTranscriptItem::UserMessage {
                id: 2,
                entry_id: None,
                text: "new screenshot".to_owned(),
                attachments: vec![UserAttachmentChip {
                    label: "new.png".to_owned(),
                    media_type: "image/png".to_owned(),
                    byte_len: 100,
                    is_image: true,
                    preview_bytes: Some(Arc::new(vec![2u8; 100])),
                }],
                timestamp_ms: 2,
            },
        ];

        enforce_image_preview_budget(&mut items, 120);
        if let DesktopTranscriptItem::UserMessage { attachments, .. } = &items[0] {
            assert!(attachments[0].preview_bytes.is_none());
            assert_eq!(attachments[0].byte_len, 100);
        }
        if let DesktopTranscriptItem::UserMessage { attachments, .. } = &items[1] {
            assert!(attachments[0].preview_bytes.is_some());
        }

        let big_input = json!({
            "path": "src/big.rs",
            "content": "x".repeat(MAX_SETTLED_INPUT_STRING_BYTES + 2048),
        });
        let trimmed = trim_settled_tool_input(Some(big_input), true).expect("trimmed");
        assert_eq!(trimmed["path"], "src/big.rs");
        assert!(trimmed["content"].as_str().unwrap().contains("[trimmed"));
        assert!(trimmed["content"].as_str().unwrap().len() < 400);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn hydrates_intra_turn_steer_with_single_footer_and_flushes_cancelled_tool_turn() {
        let t_steered = TurnId::new();
        let t_cancelled = TurnId::new();
        let t_next = TurnId::new();
        let c1 = ToolCallId::new("c1").unwrap();
        let c2 = ToolCallId::new("c2").unwrap();

        let entries = vec![
            // Turn 1: Assistant ToolUse -> ToolResults -> intra-turn steer UserMessage -> same turn EndTurn
            SessionEntry::new(
                None,
                10,
                EntryPayload::UserMessage {
                    content: vec![ContentBlock::text("initial prompt")],
                },
            ),
            SessionEntry::new(
                None,
                20,
                EntryPayload::AssistantMessage {
                    turn_id: t_steered,
                    content: vec![ContentBlock::ToolUse {
                        id: c1.clone(),
                        name: "read_file".to_owned(),
                        input: json!({"path": "a.rs"}),
                    }],
                    usage: TokenUsage {
                        input_tokens: 100,
                        output_tokens: 20,
                        ..TokenUsage::default()
                    },
                    stop_reason: StopReason::ToolUse,
                },
            ),
            SessionEntry::new(
                None,
                30,
                EntryPayload::ToolResults {
                    turn_id: t_steered,
                    results: vec![ContentBlock::tool_result_text(c1, "ok", false)],
                    delegated_usage: TokenUsage::default(),
                },
            ),
            SessionEntry::new(
                None,
                40,
                EntryPayload::UserMessage {
                    content: vec![ContentBlock::text("steer mid-turn")],
                },
            ),
            SessionEntry::new(
                None,
                50,
                EntryPayload::AssistantMessage {
                    turn_id: t_steered,
                    content: vec![ContentBlock::text("steered reply")],
                    usage: TokenUsage {
                        input_tokens: 150,
                        output_tokens: 30,
                        ..TokenUsage::default()
                    },
                    stop_reason: StopReason::EndTurn,
                },
            ),
            // Turn 2: Cancelled after ToolUse + ToolResults, followed by Turn 3 UserMessage
            SessionEntry::new(
                None,
                60,
                EntryPayload::UserMessage {
                    content: vec![ContentBlock::text("will cancel")],
                },
            ),
            SessionEntry::new(
                None,
                70,
                EntryPayload::AssistantMessage {
                    turn_id: t_cancelled,
                    content: vec![ContentBlock::ToolUse {
                        id: c2.clone(),
                        name: "read_file".to_owned(),
                        input: json!({"path": "b.rs"}),
                    }],
                    usage: TokenUsage {
                        input_tokens: 80,
                        output_tokens: 10,
                        ..TokenUsage::default()
                    },
                    stop_reason: StopReason::ToolUse,
                },
            ),
            SessionEntry::new(
                None,
                80,
                EntryPayload::ToolResults {
                    turn_id: t_cancelled,
                    results: vec![ContentBlock::tool_result_text(c2, "ok", false)],
                    delegated_usage: TokenUsage::default(),
                },
            ),
            // Turn 3
            SessionEntry::new(
                None,
                90,
                EntryPayload::UserMessage {
                    content: vec![ContentBlock::text("next turn")],
                },
            ),
            SessionEntry::new(
                None,
                100,
                EntryPayload::AssistantMessage {
                    turn_id: t_next,
                    content: vec![ContentBlock::text("done")],
                    usage: TokenUsage {
                        input_tokens: 50,
                        output_tokens: 5,
                        ..TokenUsage::default()
                    },
                    stop_reason: StopReason::EndTurn,
                },
            ),
        ];

        let items = hydrate_entries(&entries, None);
        let footers: Vec<(usize, TurnId, StopReason, u64)> = items
            .iter()
            .enumerate()
            .filter_map(|(ix, item)| match item {
                DesktopTranscriptItem::TurnFooter {
                    turn_id,
                    stop_reason,
                    usage,
                    ..
                } => Some((ix, *turn_id, *stop_reason, usage.input_tokens)),
                _ => None,
            })
            .collect();

        // Steered turn produces exactly ONE footer with merged input_tokens (250).
        assert_eq!(footers.len(), 3, "unexpected footers: {footers:?}");
        assert_eq!(footers[0].1, t_steered);
        assert_eq!(footers[0].2, StopReason::EndTurn);
        assert_eq!(footers[0].3, 250);

        // Cancelled ToolUse turn flushes BEFORE Turn 3's UserMessage.
        let next_user_ix = items
            .iter()
            .position(|item| matches!(item, DesktopTranscriptItem::UserMessage { text, .. } if text == "next turn"))
            .expect("next turn user bubble");
        assert_eq!(footers[1].1, t_cancelled);
        assert_eq!(footers[1].2, StopReason::Cancelled);
        assert!(footers[1].0 < next_user_ix);
        assert_eq!(footers[2].1, t_next);
    }
}
