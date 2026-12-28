//! 上下文压缩策略内置实现：确定性无网摘要器与基于 [`ModelProvider`] 的智能摘要器。

use std::fmt::{self, Write as _};
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use medal_protocol::{ContentBlock, EntryPayload, Message, SessionEntry, ToolOutputBlock};
use tokio_util::sync::CancellationToken;

use crate::context::{HeuristicTokenEstimator, TokenEstimator};
use crate::error::{CoreError, ProviderError};
use crate::ports::{
    CacheTtl, CompactionRequest, CompactionResult, CompactionStrategy, ModelProvider, ModelRequest,
    ModelStreamEvent, ThinkingConfig,
};

/// 零网络、确定性上下文压缩器：按预算提炼各轮核心事实，适用于离线环境与回放单测。
#[derive(Debug, Clone, Copy, Default)]
pub struct DeterministicCompactor;

#[async_trait]
impl CompactionStrategy for DeterministicCompactor {
    async fn compact(
        &self,
        request: CompactionRequest,
        cancel: CancellationToken,
    ) -> Result<CompactionResult, CoreError> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }

        let estimator = HeuristicTokenEstimator;
        let max_tokens = request.target_max_tokens.max(64);
        let mut summary = String::new();

        if let Some(instr) = &request.instructions {
            let _ = writeln!(summary, "Compaction Focus: {}", instr.trim());
        }
        let _ = writeln!(
            summary,
            "Summary of {} prior entries:",
            request.entries.len()
        );

        for entry in &request.entries {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            if let Some(line) = summarize_entry_line(entry) {
                let candidate_tokens =
                    estimator.estimate_text(&summary) + estimator.estimate_text(&line) + 2;
                if candidate_tokens > max_tokens {
                    let _ = writeln!(summary, "- ... [older details omitted to fit budget]");
                    break;
                }
                summary.push_str(&line);
                summary.push('\n');
            }
        }

        let estimated_tokens = estimator.estimate_text(&summary);
        Ok(CompactionResult {
            summary: summary.trim().to_owned(),
            estimated_tokens,
        })
    }
}

/// 基于 [`ModelProvider`] 生成高质量自然语言压缩摘要的生产级压缩策略。
#[derive(Clone)]
pub struct ModelCompactor {
    provider: Arc<dyn ModelProvider>,
    estimator: Arc<dyn TokenEstimator>,
}

impl fmt::Debug for ModelCompactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelCompactor").finish_non_exhaustive()
    }
}

impl ModelCompactor {
    /// 构造模型驱动压缩器。
    pub fn new(provider: Arc<dyn ModelProvider>, estimator: Arc<dyn TokenEstimator>) -> Self {
        Self {
            provider,
            estimator,
        }
    }
}

#[async_trait]
impl CompactionStrategy for ModelCompactor {
    async fn compact(
        &self,
        request: CompactionRequest,
        cancel: CancellationToken,
    ) -> Result<CompactionResult, CoreError> {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }

        let transcript = format_entries_for_model(&request.entries);
        let focus = request
            .instructions
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map_or_else(String::new, |s| format!("\nFocus instructions: {s}\n"));

        let prompt = format!(
            "Summarize the following conversation transcript concisely so the agent can continue \
             seamlessly without losing critical file paths, symbol names, decisions, errors, or \
             pending tasks.{focus}\n\nTranscript:\n{transcript}"
        );

        let max_output = u32::try_from(request.target_max_tokens)
            .unwrap_or(4_096)
            .clamp(256, 8_192);

        let model_req = ModelRequest {
            model: request.model,
            system_prompt: "You are a precise context compaction summarizer. Preserve concrete facts, file paths, identifiers, and unresolved work.".to_owned(),
            messages: vec![Message::user_text(prompt)],
            tools: Vec::new(),
            max_tokens: max_output,
            temperature: None,
            thinking: ThinkingConfig::disabled(),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };

