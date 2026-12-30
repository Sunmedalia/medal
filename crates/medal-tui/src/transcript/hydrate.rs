//! 从会话分支恢复展示记录。
use super::{ModelPricing, StopReason, TokenUsage, TranscriptEntry, Value, format_tool_header};
use medal_protocol::{ContentBlock, EntryPayload, ReasoningEffort, SessionEntry};
use std::collections::HashMap;
/// 从持久化活跃分支 [`SessionEntry`] 列表重建 Transcript 历史（用于 `--resume` / `/resume` / `/fork`）。
pub fn hydrate_from_entries(
    entries: &[SessionEntry],
    pricing: Option<ModelPricing>,
) -> Vec<TranscriptEntry> {
    let mut out = Vec::new();
    let mut pending_tools: HashMap<String, (String, Option<Value>)> = HashMap::new();

    for entry in entries {
        match &entry.payload {
            EntryPayload::UserMessage { content } => hydrate_user_message(&mut out, content),
            EntryPayload::AssistantMessage {
                content,
                usage,
                stop_reason,
                ..
            } => {
                hydrate_assistant_message(
                    &mut out,
                    &mut pending_tools,
                    content,
                    *usage,
                    *stop_reason,
                    pricing,
                );
            }
            EntryPayload::ToolResults { results, .. } => {
                hydrate_tool_results(&mut out, &mut pending_tools, results);
            }
            EntryPayload::CompactionCheckpoint {
                estimated_tokens,
                original_entry_count,
                ..
            } => out.push(TranscriptEntry::Notice {
                text: format!(
                    "compacted {original_entry_count} entries (~{estimated_tokens} summary tokens)"
                ),
                is_error: false,
            }),
            EntryPayload::ModelChanged {
                previous,
                current,
                provider,
            }
            | EntryPayload::ModelAndPolicyChanged {
                previous,
                current,
                provider,
                ..
            } => {
                if previous != current {
                    out.push(TranscriptEntry::Notice {
                        text: format!("model: {previous} -> {current}"),
                        is_error: false,
                    });
                } else if let Some(pid) = provider {
                    out.push(TranscriptEntry::Notice {
                        text: format!("model: {pid}/{current}"),
                        is_error: false,
                    });
                }
                if let EntryPayload::ModelAndPolicyChanged {
                    previous_mode,
                    current_mode,
                    ..
                } = &entry.payload
                {
                    out.push(TranscriptEntry::Notice {
                        text: format!("policy mode: {previous_mode:?} -> {current_mode:?}"),
                        is_error: false,
                    });
                }
            }
            EntryPayload::ThinkingChanged { thinking } => {
                let desc = thinking.effort.map_or("disabled", ReasoningEffort::as_str);
                out.push(TranscriptEntry::Notice {
                    text: format!("thinking effort: {desc}"),
                    is_error: false,
                });
            }
            EntryPayload::PolicyModeChanged { previous, current } => {
                out.push(TranscriptEntry::Notice {
                    text: format!("policy mode: {previous:?} -> {current:?}"),
                    is_error: false,
                });
            }
            EntryPayload::SessionRenamed { title } => out.push(TranscriptEntry::Notice {
                text: format!("session title: {title}"),
                is_error: false,
            }),
            _ => {}
        }
    }
    out
}

fn hydrate_user_message(out: &mut Vec<TranscriptEntry>, content: &[ContentBlock]) {
    let mut text = String::new();
    for block in content {
        if let ContentBlock::Text { text: t } = block {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(t);
        }
    }
    if !text.trim().is_empty() {
        out.push(TranscriptEntry::UserMessage {
            text,
            attachments: Vec::new(),
        });
    }
}

fn hydrate_assistant_message(
    out: &mut Vec<TranscriptEntry>,
    pending_tools: &mut HashMap<String, (String, Option<Value>)>,
    content: &[ContentBlock],
    usage: TokenUsage,
    stop_reason: StopReason,
    pricing: Option<ModelPricing>,
) {
    for block in content {
        match block {
            ContentBlock::Thinking { text, redacted, .. }
                if !*redacted && !text.trim().is_empty() =>
            {
                out.push(TranscriptEntry::Thinking {
                    line_count: text.lines().count().max(1),
                    text: text.clone(),
                    duration_ms: 0,
                });
            }
            ContentBlock::Text { text } if !text.trim().is_empty() => {
                out.push(TranscriptEntry::AssistantMarkdown {
                    markdown: text.clone(),
                });
            }
            ContentBlock::ToolUse { id, name, input } => {
                pending_tools.insert(id.to_string(), (name.clone(), Some(input.clone())));
            }
            _ => {}
        }
    }
    if stop_reason != StopReason::ToolUse {
        let estimated_cost_usd = pricing.map(|p| p.estimate_cost_usd(usage));
        out.push(TranscriptEntry::TurnSummary {
            stop_reason,
            usage,
            duration_ms: 0,
            estimated_cost_usd,
        });
    }
}

fn hydrate_tool_results(
    out: &mut Vec<TranscriptEntry>,
    pending_tools: &mut HashMap<String, (String, Option<Value>)>,
    results: &[ContentBlock],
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
        let call_id = tool_use_id.to_string();
        let (tool_name, input) = pending_tools
            .remove(&call_id)
            .unwrap_or_else(|| ("tool".to_owned(), None));
        let header_summary = format_tool_header(&tool_name, input.as_ref());
        let mut full = String::new();
        let mut captured_spill: Option<String> = None;
        let mut captured_orig_bytes: Option<usize> = None;
        for out_blk in content {
            match out_blk {
                medal_protocol::ToolOutputBlock::Text { text } => {
                    if !full.is_empty() {
                        full.push('\n');
                    }
                    full.push_str(text);
                }
                medal_protocol::ToolOutputBlock::TruncatedNotice {
                    original_bytes,
                    kept_bytes,
                    spill_path,
                } => {
                    captured_orig_bytes = Some(*original_bytes);
                    if let Some(p) = spill_path {
                        captured_spill = Some(p.clone());
                    }
                    if !full.is_empty() {
                        full.push('\n');
                    }
                    let notice = match spill_path {
                        Some(path) => format!(
                            "[truncated: kept {kept_bytes} of {original_bytes} bytes; full output saved to {path}]"
                        ),
                        None => {
                            format!("[truncated: kept {kept_bytes} of {original_bytes} bytes]")
                        }
                    };
                    full.push_str(&notice);
                }
                _ => {}
            }
        }
        let preview = full.lines().next().unwrap_or("").to_owned();
        out.push(TranscriptEntry::ToolExecution {
            call_id,
            tool_name,
            header_summary,
            input,
            output_preview: preview,
            full_output: (!full.trim().is_empty()).then_some(full),
            spill_path: captured_spill,
            original_output_bytes: captured_orig_bytes,
            loaded_spill_output: None,
            is_error: *is_error,
            duration_ms: 0,
        });
    }
}
