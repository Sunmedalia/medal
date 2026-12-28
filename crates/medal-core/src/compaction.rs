//! 上下文压缩策略内置实现：确定性无网摘要器与基于 [`ModelProvider`] 的智能摘要器。

use std::fmt::{self, Write as _};
use std::sync::Arc;
use std::time::Duration;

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

const MAX_COMPACTION_RETRIES: usize = 2;
const COMPACTION_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);
const COMPACTION_MAX_RETRY_DELAY: Duration = Duration::from_secs(10);
const MAX_TRANSCRIPT_TEXT_BYTES: usize = 8_000;
const MAX_TRANSCRIPT_INPUT_BYTES: usize = 2_000;
const MAX_TRANSCRIPT_RESULT_CHARS: usize = 600;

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
        let mut header = String::new();

        if let Some(instr) = &request.instructions {
            let trimmed_instr = instr.trim();
            if !trimmed_instr.is_empty() {
                let _ = writeln!(header, "Compaction Focus: {trimmed_instr}");
            }
        }
        let _ = writeln!(
            header,
            "Summary of {} prior entries:",
            request.entries.len()
        );

        let mut prior_line: Option<String> = None;
        let mut tail_lines: Vec<String> = Vec::new();

        for (idx, entry) in request.entries.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            if let Some(line) = summarize_entry_line(entry) {
                if idx == 0 && matches!(entry.payload, EntryPayload::CompactionCheckpoint { .. }) {
                    prior_line = Some(line);
                } else {
                    tail_lines.push(line);
                }
            }
        }

        if let Some(prior) = prior_line
            && let Some(bounded) = fit_transcript_line(prior, max_tokens / 3, &estimator)
        {
            header.push_str(&bounded);
            header.push('\n');
        }
        let summary = append_recent_lines(
            header,
            tail_lines,
            "- ... [older details omitted to fit budget]",
            max_tokens,
            &estimator,
            &cancel,
        )?;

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

        let caps = self.provider.capabilities();
        let cap_max_out = u32::try_from(caps.max_output_tokens).unwrap_or(8_192);
        let max_output = u32::try_from(request.target_max_tokens)
            .unwrap_or(4_096)
            .clamp(256, 8_192)
            .min(cap_max_out);

        let focus = request
            .instructions
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map_or_else(String::new, |s| format!("\nFocus instructions: {s}\n"));

        // 为系统提示词、压缩指令和消息包装预留空间，避免小窗口反而被固定下限撑爆。
        let input_budget = caps.context_window.saturating_sub(u64::from(max_output));
        let overhead = self.estimator.estimate_text(&focus).saturating_add(256);
        let max_transcript_tokens = input_budget
            .saturating_sub(overhead)
            .min((input_budget.saturating_sub(1_024).saturating_mul(3) / 4).max(512));
        let transcript = format_entries_for_model(
            &request.entries,
            max_transcript_tokens,
            self.estimator.as_ref(),
            &cancel,
        )?;
        let prompt = format!(
            "Summarize the following conversation transcript concisely so the agent can continue \
             seamlessly without losing critical file paths, symbol names, decisions, errors, or \
             pending tasks.{focus}\n\nTranscript:\n{transcript}"
        );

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

        let mut attempt = 0usize;
        let trimmed = loop {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }

            let stream_res = tokio::select! {
                () = cancel.cancelled() => return Err(CoreError::Cancelled),
                res = self.provider.stream(model_req.clone()) => res,
            };

            let stream = match stream_res {
                Ok(s) => s,
                Err(err) if err.is_retryable() && attempt < MAX_COMPACTION_RETRIES => {
                    sleep_compaction_backoff(&cancel, attempt, err.retry_after()).await?;
                    attempt += 1;
                    continue;
                }
                Err(err) => return Err(CoreError::Provider(err)),
            };

            match consume_compaction_stream(stream, &cancel).await {
                Ok(text) => break text,
                Err(CoreError::Provider(err))
                    if err.is_retryable() && attempt < MAX_COMPACTION_RETRIES =>
                {
                    sleep_compaction_backoff(&cancel, attempt, err.retry_after()).await?;
                    attempt += 1;
                }
                Err(err) => return Err(err),
            }
        };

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

async fn consume_compaction_stream(
    mut stream: crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
    cancel: &CancellationToken,
) -> Result<String, CoreError> {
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
    Ok(summary.trim().to_owned())
}

