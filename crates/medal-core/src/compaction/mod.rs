//! 上下文压缩策略内置实现：确定性无网摘要器与支持 Cache-Warm Fork 压缩的 [`ModelCompactor`]。

use std::fmt::{self, Write as _};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use medal_protocol::{EntryPayload, Message, SessionEntry, StopReason, TokenUsage};
use tokio_util::sync::CancellationToken;

use crate::context::{HeuristicTokenEstimator, TokenEstimator, format_todos_summary};
use crate::error::{CoreError, ProviderError};
use crate::ports::{
    CacheTtl, CompactionCachePrefix, CompactionRequest, CompactionResult, CompactionStrategy,
    ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities, ThinkingConfig,
    ThinkingMode,
};

mod transcript;

#[cfg(test)]
mod tests;

use transcript::{
    append_recent_lines, extract_latest_todos, fit_transcript_line, format_entries_for_model,
    summarize_entry_line,
};

const MAX_COMPACTION_RETRIES: u32 = 2;
const COMPACTION_RETRY_BASE_DELAY: Duration = Duration::from_millis(250);
const COMPACTION_MAX_RETRY_DELAY: Duration = Duration::from_secs(10);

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