        let mut stream = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = self.provider.stream(model_req) => res?,
        };

        let mut summary = String::new();
        loop {
            tokio::select! {
                () = cancel.cancelled() => return Err(CoreError::Cancelled),
                maybe_item = stream.next() => {
                    match maybe_item {
                        Some(Ok(ModelStreamEvent::TextDelta(delta))) => summary.push_str(&delta),
                        Some(Ok(ModelStreamEvent::Done { .. })) => break,
                        None => return Err(CoreError::Provider(ProviderError::StreamCorrupted {
                            message: "compaction stream ended before Done".to_owned(),
                        })),
                        Some(Ok(_)) => {}
                        Some(Err(err)) => return Err(CoreError::Provider(err)),
                    }
                }
            }
        }

        let trimmed = summary.trim().to_owned();
        if trimmed.is_empty() {
            return Err(CoreError::Provider(ProviderError::StreamCorrupted {
                message: "empty compaction summary".to_owned(),
            }));
        }
        let estimated_tokens = self.estimator.estimate_text(&trimmed);
        Ok(CompactionResult {
            summary: trimmed,
            estimated_tokens,
        })
    }
}

fn summarize_entry_line(entry: &SessionEntry) -> Option<String> {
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
            Some(format!("- ToolResults: {} result(s)", results.len()))
        }
        EntryPayload::CompactionCheckpoint { summary, .. } => {
            let excerpt = truncate_chars(summary, 160);
            Some(format!("- PriorSummary: {excerpt}"))
        }
        _ => None,
    }
}

fn format_entries_for_model(entries: &[SessionEntry]) -> String {
    let mut out = String::new();
    for entry in entries {
        match &entry.payload {
            EntryPayload::UserMessage { content } => {
                let _ = writeln!(out, "USER: {}", render_blocks(content));
            }
            EntryPayload::AssistantMessage { content, .. } => {
                let _ = writeln!(out, "ASSISTANT: {}", render_blocks(content));
            }
            EntryPayload::ToolResults { results, .. } => {
                let _ = writeln!(out, "TOOLS: {}", render_blocks(results));
            }
            EntryPayload::CompactionCheckpoint { summary, .. } => {
                let _ = writeln!(out, "PRIOR_SUMMARY: {summary}");
            }
            _ => {}
        }
    }
    out
}

fn render_blocks(blocks: &[ContentBlock]) -> String {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => parts.push(text.clone()),
            ContentBlock::ToolUse { name, input, .. } => {
                parts.push(format!("[tool_use {name}: {input}]"));
            }
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                let mut body = String::new();
                for c in content {
                    if let ToolOutputBlock::Text { text } = c {
                        body.push_str(text);
                    }
                }
                let flag = if *is_error { "ERROR" } else { "OK" };
                parts.push(format!(
                    "[tool_result {flag}: {}]",
                    truncate_chars(&body, 300)
                ));
            }
            _ => {}
        }
    }
    parts.join(" ")
}

fn first_text_excerpt(blocks: &[ContentBlock], max_chars: usize) -> String {
    for block in blocks {
        if let ContentBlock::Text { text } = block {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return truncate_chars(trimmed, max_chars);
            }
        }
    }
    "(non-text content)".to_owned()
}

fn truncate_chars(input: &str, max_chars: usize) -> String {
    let normalized: String = input.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use medal_protocol::{SessionId, StopReason, TokenUsage, TurnId};

    use super::*;

    #[tokio::test]
    async fn deterministic_compactor_respects_budget_and_instructions() {
        let e1 = SessionEntry::new(
            None,
            100,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text(
                    "Please inspect Cargo.toml and fix tests.",
                )],
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            200,
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![ContentBlock::text("Checked Cargo.toml and ran tests.")],
                usage: TokenUsage::default(),
                stop_reason: StopReason::EndTurn,
            },
        );

        let res = DeterministicCompactor
            .compact(
                CompactionRequest {
                    session_id: SessionId::new(),
                    model: "test-model".to_owned(),
                    entries: vec![e1, e2],
                    instructions: Some("Keep Cargo.toml details".to_owned()),
                    target_max_tokens: 512,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(res.summary.contains("Keep Cargo.toml details"));
        assert!(res.summary.contains("Cargo.toml"));
        assert!(res.estimated_tokens > 0);
    }
}
