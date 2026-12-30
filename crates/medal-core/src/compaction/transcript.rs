//! 压缩摘要所需的会话条目格式化、预算截断与 Todo 提取辅助函数。

use std::fmt::Write as _;

use medal_protocol::{ContentBlock, EntryPayload, SessionEntry, ToolOutputBlock};
use tokio_util::sync::CancellationToken;

use crate::context::{TokenEstimator, format_todos_summary};
use crate::error::CoreError;

const MAX_TRANSCRIPT_TEXT_BYTES: usize = 8_000;
const MAX_TRANSCRIPT_INPUT_BYTES: usize = 2_000;
const MAX_TRANSCRIPT_RESULT_BYTES: usize = 4_000;

pub(super) fn extract_latest_todos(entries: &[SessionEntry]) -> Option<String> {
    entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.payload {
            EntryPayload::TodoListUpdated { items } => Some(format_todos_summary(items)),
            _ => None,
        })?
}

pub(super) fn summarize_entry_line(entry: &SessionEntry) -> Option<String> {
    match &entry.payload {
        EntryPayload::UserMessage { content } => {
            let text = first_text_excerpt(content, 120);
            Some(format!("- User: {text}"))
        }
        EntryPayload::AssistantMessage { content, .. } => {
            let text = first_text_excerpt(content, 120);
            let tool_names: Vec<&str> = content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { name, .. } => Some(name.as_str()),
                    _ => None,
                })
                .collect();
            if tool_names.is_empty() {
                Some(format!("- Assistant: {text}"))
            } else {
                Some(format!(
                    "- Assistant: {text} [called tools: {}]",
                    tool_names.join(", ")
                ))
            }
        }
        EntryPayload::ToolResults { results, .. } => {
            let spill_paths: Vec<&str> = results
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolResult { content, .. } => content.iter().find_map(|tb| {
                        if let ToolOutputBlock::TruncatedNotice { spill_path, .. } = tb {
                            spill_path.as_deref()
                        } else {
                            None
                        }
                    }),
                    _ => None,
                })
                .collect();
            if spill_paths.is_empty() {
                Some(format!("- ToolResults: {} result(s)", results.len()))
            } else {
                Some(format!(
                    "- ToolResults: {} result(s) [spills: {}]",
                    results.len(),
                    spill_paths.join(", ")
                ))
            }
        }
        EntryPayload::CompactionCheckpoint { summary, .. } => {
            let excerpt = medal_protocol::collapse_whitespace_preview(summary, 160);
            Some(format!("- PriorSummary: {excerpt}"))
        }
        _ => None,
    }
}

pub(super) fn format_entries_for_model(
    entries: &[SessionEntry],
    max_tokens: u64,
    estimator: &dyn TokenEstimator,
    cancel: &CancellationToken,
) -> Result<String, CoreError> {
    let mut prior_summary = None;
    let mut latest_todos = None;
    let mut rendered_entries = Vec::new();

    for entry in entries {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let (role, blocks) = match &entry.payload {
            EntryPayload::UserMessage { content } => ("USER", content),
            EntryPayload::AssistantMessage { content, .. } => ("ASSISTANT", content),
            EntryPayload::ToolResults { results, .. } => ("TOOLS", results),
            EntryPayload::TodoListUpdated { items } => {
                latest_todos = format_todos_summary(items);
                continue;
            }
            EntryPayload::CompactionCheckpoint { summary, .. } => {
                prior_summary = Some(format!("PRIOR_SUMMARY: {summary}"));
                continue;
            }
            _ => continue,
        };
        let body = render_blocks(blocks);
        if !body.trim().is_empty() {
            rendered_entries.push(format!("{role}: {body}"));
        }
    }

    let mut header = String::new();
    if let Some(prior) = prior_summary {
        let prior = truncate_utf8_head_tail(&prior, 16_000);
        if let Some(bounded) = fit_transcript_line(prior, max_tokens / 3, estimator) {
            header.push_str(&bounded);
            header.push('\n');
        }
    }
    if let Some(todos) = latest_todos {
        let block = format!("ACTIVE_TODOS:\n{todos}");
        if let Some(bounded) = fit_transcript_line(block, max_tokens / 4, estimator) {
            header.push_str(&bounded);
            header.push('\n');
        }
    }

    if rendered_entries.is_empty() && header.trim().is_empty() {
        return Err(CoreError::Config {
            message: "no conversation content to compact".to_owned(),
        });
    }

    append_recent_lines(
        header,
        rendered_entries,
        "... [older transcript entries omitted to fit compaction window] ...",
        max_tokens,
        estimator,
        cancel,
    )
}

