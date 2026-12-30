//! 上下文压缩策略内置实现：确定性无网摘要器与支持 Cache-Warm Fork 压缩的 [`ModelCompactor`]。

use std::fmt::{self, Write as _};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use medal_protocol::{
    ContentBlock, EntryPayload, Message, SessionEntry, StopReason, TokenUsage, ToolOutputBlock,
};
use tokio_util::sync::CancellationToken;

use crate::context::{HeuristicTokenEstimator, TokenEstimator, format_todos_summary};
use crate::error::{CoreError, ProviderError};
use crate::ports::{
    CacheTtl, CompactionCachePrefix, CompactionRequest, CompactionResult, CompactionStrategy,
    ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities, ThinkingConfig,
    ThinkingMode,
};

const MAX_COMPACTION_RETRIES: u32 = 2;
const COMPACTION_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);
const COMPACTION_MAX_RETRY_DELAY: Duration = Duration::from_secs(10);
const MAX_TRANSCRIPT_TEXT_BYTES: usize = 8_000;
const MAX_TRANSCRIPT_INPUT_BYTES: usize = 2_000;
const MAX_TRANSCRIPT_RESULT_BYTES: usize = 4_000;

const STRUCTURED_COMPACTION_GUIDANCE: &str = "\
Summarize the conversation so the engineering agent can resume seamlessly without losing critical facts.
Do NOT call any tools. Output ONLY a concise structured summary using these sections (omit empty bullets):

## Goal & Constraints
- User objective, explicit requirements, and constraints

## Completed Work & Verified Facts
- Confirmed code changes, findings, and directly observed test/command results

## Key Files & Artifacts
- Exact file paths, key symbols, and any spilled tool-output paths (`spill_path`)

## Errors, Blockers & Decisions
- Unresolved errors, rejected approaches, and key design decisions

## Pending Work & Next Steps
- Remaining work in priority order and all active todo items (preserve exact IDs and statuses)";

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
        let mut latest_todos: Option<String> = None;

        for (idx, entry) in request.entries.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }
            if let EntryPayload::TodoListUpdated { items } = &entry.payload {
                latest_todos = format_todos_summary(items);
                continue;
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
        if let Some(todos) = latest_todos {
            let todo_block = format!("Active Todos:\n{todos}");
            if let Some(bounded) = fit_transcript_line(todo_block, max_tokens / 3, &estimator) {
                header.push_str(&bounded);
                header.push('\n');
            }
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
            usage: TokenUsage::default(),
        })
    }
}