async fn sleep_compaction_backoff(
    cancel: &CancellationToken,
    attempt: usize,
    retry_after: Option<Duration>,
) -> Result<(), CoreError> {
    let factor = 1_u32
        .checked_shl(u32::try_from(attempt).unwrap_or(4))
        .unwrap_or(16);
    let delay = retry_after
        .unwrap_or_else(|| COMPACTION_RETRY_BASE_DELAY.saturating_mul(factor))
        .min(COMPACTION_MAX_RETRY_DELAY);
    tokio::select! {
        () = cancel.cancelled() => Err(CoreError::Cancelled),
        () = tokio::time::sleep(delay) => Ok(()),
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

fn format_entries_for_model(
    entries: &[SessionEntry],
    max_tokens: u64,
    estimator: &dyn TokenEstimator,
    cancel: &CancellationToken,
) -> Result<String, CoreError> {
    let mut prior_summary = None;
    let mut rendered_entries = Vec::new();

    for entry in entries {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let (role, blocks) = match &entry.payload {
            EntryPayload::UserMessage { content } => ("USER", content),
            EntryPayload::AssistantMessage { content, .. } => ("ASSISTANT", content),
            EntryPayload::ToolResults { results, .. } => ("TOOLS", results),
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

    append_recent_lines(
        header,
        rendered_entries,
        "... [older transcript entries omitted to fit compaction window] ...",
        max_tokens,
        estimator,
        cancel,
    )
}

fn append_recent_lines(
    header: String,
    lines: Vec<String>,
    omission_notice: &str,
    max_tokens: u64,
    estimator: &dyn TokenEstimator,
    cancel: &CancellationToken,
) -> Result<String, CoreError> {
    let no_content = || CoreError::Config {
        message: "no conversation content fits the compaction budget".to_owned(),
    };
    let mut used_tokens = estimator.estimate_text(&header);
    let omission_tokens = estimator.estimate_text(omission_notice).saturating_add(1);

    let mut kept_rev = Vec::new();
    let mut omitted = false;
    for (idx, item) in lines.into_iter().enumerate().rev() {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let reserve = if idx > 0 { omission_tokens } else { 0 };
        let remaining = max_tokens
            .saturating_sub(used_tokens)
            .saturating_sub(reserve)
            .saturating_sub(1);
        let item_tokens = estimator.estimate_text(&item);
        if item_tokens > remaining {
            // 单个最新条目超过预算时仍保留首尾，不能只把省略提示发给摘要模型。
            if kept_rev.is_empty() {
                kept_rev
                    .push(fit_transcript_line(item, remaining, estimator).ok_or_else(no_content)?);
                omitted = idx > 0;
            } else {
                omitted = true;
            }
            break;
        }
        used_tokens = used_tokens.saturating_add(item_tokens).saturating_add(1);
        kept_rev.push(item);
    }

    if kept_rev.is_empty() {
        return Err(no_content());
    }
    let mut out = header;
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

// 同时受 UTF-8 边界和实际估算器约束。过短的截断可能仅剩角色名和省略标记。
fn fit_transcript_line(
    line: String,
    budget: u64,
    estimator: &dyn TokenEstimator,
) -> Option<String> {
    if estimator.estimate_text(&line) <= budget {
        return Some(line);
    }
    let mut low = 64;
    let mut high = line.len();
    let mut best = None;
    while low < high {
        let mid = low + (high - low) / 2;
        let candidate = truncate_utf8_head_tail(&line, mid);
        if estimator.estimate_text(&candidate) <= budget {
            best = Some(candidate);
            low = mid + 1;
        } else {
            high = mid;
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
            ContentBlock::ToolUse { name, input, .. } => {
                let args = truncate_utf8_head_tail(&input.to_string(), MAX_TRANSCRIPT_INPUT_BYTES);
                parts.push(format!("[tool_use {name}: {args}]"));
            }
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                let mut body = String::new();
                for c in content {
                    if let ToolOutputBlock::Text { text } = c {
                        if !body.is_empty() {
                            body.push('\n');
                        }
                        body.push_str(text);
                    }
                }
                let flag = if *is_error { "ERROR" } else { "OK" };
                parts.push(format!(
                    "[tool_result {flag}: {}]",
                    truncate_chars(&body, MAX_TRANSCRIPT_RESULT_CHARS)
                ));
            }
            _ => {}
        }
    }
    parts.join(" ")
}

fn truncate_utf8_head_tail(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let marker = "\n... [truncated] ...\n";
    let budget = max_bytes.saturating_sub(marker.len());
    if budget < 16 {
        let mut end = max_bytes.min(text.len());
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        return text[..end].to_owned();
    }
    let head_target = (budget * 7) / 10;
    let tail_target = budget.saturating_sub(head_target);

    let mut head_end = head_target.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }

    let mut tail_start = text.len().saturating_sub(tail_target);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    tail_start = tail_start.max(head_end);

    format!("{}{}{}", &text[..head_end], marker, &text[tail_start..])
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
    let mut out = String::new();
    let mut count = 0usize;
    let mut need_space = false;
    let mut truncated = false;

    for ch in input.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                need_space = true;
            }
            continue;
        }
        if need_space {
            if count >= max_chars {
                truncated = true;
                break;
            }
            out.push(' ');
            count += 1;
            need_space = false;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }

    if truncated {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use futures::stream;
    use medal_protocol::{SessionId, StopReason, TokenUsage, TurnId};

    use super::*;
    use crate::ports::ProviderCapabilities;

    type StreamItems = Vec<Result<ModelStreamEvent, ProviderError>>;

    struct StubCompactionProvider {
        caps: ProviderCapabilities,
        responses: Mutex<VecDeque<Result<StreamItems, ProviderError>>>,
        captured_requests: Mutex<Vec<ModelRequest>>,
    }

    #[async_trait]
    impl ModelProvider for StubCompactionProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            self.caps.clone()
        }

        async fn stream(
            &self,
            request: ModelRequest,
        ) -> Result<
            crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
            ProviderError,
        > {
            self.captured_requests.lock().unwrap().push(request);
            let next = self.responses.lock().unwrap().pop_front().unwrap();
            match next {
                Ok(items) => Ok(Box::pin(stream::iter(items))),
                Err(err) => Err(err),
            }
        }
    }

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

    #[tokio::test]
    async fn deterministic_compactor_preserves_newest_entries_under_tight_budget() {
        let mut entries = Vec::new();
        let mut parent = None;
        for idx in 0..8 {
            let e = SessionEntry::new(
                parent,
                idx,
                EntryPayload::UserMessage {
                    content: vec![ContentBlock::text(format!(
                        "step_{idx}_payload_detail_alpha_beta_gamma"
                    ))],
                },
            );
            parent = Some(e.id);
            entries.push(e);
        }

        let res = DeterministicCompactor
            .compact(
                CompactionRequest {
                    session_id: SessionId::new(),
                    model: "test-model".to_owned(),
                    entries,
                    instructions: None,
                    target_max_tokens: 64,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(
            res.summary
                .contains("[older details omitted to fit budget]")
        );
        assert!(res.summary.contains("step_7_payload"));
        assert!(!res.summary.contains("step_0_payload"));
        let omit_pos = res.summary.find("older details omitted").unwrap();
        let newest_pos = res.summary.find("step_7_payload").unwrap();
        assert!(omit_pos < newest_pos);
    }

    #[tokio::test]
    async fn model_compactor_bounds_transcript_and_retries_transient_errors() {
        let provider = Arc::new(StubCompactionProvider {
            caps: ProviderCapabilities {
                context_window: 3_000,
                max_output_tokens: 512,
                ..ProviderCapabilities::default()
            },
            responses: Mutex::new(VecDeque::from([
                Err(ProviderError::Transient {
                    status: Some(503),
                    message: "busy".to_owned(),
                }),
                Ok(vec![
                    Ok(ModelStreamEvent::TextDelta("compacted summary".to_owned())),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ]),
            ])),
            captured_requests: Mutex::new(Vec::new()),
        });

        let mut entries = Vec::new();
        let mut parent = None;
        for idx in 0..10 {
            let e = SessionEntry::new(
                parent,
                idx,
                EntryPayload::UserMessage {
                    content: vec![ContentBlock::text(format!(
                        "msg_{idx} {} end_{idx}",
                        "文".repeat(2_000)
                    ))],
                },
            );
            parent = Some(e.id);
            entries.push(e);
        }

        let compactor = ModelCompactor::new(provider.clone(), Arc::new(HeuristicTokenEstimator));
        let res = compactor
            .compact(
                CompactionRequest {
                    session_id: SessionId::new(),
                    model: "m".to_owned(),
                    entries,
                    instructions: None,
                    target_max_tokens: 1_000,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(res.summary, "compacted summary");
        let captured = provider.captured_requests.lock().unwrap();
        assert_eq!(captured.len(), 2);
        assert_eq!(captured[0].max_tokens, 512);
        let prompt = format!("{:?}", captured[0].messages);
        assert!(prompt.contains("msg_9") && prompt.contains("end_9"));
        assert!(!prompt.contains("msg_8"));
        let req_tokens = HeuristicTokenEstimator.estimate_request(&captured[0]);
        assert!(
            req_tokens < 2_600,
            "expected bounded prompt tokens, got {req_tokens}"
        );
    }

    #[tokio::test]
    async fn deterministic_compactor_keeps_oversized_newest_line() {
        let entry = SessionEntry::new(
            None,
            0,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text(format!(
                    "begin {} end",
                    "文".repeat(100)
                ))],
            },
        );
        let result = DeterministicCompactor
            .compact(
                CompactionRequest {
                    session_id: SessionId::new(),
                    model: "mock".to_owned(),
                    entries: vec![entry],
                    instructions: None,
                    target_max_tokens: 64,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(result.summary.contains("begin") && result.summary.contains("end"));
        assert!(result.estimated_tokens <= 64);
    }

    #[test]
    fn empty_conversation_cannot_produce_a_checkpoint() {
        let entry = SessionEntry::new(
            None,
            0,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("  ")],
            },
        );
        assert!(
            format_entries_for_model(
                &[entry],
                1024,
                &HeuristicTokenEstimator,
                &CancellationToken::new()
            )
            .is_err()
        );
    }
}