pub(super) fn append_recent_lines(
    header: String,
    lines: Vec<String>,
    omission_notice: &str,
    max_tokens: u64,
    estimator: &dyn TokenEstimator,
    cancel: &CancellationToken,
) -> Result<String, CoreError> {
    let budget = max_tokens.max(1);
    let mut effective_header = header;
    let mut used_tokens = estimator.estimate_text(&effective_header);
    // 窄预算下先裁剪过长 header（例如超长 instructions 或 prior summary），绝不因预算紧张报错失败。
    if used_tokens >= budget {
        let header_budget = (budget / 2).max(1);
        effective_header =
            fit_transcript_line(effective_header, header_budget, estimator).unwrap_or_default();
        if !effective_header.is_empty() && !effective_header.ends_with('\n') {
            effective_header.push('\n');
        }
        used_tokens = estimator.estimate_text(&effective_header);
    }

    let omission_tokens = estimator.estimate_text(omission_notice).saturating_add(1);
    let newest_fallback = lines.last().cloned();

    let mut kept_rev = Vec::new();
    let mut omitted = false;
    for (idx, item) in lines.into_iter().enumerate().rev() {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let reserve = if idx > 0 { omission_tokens } else { 0 };
        let remaining = budget
            .saturating_sub(used_tokens)
            .saturating_sub(reserve)
            .saturating_sub(1);
        let item_tokens = estimator.estimate_text(&item);
        if item_tokens > remaining {
            // 单个最新条目超过预算时仍保留首尾，不能只把省略提示发给摘要模型。
            if kept_rev.is_empty() {
                if let Some(fitted) = fit_transcript_line(item, remaining, estimator) {
                    kept_rev.push(fitted);
                    omitted = idx > 0;
                }
            } else {
                omitted = true;
            }
            break;
        }
        used_tokens = used_tokens.saturating_add(item_tokens).saturating_add(1);
        kept_rev.push(item);
    }

    if kept_rev.is_empty() {
        let fallback_source = match (effective_header.trim(), newest_fallback) {
            ("", Some(last)) => last,
            (hdr, Some(last)) => format!("{hdr}\n{last}"),
            (hdr, None) if !hdr.is_empty() => hdr.to_owned(),
            _ => "[context compacted]".to_owned(),
        };
        let minimal = fit_transcript_line(fallback_source, budget, estimator)
            .unwrap_or_else(|| "[context compacted]".to_owned());
        return Ok(minimal);
    }
    let mut out = effective_header;
    if omitted {
        out.push_str(omission_notice);
        out.push('\n');
    }
    for item in kept_rev.into_iter().rev() {
        out.push_str(&item);
        out.push('\n');
    }
    Ok(out)
}

// 同时受 UTF-8 边界和实际估算器约束，允许在极窄预算下收缩至单个字符。
pub(super) fn fit_transcript_line(
    line: String,
    budget: u64,
    estimator: &dyn TokenEstimator,
) -> Option<String> {
    if budget == 0 || line.is_empty() {
        return None;
    }
    if estimator.estimate_text(&line) <= budget {
        return Some(line);
    }
    let mut low = 1usize;
    let mut high = line.len();
    let mut best = None;
    while low <= high {
        let mid = low + (high - low) / 2;
        let candidate = truncate_utf8_head_tail(&line, mid);
        if estimator.estimate_text(&candidate) <= budget {
            if !candidate.is_empty() {
                best = Some(candidate);
            }
            low = mid.saturating_add(1);
        } else {
            let Some(next_high) = mid.checked_sub(1) else {
                break;
            };
            high = next_high;
        }
    }
    best
}

fn render_blocks(blocks: &[ContentBlock]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                parts.push(truncate_utf8_head_tail(text, MAX_TRANSCRIPT_TEXT_BYTES));
            }
            ContentBlock::Image {
                media_type, source, ..
            } => {
                parts.push(format!(
                    "[image: {media_type}, {} bytes]",
                    source.approx_byte_len()
                ));
            }
            ContentBlock::Document {
                media_type,
                title,
                extracted_text,
                source,
            } => {
                let name = title.as_deref().unwrap_or(media_type.as_str());
                if let Some(text) = extracted_text {
                    let excerpt = truncate_utf8_head_tail(text, MAX_TRANSCRIPT_TEXT_BYTES / 2);
                    parts.push(format!("[document {name}: {excerpt}]"));
                } else {
                    parts.push(format!(
                        "[document {name} ({media_type}, {} bytes)]",
                        source.approx_byte_len()
                    ));
                }
            }
            ContentBlock::ToolUse { name, input, .. } => {
                let args = truncate_utf8_head_tail(&input.to_string(), MAX_TRANSCRIPT_INPUT_BYTES);
                parts.push(format!("[tool_use {name}: {args}]"));
            }
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                let mut body = String::new();
                let mut spill_note = String::new();
                for c in content {
                    match c {
                        ToolOutputBlock::Text { text } => {
                            if !body.is_empty() {
                                body.push('\n');
                            }
                            body.push_str(text);
                        }
                        ToolOutputBlock::TruncatedNotice {
                            original_bytes,
                            kept_bytes,
                            spill_path,
                        } => {
                            let _ =
                                write!(spill_note, " [truncated {kept_bytes}/{original_bytes}B");
                            if let Some(path) = spill_path {
                                let _ = write!(spill_note, "; spill_path={path}");
                            }
                            spill_note.push(']');
                        }
                        _ => {}
                    }
                }
                let flag = if *is_error { "ERROR" } else { "OK" };
                let preserved = truncate_utf8_head_tail(&body, MAX_TRANSCRIPT_RESULT_BYTES);
                parts.push(format!("[tool_result {flag}: {preserved}{spill_note}]"));
            }
            _ => {}
        }
    }
    parts.join("\n")
}

fn truncate_utf8_head_tail(text: &str, max_bytes: usize) -> String {
    medal_protocol::truncate_utf8_head_tail(text, max_bytes, "\n... [truncated] ...\n")
}

fn first_text_excerpt(blocks: &[ContentBlock], max_chars: usize) -> String {
    medal_protocol::first_text_preview(blocks, max_chars)
        .unwrap_or_else(|| "(non-text content)".to_owned())
}