/// 基于 [`ModelProvider`] 生成高质量结构化压缩摘要的生产级压缩策略。
///
/// 当 [`CompactionRequest::cached_prefix`] 可用且预算充足时，优先沿用主对话已热的
/// `system_prompt + tools + messages + cache_key` 前缀发起 **Cache-Warm Fork 压缩**（省 5–10×
/// 输入费用并保留完整细节）；若触发溢出、截断或工具调用则透明降级为 Transcript-Mode 压缩。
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

    #[expect(clippy::too_many_arguments, reason = "internal compaction helper")]
    async fn try_cache_warm_compaction(
        &self,
        model: &str,
        prefix: CompactionCachePrefix,
        todos_note: Option<&str>,
        focus: &str,
        max_output: u32,
        caps: &ProviderCapabilities,
        cancel: &CancellationToken,
    ) -> Result<Option<(String, TokenUsage)>, (CoreError, TokenUsage)> {
        let mut messages = prefix.messages;
        let mut prompt = format!("{STRUCTURED_COMPACTION_GUIDANCE}{focus}");
        if let Some(todos) = todos_note {
            prompt.push_str("\n\nActive todo list to preserve:\n");
            prompt.push_str(todos);
        }
        messages.push(Message::user_text(prompt));

        let cap_max_out = u32::try_from(caps.max_output_tokens).unwrap_or(8_192);
        // 保留主对话的 thinking 配置以命中 Anthropic/OpenAI Prompt Cache，同时为思考预算预留足够 max_tokens 余量；
        // 若目标模型不支持思考或输出上限不足以容纳 budget_tokens + 摘要正文，则回退至 Transcript 模式。
        let (warm_thinking, warm_max_tokens) = if prefix.thinking.is_enabled() {
            if caps.supports_thinking {
                let effective_max = match prefix.thinking.mode {
                    ThinkingMode::Budget { budget_tokens } => {
                        let min_required = budget_tokens.saturating_add(512);
                        if cap_max_out < min_required {
                            return Ok(None);
                        }
                        budget_tokens.saturating_add(max_output).min(cap_max_out)
                    }
                    ThinkingMode::Adaptive { .. } => max_output.saturating_mul(2).min(cap_max_out),
                    ThinkingMode::Disabled => max_output,
                };
                (prefix.thinking, effective_max)
            } else {
                (ThinkingConfig::disabled(), max_output)
            }
        } else {
            (ThinkingConfig::disabled(), max_output)
        };

        let warm_req = ModelRequest {
            model: model.to_owned(),
            system_prompt: prefix.system_prompt,
            messages,
            tools: prefix.tools,
            max_tokens: warm_max_tokens,
            temperature: None,
            thinking: warm_thinking,
            enable_prompt_cache: true,
            cache_ttl: prefix.cache_ttl,
            cache_key: prefix.cache_key,
        };

        let est_input = self.estimator.estimate_request(&warm_req);
        if est_input.saturating_add(u64::from(warm_max_tokens)) > caps.context_window {
            return Ok(None);
        }

        match invoke_compaction_with_retry(self.provider.as_ref(), warm_req, cancel).await {
            Ok(outcome) => {
                let acceptable_stop = matches!(
                    outcome.stop_reason,
                    StopReason::EndTurn | StopReason::StopSequence
                );
                if acceptable_stop && !outcome.summary.is_empty() {
                    return Ok(Some((outcome.summary, outcome.usage)));
                }
                tracing::warn!(
                    stop_reason = ?outcome.stop_reason,
                    empty = outcome.summary.is_empty(),
                    "cache-warm compaction returned unusable stop reason; falling back to transcript mode"
                );
                Err((
                    CoreError::Provider(ProviderError::StreamCorrupted {
                        message: format!(
                            "cache-warm compaction stopped with {:?}",
                            outcome.stop_reason
                        ),
                    }),
                    outcome.usage,
                ))
            }
            Err(err) => Err((err, TokenUsage::default())),
        }
    }

    async fn run_transcript_compaction(
        &self,
        model: String,
        entries: &[SessionEntry],
        focus: &str,
        max_output: u32,
        context_window: u64,
        cancel: &CancellationToken,
    ) -> Result<(String, TokenUsage), CoreError> {
        let input_budget = context_window.saturating_sub(u64::from(max_output));
        let overhead = self
            .estimator
            .estimate_text(STRUCTURED_COMPACTION_GUIDANCE)
            .saturating_add(self.estimator.estimate_text(focus))
            .saturating_add(256);
        let max_transcript_tokens = input_budget
            .saturating_sub(overhead)
            .min((input_budget.saturating_sub(1_024).saturating_mul(3) / 4).max(512));
        let transcript = format_entries_for_model(
            entries,
            max_transcript_tokens,
            self.estimator.as_ref(),
            cancel,
        )?;
        let prompt =
            format!("{STRUCTURED_COMPACTION_GUIDANCE}{focus}\n\nTranscript:\n{transcript}");

        let model_req = ModelRequest {
            model,
            system_prompt: "You are a precise context compaction summarizer. Preserve concrete facts, file paths, identifiers, spill paths, and unresolved work.".to_owned(),
            messages: vec![Message::user_text(prompt)],
            tools: Vec::new(),
            max_tokens: max_output,
            temperature: None,
            thinking: ThinkingConfig::disabled(),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };

        let outcome =
            invoke_compaction_with_retry(self.provider.as_ref(), model_req, cancel).await?;
        if matches!(
            outcome.stop_reason,
            StopReason::Refusal | StopReason::ToolUse
        ) {
            return Err(CoreError::Provider(ProviderError::StreamCorrupted {
                message: format!(
                    "compaction summarizer stopped unexpectedly with {:?}",
                    outcome.stop_reason
                ),
            }));
        }
        if outcome.stop_reason == StopReason::MaxTokens {
            tracing::warn!("transcript compaction hit max_tokens; accepting non-empty summary");
        }
        if outcome.summary.is_empty() {
            return Err(CoreError::Provider(ProviderError::StreamCorrupted {
                message: "empty compaction summary".to_owned(),
            }));
        }
        Ok((outcome.summary, outcome.usage))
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
            .map_or_else(String::new, |s| format!("\n\nFocus instructions: {s}"));

        let mut total_usage = TokenUsage::default();
        let todos_note = extract_latest_todos(&request.entries);

        // 1. 优先尝试 Cache-Warm Fork 压缩（复用热缓存前缀，省费且无预截断信息损耗）
        if let Some(prefix) = request.cached_prefix {
            match self
                .try_cache_warm_compaction(
                    &request.model,
                    prefix,
                    todos_note.as_deref(),
                    &focus,
                    max_output,
                    &caps,
                    &cancel,
                )
                .await
            {
                Ok(Some((summary, usage))) => {
                    total_usage.accumulate(&usage);
                    let estimated_tokens = self.estimator.estimate_text(&summary);
                    return Ok(CompactionResult {
                        summary,
                        estimated_tokens,
                        usage: total_usage,
                    });
                }
                Ok(None) => {}
                Err((CoreError::Cancelled, _)) => return Err(CoreError::Cancelled),
                Err((CoreError::Provider(ProviderError::Authentication { message }), _)) => {
                    return Err(CoreError::Provider(ProviderError::Authentication {
                        message,
                    }));
                }
                Err((err, usage)) => {
                    total_usage.accumulate(&usage);
                    tracing::warn!(
                        error = %err,
                        "cache-warm compaction failed; falling back to transcript mode"
                    );
                }
            }
        }

        // 2. Transcript-Mode 压缩（用于应急溢出、大窗口截断或 Cache-Warm 降级兜底）
        let (summary, usage) = self
            .run_transcript_compaction(
                request.model,
                &request.entries,
                &focus,
                max_output,
                caps.context_window,
                &cancel,
            )
            .await?;
        total_usage.accumulate(&usage);

        let estimated_tokens = self.estimator.estimate_text(&summary);
        Ok(CompactionResult {
            summary,
            estimated_tokens,
            usage: total_usage,
        })
    }
}

