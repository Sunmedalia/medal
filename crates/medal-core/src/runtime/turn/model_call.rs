//! 模型请求投影、前序钩子、指数退避重试与流式响应消费。

use futures::StreamExt;
use medal_protocol::{AgentEvent, StopReason, TurnId};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

use crate::context::{ContextProjector, ProjectedContext};
use crate::error::{CoreError, ProviderError};
use crate::ports::{BoxStream, ModelRequest, ModelStreamEvent, TurnHookAction};
use crate::retry::RetryBackoff;

use super::super::compaction_plan::effective_projection_for_mode;
use super::super::stream::{ModelStepOutcome, StreamAccumulator};
use super::TurnRunner;

impl TurnRunner {
    pub(super) async fn invoke_projected_once<F>(
        &self,
        turn_id: TurnId,
        step_cancel: &CancellationToken,
        can_continue_max_tokens: bool,
        prepared: Option<ModelRequest>,
        decorate_request: &mut F,
    ) -> Result<ModelStepOutcome, CoreError>
    where
        F: FnMut(&mut ModelRequest),
    {
        let mut request = match prepared {
            Some(request) => request,
            None => self.project_current().await?.request,
        };
        decorate_request(&mut request);
        self.run_before_model_hooks(turn_id, &request).await?;
        self.invoke_model_with_retry(turn_id, request, can_continue_max_tokens, step_cancel)
            .await
    }

    pub(super) async fn project_current(&self) -> Result<ProjectedContext, CoreError> {
        let mode = self.pipeline.policy.read().await.mode();
        let live_thinking = self.thinking.read().await.clone();
        let mut base_proj = self.config.projection.clone();
        base_proj.thinking = live_thinking;
        base_proj.usage_anchor_after = *self.usage_anchor_after.read().await;
        let projection = effective_projection_for_mode(&base_proj, mode);
        self.journal
            .with_state(|state| {
                ContextProjector::project(
                    state,
                    &self.pipeline.registry,
                    &self.config.budget,
                    self.estimator.as_ref(),
                    &projection,
                )
            })
            .await
    }

    async fn run_before_model_hooks(
        &self,
        turn_id: TurnId,
        request: &ModelRequest,
    ) -> Result<(), CoreError> {
        for hook in self.hooks.iter() {
            if let TurnHookAction::Block { reason } = hook
                .before_model(self.journal.session_id, turn_id, request)
                .await?
            {
                return Err(CoreError::HookBlocked {
                    hook: hook.name().to_owned(),
                    reason,
                });
            }
        }
        Ok(())
    }

    async fn invoke_model_with_retry(
        &self,
        turn_id: TurnId,
        request: ModelRequest,
        can_continue_max_tokens: bool,
        step_cancel: &CancellationToken,
    ) -> Result<ModelStepOutcome, CoreError> {
        let backoff = RetryBackoff {
            max_retries: self.config.max_provider_retries,
            base_delay: self.config.retry_base_delay,
            max_delay: self.config.max_retry_delay,
        };
        let request = Arc::new(request);
        let mut attempt: u32 = 0;

        loop {
            if step_cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }

            let stream_res = tokio::select! {
                () = step_cancel.cancelled() => return Err(CoreError::Cancelled),
                res = self.provider.stream_shared(Arc::clone(&request)) => res,
            };

            let stream = match stream_res {
                Ok(s) => s,
                Err(err) if err.is_retryable() && attempt < self.config.max_provider_retries => {
                    let delay = backoff.delay_for(attempt, err.retry_after());
                    tracing::warn!(
                        %turn_id,
                        attempt = attempt + 1,
                        max_attempts = self.config.max_provider_retries,
                        delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX),
                        error = %err,
                        "retrying provider stream creation after retryable error"
                    );
                    RetryBackoff::sleep_duration(step_cancel, delay).await?;
                    attempt = attempt.saturating_add(1);
                    continue;
                }
                Err(err) => return Err(CoreError::Provider(err)),
            };