struct CompactionStreamOutcome {
    summary: String,
    usage: TokenUsage,
    stop_reason: StopReason,
}

async fn invoke_compaction_with_retry(
    provider: &dyn ModelProvider,
    model_req: ModelRequest,
    cancel: &CancellationToken,
) -> Result<CompactionStreamOutcome, CoreError> {
    let mut attempt = 0_u32;
    loop {
        if cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }

        let stream_res = tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            res = provider.stream(model_req.clone()) => res,
        };

        let stream = match stream_res {
            Ok(s) => s,
            Err(err) if err.is_retryable() && attempt < MAX_COMPACTION_RETRIES => {
                sleep_compaction_backoff(cancel, attempt, err.retry_after()).await?;
                attempt += 1;
                continue;
            }
            Err(err) => return Err(CoreError::Provider(err)),
        };

        match consume_compaction_stream(stream, cancel).await {
            Ok(outcome) => return Ok(outcome),
            Err(CoreError::Provider(err))
                if err.is_retryable() && attempt < MAX_COMPACTION_RETRIES =>
            {
                sleep_compaction_backoff(cancel, attempt, err.retry_after()).await?;
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

async fn consume_compaction_stream(
    mut stream: crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
    cancel: &CancellationToken,
) -> Result<CompactionStreamOutcome, CoreError> {
    let mut summary = String::new();
    let mut usage = TokenUsage::default();
    let stop_reason = loop {
        tokio::select! {
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            maybe_item = stream.next() => {
                match maybe_item {
                    Some(Ok(ModelStreamEvent::TextDelta(delta))) => summary.push_str(&delta),
                    Some(Ok(ModelStreamEvent::Usage(u))) => usage.accumulate(&u),
                    Some(Ok(ModelStreamEvent::Done { stop_reason })) => break stop_reason,
                    None => return Err(CoreError::Provider(ProviderError::StreamInterrupted {
                        message: "compaction stream ended before Done".to_owned(),
                    })),
                    Some(Ok(_)) => {}
                    Some(Err(err)) => return Err(CoreError::Provider(err)),
                }
            }
        }
    };
    Ok(CompactionStreamOutcome {
        summary: summary.trim().to_owned(),
        usage,
        stop_reason,
    })
}

async fn sleep_compaction_backoff(
    cancel: &CancellationToken,
    attempt: u32,
    retry_after: Option<Duration>,
) -> Result<(), CoreError> {
    let backoff = crate::retry::RetryBackoff {
        max_retries: MAX_COMPACTION_RETRIES,
        base_delay: COMPACTION_RETRY_BASE_DELAY,
        max_delay: COMPACTION_MAX_RETRY_DELAY,
    };
    backoff.sleep(cancel, attempt, retry_after).await?;
    Ok(())
}

fn extract_latest_todos(entries: &[SessionEntry]) -> Option<String> {
    entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.payload {
            EntryPayload::TodoListUpdated { items } => Some(format_todos_summary(items)),
            _ => None,
        })?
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

fn format_entries_for_model(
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

fn append_recent_lines(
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
fn fit_transcript_line(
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

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;

    use futures::stream;
    use medal_protocol::{SessionId, StopReason, TokenUsage, ToolCallId, TurnId};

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
                    cached_prefix: None,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(res.summary.contains("Keep Cargo.toml details"));
        assert!(res.summary.contains("Cargo.toml"));
        assert!(res.estimated_tokens > 0);
        assert!(res.usage.is_empty());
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
                    cached_prefix: None,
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
                    Ok(ModelStreamEvent::Usage(TokenUsage {
                        input_tokens: 400,
                        output_tokens: 60,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    })),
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
                    cached_prefix: None,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert_eq!(res.summary, "compacted summary");
        assert_eq!(res.usage.input_tokens, 400);
        assert_eq!(res.usage.output_tokens, 60);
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
    async fn cache_warm_compaction_reuses_hot_prefix() {
        let warm_provider = Arc::new(StubCompactionProvider {
            caps: ProviderCapabilities {
                context_window: 50_000,
                max_output_tokens: 4_096,
                ..ProviderCapabilities::default()
            },
            responses: Mutex::new(VecDeque::from([Ok(vec![
                Ok(ModelStreamEvent::TextDelta(
                    "## Goal & Constraints\n- Ship phase 2".to_owned(),
                )),
                Ok(ModelStreamEvent::Usage(TokenUsage {
                    input_tokens: 120,
                    output_tokens: 55,
                    cache_read_tokens: 9_800,
                    cache_write_tokens: 0,
                })),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])])),
            captured_requests: Mutex::new(Vec::new()),
        });

        let entry = SessionEntry::new(
            None,
            1,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("ship phase 2")],
            },
        );
        let prefix = CompactionCachePrefix {
            system_prompt: "MAIN_SYSTEM_PROMPT".to_owned(),
            tools: Vec::new(),
            messages: vec![Message::user_text("ship phase 2")],
            thinking: ThinkingConfig::disabled(),
            cache_ttl: CacheTtl::Extended,
            cache_key: Some("medal-session-test".to_owned()),
        };

        let compactor =
            ModelCompactor::new(warm_provider.clone(), Arc::new(HeuristicTokenEstimator));
        let res = compactor
            .compact(
                CompactionRequest {
                    session_id: SessionId::new(),
                    model: "claude-sonnet-5-6".to_owned(),
                    entries: vec![entry],
                    instructions: None,
                    target_max_tokens: 2_048,
                    cached_prefix: Some(prefix),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(res.summary.contains("Ship phase 2"));
        assert_eq!(res.usage.cache_read_tokens, 9_800);
        let warm_reqs = warm_provider.captured_requests.lock().unwrap();
        assert_eq!(warm_reqs.len(), 1);
        assert_eq!(warm_reqs[0].system_prompt, "MAIN_SYSTEM_PROMPT");
        assert!(warm_reqs[0].enable_prompt_cache);
        assert_eq!(warm_reqs[0].cache_ttl, CacheTtl::Extended);
        assert_eq!(
            warm_reqs[0].cache_key.as_deref(),
            Some("medal-session-test")
        );
        assert_eq!(warm_reqs[0].messages.len(), 2);
    }

    #[tokio::test]
    async fn cache_warm_max_tokens_falls_back_to_transcript_and_preserves_spill_path() {
        let entry = SessionEntry::new(
            None,
            1,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("ship phase 2")],
            },
        );
        let prefix = CompactionCachePrefix {
            system_prompt: "MAIN_SYSTEM_PROMPT".to_owned(),
            tools: Vec::new(),
            messages: vec![Message::user_text("ship phase 2")],
            thinking: ThinkingConfig::disabled(),
            cache_ttl: CacheTtl::Extended,
            cache_key: Some("medal-session-test".to_owned()),
        };
        let fallback_provider = Arc::new(StubCompactionProvider {
            caps: ProviderCapabilities {
                context_window: 50_000,
                max_output_tokens: 4_096,
                ..ProviderCapabilities::default()
            },
            responses: Mutex::new(VecDeque::from([
                Ok(vec![
                    Ok(ModelStreamEvent::TextDelta("cut off...".to_owned())),
                    Ok(ModelStreamEvent::Usage(TokenUsage {
                        input_tokens: 50,
                        output_tokens: 200,
                        cache_read_tokens: 4_000,
                        cache_write_tokens: 0,
                    })),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::MaxTokens,
                    }),
                ]),
                Ok(vec![
                    Ok(ModelStreamEvent::TextDelta(
                        "## Goal & Constraints\n- Fallback complete".to_owned(),
                    )),
                    Ok(ModelStreamEvent::Usage(TokenUsage {
                        input_tokens: 300,
                        output_tokens: 90,
                        cache_read_tokens: 0,
                        cache_write_tokens: 0,
                    })),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    }),
                ]),
            ])),
            captured_requests: Mutex::new(Vec::new()),
        });

        let tr_entry = SessionEntry::new(
            Some(entry.id),
            2,
            EntryPayload::ToolResults {
                turn_id: TurnId::new(),
                results: vec![ContentBlock::ToolResult {
                    tool_use_id: ToolCallId::new("c1").unwrap(),
                    content: vec![
                        ToolOutputBlock::text("line1\nline2\n".repeat(120)),
                        ToolOutputBlock::TruncatedNotice {
                            original_bytes: 50_000,
                            kept_bytes: 32_000,
                            spill_path: Some("/tmp/medal-spill/c1.txt".to_owned()),
                        },
                    ],
                    is_error: false,
                }],
                delegated_usage: TokenUsage::default(),
            },
        );
        let fallback_compactor =
            ModelCompactor::new(fallback_provider.clone(), Arc::new(HeuristicTokenEstimator));
        let outcome = fallback_compactor
            .compact(
                CompactionRequest {
                    session_id: SessionId::new(),
                    model: "claude-sonnet-5-6".to_owned(),
                    entries: vec![entry, tr_entry],
                    instructions: None,
                    target_max_tokens: 2_048,
                    cached_prefix: Some(prefix),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(outcome.summary.contains("Fallback complete"));
        assert_eq!(outcome.usage.input_tokens, 350);
        assert_eq!(outcome.usage.cache_read_tokens, 4_000);
        assert_eq!(outcome.usage.output_tokens, 290);
        let captured_reqs = fallback_provider.captured_requests.lock().unwrap();
        assert_eq!(captured_reqs.len(), 2);
        assert!(!captured_reqs[1].enable_prompt_cache);
        let transcript_dump = format!("{:?}", captured_reqs[1].messages);
        assert!(transcript_dump.contains("spill_path=/tmp/medal-spill/c1.txt"));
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
                    cached_prefix: None,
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

    #[test]
    fn fit_transcript_line_handles_ultra_tight_budgets() {
        let est = HeuristicTokenEstimator;
        // 极窄预算（低于原 64 字节下界）应平滑收缩而非返回 None
        let ascii =
            fit_transcript_line("USER: hello world this is a long line".to_owned(), 4, &est)
                .unwrap();
        assert!(!ascii.is_empty());
        assert!(est.estimate_text(&ascii) <= 4);

        let cjk =
            fit_transcript_line("你好世界这是一段很长的中文对话内容".to_owned(), 2, &est).unwrap();
        assert!(!cjk.is_empty());
        assert!(est.estimate_text(&cjk) <= 2);

        assert!(fit_transcript_line("abc".to_owned(), 0, &est).is_none());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn cache_warm_compaction_preserves_thinking_config_and_active_todos() {
        use medal_protocol::{ReasoningEffort, TodoItem, TodoStatus};

        let warm_provider = Arc::new(StubCompactionProvider {
            caps: ProviderCapabilities {
                context_window: 50_000,
                max_output_tokens: 16_384,
                ..ProviderCapabilities::default()
            },
            responses: Mutex::new(VecDeque::from([Ok(vec![
                Ok(ModelStreamEvent::TextDelta(
                    "## Pending Work & Next Steps\n- Keep todo T1".to_owned(),
                )),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])])),
            captured_requests: Mutex::new(Vec::new()),
        });

        let u1 = SessionEntry::new(
            None,
            1,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("work on tasks")],
            },
        );
        let todo = SessionEntry::new(
            Some(u1.id),
            2,
            EntryPayload::TodoListUpdated {
                items: vec![
                    TodoItem {
                        id: "T1".to_owned(),
                        content: "Fix lexer heredoc".to_owned(),
                        status: TodoStatus::InProgress,
                    },
                    TodoItem {
                        id: "T2".to_owned(),
                        content: "Add regression tests".to_owned(),
                        status: TodoStatus::Pending,
                    },
                ],
            },
        );
        let active_thinking = ThinkingConfig::adaptive(ReasoningEffort::High);
        let prefix = CompactionCachePrefix {
            system_prompt: "SYS".to_owned(),
            tools: Vec::new(),
            messages: vec![Message::user_text("work on tasks")],
            thinking: active_thinking.clone(),
            cache_ttl: CacheTtl::Standard,
            cache_key: Some("k1".to_owned()),
        };

        let compactor =
            ModelCompactor::new(warm_provider.clone(), Arc::new(HeuristicTokenEstimator));
        let _ = compactor
            .compact(
                CompactionRequest {
                    session_id: SessionId::new(),
                    model: "claude-sonnet-5-6".to_owned(),
                    entries: vec![u1.clone(), todo.clone()],
                    instructions: None,
                    target_max_tokens: 2_048,
                    cached_prefix: Some(prefix),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();

        {
            let captured = warm_provider.captured_requests.lock().unwrap();
            assert_eq!(captured.len(), 1);
            assert_eq!(captured[0].thinking, active_thinking);
            assert!(captured[0].max_tokens >= 2_048);
            let prompt_dump = format!("{:?}", captured[0].messages.last());
            assert!(prompt_dump.contains("Fix lexer heredoc"));
            assert!(prompt_dump.contains("Add regression tests"));
        }

        // DeterministicCompactor 与 Transcript 模式也必须保留活跃 todo
        let det = DeterministicCompactor
            .compact(
                CompactionRequest {
                    session_id: SessionId::new(),
                    model: "m".to_owned(),
                    entries: vec![u1.clone(), todo.clone()],
                    instructions: None,
                    target_max_tokens: 512,
                    cached_prefix: None,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(det.summary.contains("Fix lexer heredoc"));
        assert!(det.summary.contains("Add regression tests"));

        let transcript = format_entries_for_model(
            &[u1, todo],
            2_048,
            &HeuristicTokenEstimator,
            &CancellationToken::new(),
        )
        .unwrap();
        assert!(transcript.contains("ACTIVE_TODOS:"));
        assert!(transcript.contains("Fix lexer heredoc"));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn cache_warm_compaction_preserves_thinking_with_budget_headroom_and_falls_back_when_tight()
     {
        let u1 = SessionEntry::new(
            None,
            1,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("summarize session")],
            },
        );

        // 1. Provider 不支持 thinking 时，降级为关闭 thinking 仍可走 cache-warm
        let no_think_provider = Arc::new(StubCompactionProvider {
            caps: ProviderCapabilities {
                context_window: 50_000,
                max_output_tokens: 4_096,
                supports_thinking: false,
                ..ProviderCapabilities::default()
            },
            responses: Mutex::new(VecDeque::from([Ok(vec![
                Ok(ModelStreamEvent::TextDelta("warm summary 1".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])])),
            captured_requests: Mutex::new(Vec::new()),
        });
        let compactor1 =
            ModelCompactor::new(no_think_provider.clone(), Arc::new(HeuristicTokenEstimator));
        let res1 = compactor1
            .compact(
                CompactionRequest {
                    session_id: SessionId::new(),
                    model: "plain-model".to_owned(),
                    entries: vec![u1.clone()],
                    instructions: None,
                    target_max_tokens: 2_048,
                    cached_prefix: Some(CompactionCachePrefix {
                        system_prompt: "SYS".to_owned(),
                        tools: Vec::new(),
                        messages: vec![Message::user_text("summarize session")],
                        thinking: ThinkingConfig::adaptive(medal_protocol::ReasoningEffort::High),
                        cache_ttl: CacheTtl::Standard,
                        cache_key: Some("k1".to_owned()),
                    }),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(res1.summary, "warm summary 1");
        {
            let captured = no_think_provider.captured_requests.lock().unwrap();
            assert_eq!(captured.len(), 1);
            assert!(captured[0].enable_prompt_cache);
            assert!(!captured[0].thinking.is_enabled());
        }

        // 2. Budget 思考模式且 max_output_tokens 充裕：保留原 thinking 配置并自动抬高 max_tokens 给摘要留足余量
        let headroom_provider = Arc::new(StubCompactionProvider {
            caps: ProviderCapabilities {
                context_window: 50_000,
                max_output_tokens: 16_384,
                supports_thinking: true,
                ..ProviderCapabilities::default()
            },
            responses: Mutex::new(VecDeque::from([Ok(vec![
                Ok(ModelStreamEvent::TextDelta("warm summary 2".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])])),
            captured_requests: Mutex::new(Vec::new()),
        });
        let compactor2 =
            ModelCompactor::new(headroom_provider.clone(), Arc::new(HeuristicTokenEstimator));
        let budget_thinking = ThinkingConfig::budget(3_900);
        let res2 = compactor2
            .compact(
                CompactionRequest {
                    session_id: SessionId::new(),
                    model: "claude-sonnet-5-6".to_owned(),
                    entries: vec![u1.clone()],
                    instructions: None,
                    target_max_tokens: 2_048,
                    cached_prefix: Some(CompactionCachePrefix {
                        system_prompt: "SYS".to_owned(),
                        tools: Vec::new(),
                        messages: vec![Message::user_text("summarize session")],
                        thinking: budget_thinking.clone(),
                        cache_ttl: CacheTtl::Standard,
                        cache_key: Some("k2".to_owned()),
                    }),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(res2.summary, "warm summary 2");
        {
            let captured = headroom_provider.captured_requests.lock().unwrap();
            assert_eq!(captured.len(), 1);
            assert!(captured[0].enable_prompt_cache);
            assert_eq!(captured[0].thinking, budget_thinking);
            assert_eq!(captured[0].max_tokens, 3_900 + 2_048);
        }

        // 3. Budget 思考预算接近 cap_max_out 无余量时，干净降级到 transcript compaction（禁用 thinking）
        let tight_budget_provider = Arc::new(StubCompactionProvider {
            caps: ProviderCapabilities {
                context_window: 50_000,
                max_output_tokens: 4_096,
                supports_thinking: true,
                ..ProviderCapabilities::default()
            },
            responses: Mutex::new(VecDeque::from([Ok(vec![
                Ok(ModelStreamEvent::TextDelta(
                    "transcript fallback summary".to_owned(),
                )),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])])),
            captured_requests: Mutex::new(Vec::new()),
        });
        let compactor3 = ModelCompactor::new(
            tight_budget_provider.clone(),
            Arc::new(HeuristicTokenEstimator),
        );
        let res3 = compactor3
            .compact(
                CompactionRequest {
                    session_id: SessionId::new(),
                    model: "claude-sonnet-5-6".to_owned(),
                    entries: vec![u1],
                    instructions: None,
                    target_max_tokens: 2_048,
                    cached_prefix: Some(CompactionCachePrefix {
                        system_prompt: "SYS".to_owned(),
                        tools: Vec::new(),
                        messages: vec![Message::user_text("summarize session")],
                        thinking: ThinkingConfig::budget(3_900),
                        cache_ttl: CacheTtl::Standard,
                        cache_key: Some("k3".to_owned()),
                    }),
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(res3.summary, "transcript fallback summary");
        {
            let captured = tight_budget_provider.captured_requests.lock().unwrap();
            assert_eq!(captured.len(), 1);
            assert!(!captured[0].enable_prompt_cache);
            assert!(!captured[0].thinking.is_enabled());
        }
    }

    #[tokio::test]
    async fn deterministic_compactor_hard_truncates_instead_of_failing_on_narrow_budget() {
        let entry = SessionEntry::new(
            None,
            0,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("word ".repeat(300))],
            },
        );
        // 超长 instructions 使 header 自身就超过 64-token 预算；必须优雅硬截断而非报错
        let res = DeterministicCompactor
            .compact(
                CompactionRequest {
                    session_id: SessionId::new(),
                    model: "mock".to_owned(),
                    entries: vec![entry],
                    instructions: Some("focus ".repeat(400)),
                    target_max_tokens: 64,
                    cached_prefix: None,
                },
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(!res.summary.is_empty());
        assert!(res.estimated_tokens <= 64);
    }
}