            match self
                .consume_model_stream(turn_id, stream, can_continue_max_tokens, step_cancel)
                .await
            {
                Ok(outcome) => return Ok(outcome),
                Err((CoreError::Provider(err), emitted_any_delta))
                    if err.is_retryable() && attempt < self.config.max_provider_retries =>
                {
                    let delay = backoff.delay_for(attempt, err.retry_after());
                    let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
                    let next_attempt = attempt.saturating_add(1);
                    tracing::warn!(
                        %turn_id,
                        attempt = next_attempt,
                        max_attempts = self.config.max_provider_retries,
                        emitted_any_delta,
                        delay_ms,
                        error = %err,
                        "retrying provider step after mid-stream retryable error"
                    );
                    // 若已向外发射过增量片段，必须在退避重试前发射 StepRetry 通知前端丢弃未落盘缓冲
                    if emitted_any_delta {
                        let _ = self
                            .event_tx
                            .send(AgentEvent::StepRetry {
                                turn_id,
                                attempt: next_attempt,
                                max_attempts: self.config.max_provider_retries,
                                reason: err.to_string(),
                                delay_ms,
                            })
                            .await;
                    }
                    RetryBackoff::sleep_duration(step_cancel, delay).await?;
                    attempt = next_attempt;
                }
                Err((err, _)) => return Err(err),
            }
        }
    }

    async fn consume_model_stream(
        &self,
        turn_id: TurnId,
        mut stream: BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
        can_continue_max_tokens: bool,
        step_cancel: &CancellationToken,
    ) -> Result<ModelStepOutcome, (CoreError, bool)> {
        let mut acc = StreamAccumulator::default();

        loop {
            tokio::select! {
                () = step_cancel.cancelled() => return Err((CoreError::Cancelled, acc.emitted_any_delta)),
                maybe_item = stream.next() => {
                    match maybe_item {
                        None => return Err((CoreError::Provider(ProviderError::StreamInterrupted {
                            message: "stream ended before Done".to_owned(),
                        }), acc.emitted_any_delta)),
                        Some(Err(err)) => return Err((CoreError::Provider(err), acc.emitted_any_delta)),
                        Some(Ok(ModelStreamEvent::Done { stop_reason })) => {
                            if !acc.tool_map.is_empty() {
                                if stop_reason == StopReason::MaxTokens {
                                    // 输出触及 max_tokens 截断：丢弃未闭合或 JSON 不完整的工具调用，
                                    // 通知观测面移除对应占位，并保留完整文本/思考与已完整闭合的工具调用。
                                    let dropped_pairs = acc.drop_incomplete_tool_calls();
                                    let mut dropped_tools = Vec::with_capacity(dropped_pairs.len());
                                    for (call_id, label) in dropped_pairs {
                                        let _ = self
                                            .event_tx
                                            .send(AgentEvent::ModelToolCallDropped {
                                                turn_id,
                                                call_id,
                                            })
                                            .await;
                                        dropped_tools.push(label);
                                    }
                                    if !dropped_tools.is_empty() {
                                        tracing::warn!(
                                            dropped = ?dropped_tools,
                                            remaining = acc.tool_map.len(),
                                            "dropped truncated tool call(s) on StopReason::MaxTokens"
                                        );
                                        if acc.tool_map.is_empty()
                                            && acc.text_buf.trim().is_empty()
                                            && !can_continue_max_tokens
                                        {
                                            let notice = "[Response truncated at max_tokens before tool call completed]";
                                            notice.clone_into(&mut acc.text_buf);
                                            acc.emitted_any_delta = true;
                                            let _ = self
                                                .event_tx
                                                .send(AgentEvent::ModelTextDelta {
                                                    turn_id,
                                                    delta: notice.to_owned(),
                                                })
                                                .await;
                                        }
                                    }
                                    return Ok(acc.finalize(StopReason::MaxTokens, dropped_tools));
                                }

                                let all_complete_valid = acc.all_tool_calls_complete_and_valid();
                                if matches!(
                                    stop_reason,
                                    StopReason::EndTurn | StopReason::StopSequence
                                ) && all_complete_valid
                                {
                                    // 兼容部分网关随完整 tool call 返回 finish_reason: "stop" 的行为
                                    return Ok(acc.finalize(StopReason::ToolUse, Vec::new()));
                                }

                                if acc.tool_map.values().any(|call| !call.ended)
                                    || stop_reason != StopReason::ToolUse
                                {
                                    return Err((
                                        CoreError::Provider(ProviderError::StreamCorrupted {
                                            message: "stream ended with incomplete tool calls"
                                                .to_owned(),
                                        }),
                                        acc.emitted_any_delta,
                                    ));
                                }
                            }
                            return Ok(acc.finalize(stop_reason, Vec::new()));
                        }
                        Some(Ok(evt)) => {
                            let stalled = (self.event_tx.capacity() == 0).then(std::time::Instant::now);
                            acc.apply_event(turn_id, evt, &self.event_tx).await;
                            if let Some(start) = stalled {
                                tracing::debug!(
                                    capacity = self.event_tx.max_capacity(),
                                    elapsed_us = start.elapsed().as_micros(),
                                    "stream event processed with full queue"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
