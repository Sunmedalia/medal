//! 单轮 Turn 推理执行器（`TurnRunner`）：模型流式调用、重试、工具管线与溢出自恢复。

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use medal_protocol::{
    AgentEvent, ContentBlock, EntryId, EntryPayload, ErrorCode, Message, Role, SessionEntry,
    StopReason, ThinkingConfig, TokenUsage, TurnId,
};
use tokio::sync::{Mutex, RwLock, mpsc};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::compaction::DeterministicCompactor;
use crate::context::{
    ContextProjector, TokenEstimator, plan_micro_compaction, project_messages_slice,
    resolve_effective_system_prompt,
};
use crate::error::{CoreError, ProviderError};
use crate::pipeline::ToolPipeline;
use crate::ports::{
    CompactionCachePrefix, CompactionRequest, CompactionStrategy, Hook, ModelProvider,
    ModelRequest, ModelStreamEvent, TurnHookAction,
};
use crate::retry::RetryBackoff;
use crate::state::SessionState;

use super::actor::SessionActor;
use super::compaction_plan::{
    CompactionMode, MIN_KEEP_RECENT_TOOL_STEPS, checkpoint_usage, effective_projection_for_mode,
    map_error_code, plan_compaction,
};
use super::config::RuntimeConfig;
use super::journal::SessionJournal;
use super::stream::{ModelStepOutcome, StreamAccumulator};

// =============================================================================
// 3. 单轮 Turn 推理与工具调度循环（TurnRunner）
// =============================================================================

pub(super) struct TurnRunner {
    pub(super) config: RuntimeConfig,
    pub(super) provider: Arc<dyn ModelProvider>,
    pub(super) compactor: Arc<dyn CompactionStrategy>,
    pub(super) estimator: Arc<dyn TokenEstimator>,
    pub(super) journal: SessionJournal,
    pipeline: ToolPipeline,
    thinking: Arc<RwLock<ThinkingConfig>>,
    usage_anchor_after: Arc<RwLock<Option<EntryId>>>,
    pub(super) hooks: Arc<Vec<Arc<dyn Hook>>>,
    pub(super) steer_queue: Arc<Mutex<VecDeque<Vec<ContentBlock>>>>,
    pub(super) event_tx: mpsc::Sender<AgentEvent>,
    pub(super) cancel: CancellationToken,
}

impl TurnRunner {
    pub(super) fn from_actor(actor: &SessionActor, cancel: CancellationToken) -> Self {
        let pipeline = ToolPipeline {
            session_id: actor.journal.session_id,
            workspace_root: actor.config.workspace_root.clone(),
            is_subagent: actor.config.is_subagent,
            allow_user_questions: actor.config.allow_user_questions,
            sandbox_enabled: actor.config.sandbox_enabled,
            default_tool_timeout: actor.config.default_tool_timeout,
            truncation: actor.config.truncation.clone(),
            registry: Arc::clone(&actor.deps.registry),
            sandbox: Arc::clone(&actor.deps.sandbox),
            policy: Arc::clone(&actor.policy),
            policy_revision: Arc::clone(&actor.policy_revision),
            hooks: Arc::clone(&actor.hooks),
            approvals: actor.approvals.clone(),
            questions: actor.questions.clone(),
            event_tx: actor.event_tx.clone(),
        };

        Self {
            config: actor.config.clone(),
            provider: Arc::clone(&actor.deps.provider),
            compactor: Arc::clone(&actor.deps.compactor),
            estimator: Arc::clone(&actor.deps.estimator),
            journal: actor.journal.clone(),
            pipeline,
            thinking: Arc::clone(&actor.thinking),
            usage_anchor_after: Arc::clone(&actor.usage_anchor_after),
            hooks: Arc::clone(&actor.hooks),
            steer_queue: Arc::clone(&actor.steer_queue),
            event_tx: actor.event_tx.clone(),
            cancel,
        }
    }

    pub(super) async fn execute(
        self,
        turn_id: TurnId,
        initial_prompt: Vec<ContentBlock>,
    ) -> (TokenUsage, StopReason) {
        let session_id = self.journal.session_id;
        let span = tracing::info_span!("turn", session_id = %session_id, turn_id = %turn_id);

        async move {
            let _ = self
                .event_tx
                .send(AgentEvent::TurnStarted { turn_id })
                .await;

            let (total_usage, stop_reason) = self.run_loop(turn_id, initial_prompt).await;

            for hook in self.hooks.iter() {
                if let Err(err) = hook
                    .after_turn(session_id, turn_id, total_usage, stop_reason)
                    .await
                {
                    tracing::warn!(hook = %hook.name(), error = %err, "after_turn hook failed");
                }
            }

            (total_usage, stop_reason)
        }
        .instrument(span)
        .await
    }

    async fn run_loop(
        &self,
        turn_id: TurnId,
        initial_prompt: Vec<ContentBlock>,
    ) -> (TokenUsage, StopReason) {
        let mut total_usage = TokenUsage::default();
        if !self.run_before_turn_hooks(turn_id).await {
            return (total_usage, StopReason::Failed);
        }

        let turn_start = match self
            .journal
            .append_payload(EntryPayload::UserMessage {
                content: initial_prompt,
            })
            .await
        {
            Ok(entry) => entry.id,
            Err(err) => {
                self.emit_turn_error(turn_id, ErrorCode::Store, err.to_string())
                    .await;
                return (total_usage, StopReason::Failed);
            }
        };

        for _step in 0..self.config.max_turn_steps.max(1) {
            if self.cancel.is_cancelled() {
                return (total_usage, StopReason::Cancelled);
            }

            let (outcome, compaction_usage) = match self.run_single_step(turn_id, turn_start).await
            {
                Ok(res) => res,
                Err(CoreError::Cancelled | CoreError::Provider(ProviderError::Cancelled)) => {
                    return (total_usage, StopReason::Cancelled);
                }
                Err(err) => {
                    let code = map_error_code(&err);
                    self.emit_turn_error(turn_id, code, err.to_string()).await;
                    return (total_usage, StopReason::Failed);
                }
            };

            total_usage.accumulate(&compaction_usage);
            total_usage.accumulate(&outcome.usage);

            if outcome.tool_calls.is_empty() {
                // 模型未再发起工具调用，但若用户在运行中插入了 Steer 纠偏，则继续下一轮响应
                let steered = self.drain_steer_messages().await;
                if !steered.is_empty() {
                    if !self.append_steered_messages(turn_id, steered).await {
                        return (total_usage, StopReason::Failed);
                    }
                    continue;
                }
                // 服务端多步暂停（如 Anthropic pause_turn）时自动续跑，受 max_turn_steps 与 cancel 约束
                if outcome.stop_reason == StopReason::PauseTurn {
                    continue;
                }
                return (total_usage, outcome.stop_reason);
            }

            // 执行工具批次（并发只读 + 串行写屏障）
            let (outcomes, failure) = self
                .pipeline
                .execute_batches(
                    turn_id,
                    outcome.tool_calls,
                    &outcome.malformed_inputs,
                    self.cancel.clone(),
                )
                .await;

            // 单写者按确定性顺序持久化审批审计记录、ToolResults（含子代理用量汇总）与 TodoListUpdated
            let delegated_usage = match self.persist_tool_outcomes(turn_id, outcomes).await {
                Ok(usage) => usage,
                Err(err) => {
                    self.emit_turn_error(turn_id, ErrorCode::Store, err.to_string())
                        .await;
                    return (total_usage, StopReason::Failed);
                }
            };
            total_usage.accumulate(&delegated_usage);

            if let Some(err) = failure {
                if matches!(err, CoreError::Cancelled) {
                    return (total_usage, StopReason::Cancelled);
                }
                self.emit_turn_error(turn_id, map_error_code(&err), err.to_string())
                    .await;
                return (total_usage, StopReason::Failed);
            }
            if self.cancel.is_cancelled() {
                return (total_usage, StopReason::Cancelled);
            }

            // 工具结果写完后再追加运行中队列的 Steer 消息，维持合法的 ToolUse -> ToolResult 邻接约束
            let steered = self.drain_steer_messages().await;
            if !self.append_steered_messages(turn_id, steered).await {
                return (total_usage, StopReason::Failed);
            }
        }

        if self.config.synthesize_on_max_steps && !self.cancel.is_cancelled() {
            let synth_usage = self.run_max_steps_synthesis(turn_id).await;
            total_usage.accumulate(&synth_usage);
        }

        (total_usage, StopReason::MaxSteps)
    }

    async fn run_max_steps_synthesis(&self, turn_id: TurnId) -> TokenUsage {
        const SYNTHESIS_PROMPT: &str = "[System notice: Step budget exhausted. Do not call any tools. Synthesize everything you observed into a concise, concrete final report citing file paths, findings, and any remaining gaps.]";

        let Ok(mut projected) = self.project_current().await else {
            return TokenUsage::default();
        };
        // 保留既有 tools 规格以维持 Prompt Cache 前缀稳定并兼容 Anthropic 对历史 tool_use 的校验；
        // 若末尾已是 User 消息（如 ToolResults）则合并为同一条 User 消息避免连续 User 角色冲突。
        match projected.request.messages.last_mut() {
            Some(last) if last.role == Role::User => {
                last.content.push(ContentBlock::text(SYNTHESIS_PROMPT));
            }
            _ => {
                projected
                    .request
                    .messages
                    .push(Message::user_text(SYNTHESIS_PROMPT));
            }
        }

        if self
            .run_before_model_hooks(turn_id, &projected.request)
            .await
            .is_err()
        {
            return TokenUsage::default();
        }

        match self
            .invoke_model_with_retry(turn_id, projected.request)
            .await
        {
            Ok(outcome) => {
                // 总结步不执行任何后续工具调用：过滤潜在的 ToolUse 块以防 DAG 出现悬空调用。
                let safe_blocks: Vec<ContentBlock> = outcome
                    .assistant_blocks
                    .into_iter()
                    .filter(|b| !matches!(b, ContentBlock::ToolUse { .. }))
                    .collect();
                if !safe_blocks.is_empty() {
                    let _ = self
                        .journal
                        .append_payload(EntryPayload::AssistantMessage {
                            turn_id,
                            content: safe_blocks,
                            usage: outcome.usage,
                            stop_reason: StopReason::MaxSteps,
                        })
                        .await;
                }
                outcome.usage
            }
            Err(err) => {
                tracing::warn!(error = %err, "max-steps synthesis step failed; returning partial findings");
                TokenUsage::default()
            }
        }
    }

    async fn run_before_turn_hooks(&self, turn_id: TurnId) -> bool {
        let session_id = self.journal.session_id;
        for hook in self.hooks.iter() {
            match hook.before_turn(session_id, turn_id).await {
                Ok(TurnHookAction::Continue) => {}
                Ok(TurnHookAction::Block { reason }) => {
                    self.emit_turn_error(turn_id, ErrorCode::Policy, reason)
                        .await;
                    return false;
                }
                Err(err) => {
                    self.emit_turn_error(turn_id, ErrorCode::Internal, err.to_string())
                        .await;
                    return false;
                }
            }
        }
        true
    }

    async fn append_steered_messages(
        &self,
        turn_id: TurnId,
        steered: Vec<Vec<ContentBlock>>,
    ) -> bool {
        for content in steered {
            if let Err(err) = self
                .journal
                .append_payload(EntryPayload::UserMessage { content })
                .await
            {
                self.emit_turn_error(turn_id, ErrorCode::Store, err.to_string())
                    .await;
                return false;
            }
        }
        true
    }

    #[allow(clippy::too_many_lines)]
    async fn run_single_step(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
    ) -> Result<(ModelStepOutcome, TokenUsage), CoreError> {
        let mut compaction_usage = TokenUsage::default();
        let mut projected = self.project_current().await?;

        // 两级主动上下文管理：先尝试零 LLM 费用的粘性微压缩，仍超阈值时再触发 Cache-Warm 结构化摘要压缩
        if projected.needs_compaction {
            if let Some(pruned_entry) = self.try_micro_compact().await? {
                self.emit_pruned_event(&pruned_entry).await;
                projected = self.project_current().await?;
            }
            if projected.needs_compaction {
                match self
                    .compact_active_branch(
                        None,
                        CompactionMode::ProactiveKeepTail(turn_start),
                        true,
                        false,
                    )
                    .await
                {
                    Ok(Some(cp)) => {
                        compaction_usage.accumulate(&checkpoint_usage(&cp));
                        self.emit_compacted_event(&cp).await;
                        projected = self.project_current().await?;
                    }
                    Ok(None) => {}
                    Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "proactive compaction failed; continuing turn without compaction"
                        );
                        let _ = self
                            .event_tx
                            .send(AgentEvent::Error {
                                turn_id: None,
                                code: map_error_code(&err),
                                message: format!(
                                    "proactive compaction failed (continuing turn): {err}"
                                ),
                                recoverable: true,
                            })
                            .await;
                    }
                }
            }
        }

        self.run_before_model_hooks(turn_id, &projected.request)
            .await?;

        let outcome = match self
            .invoke_model_with_retry(turn_id, projected.request)
            .await
        {
            Ok(out) => out,
            Err(CoreError::Provider(ProviderError::ContextOverflow { .. })) => {
                // 上游仍然报溢出时：优先保留触发本步的新用户输入或最新工具结果，仅在保留尾部仍溢出时才回退全量压缩
                let head_before = self.journal.with_state(SessionState::head).await;
                let mut preserved_tail = false;
                if let Some(cp) = self
                    .compact_active_branch(
                        None,
                        CompactionMode::OverflowPreserveTail(turn_start),
                        false,
                        true,
                    )
                    .await?
                {
                    if let EntryPayload::CompactionCheckpoint { covers_up_to, .. } = cp.payload {
                        preserved_tail = head_before.is_some_and(|h| covers_up_to != h);
                    }
                    compaction_usage.accumulate(&checkpoint_usage(&cp));
                    self.emit_compacted_event(&cp).await;
                }
                let retry_projected = self.project_current().await?;
                self.run_before_model_hooks(turn_id, &retry_projected.request)
                    .await?;
                match self
                    .invoke_model_with_retry(turn_id, retry_projected.request)
                    .await
                {
                    Ok(out) => out,
                    Err(CoreError::Provider(ProviderError::ContextOverflow { .. }))
                        if preserved_tail =>
                    {
                        if let Some(cp) = self
                            .compact_active_branch(None, CompactionMode::Full, false, true)
                            .await?
                        {
                            compaction_usage.accumulate(&checkpoint_usage(&cp));
                            self.emit_compacted_event(&cp).await;
                        }
                        let full_retry_projected = self.project_current().await?;
                        self.run_before_model_hooks(turn_id, &full_retry_projected.request)
                            .await?;
                        self.invoke_model_with_retry(turn_id, full_retry_projected.request)
                            .await?
                    }
                    Err(err) => return Err(err),
                }
            }
            Err(err) => return Err(err),
        };

        self.journal
            .append_payload(EntryPayload::AssistantMessage {
                turn_id,
                content: outcome.assistant_blocks.clone(),
                usage: outcome.usage,
                stop_reason: outcome.stop_reason,
            })
            .await?;

        Ok((outcome, compaction_usage))
    }

    async fn project_current(&self) -> Result<crate::context::ProjectedContext, CoreError> {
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
    ) -> Result<ModelStepOutcome, CoreError> {
        let mut attempt = 0;
        loop {
            if self.cancel.is_cancelled() {
                return Err(CoreError::Cancelled);
            }

            let stream_res = tokio::select! {
                () = self.cancel.cancelled() => return Err(CoreError::Cancelled),
                res = self.provider.stream(request.clone()) => res,
            };

            let stream = match stream_res {
                Ok(s) => s,
                Err(err) if err.is_retryable() && attempt < self.config.max_provider_retries => {
                    self.sleep_backoff(attempt, err.retry_after()).await?;
                    attempt += 1;
                    continue;
                }
                Err(err) => return Err(CoreError::Provider(err)),
            };

            match self.consume_model_stream(turn_id, stream).await {
                Ok(outcome) => return Ok(outcome),
                Err((CoreError::Provider(err), false))
                    if err.is_retryable() && attempt < self.config.max_provider_retries =>
                {
                    self.sleep_backoff(attempt, err.retry_after()).await?;
                    attempt += 1;
                }
                Err((err, _)) => return Err(err),
            }
        }
    }

    async fn sleep_backoff(
        &self,
        attempt: usize,
        retry_after: Option<Duration>,
    ) -> Result<(), CoreError> {
        let backoff = RetryBackoff {
            max_retries: self.config.max_provider_retries,
            base_delay: self.config.retry_base_delay,
            max_delay: self.config.max_retry_delay,
        };
        backoff.sleep(&self.cancel, attempt, retry_after).await?;
        Ok(())
    }

    async fn consume_model_stream(
        &self,
        turn_id: TurnId,
        mut stream: crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
    ) -> Result<ModelStepOutcome, (CoreError, bool)> {
        let mut acc = StreamAccumulator::default();

        loop {
            tokio::select! {
                () = self.cancel.cancelled() => return Err((CoreError::Cancelled, acc.emitted_any_delta)),
                maybe_item = stream.next() => {
                    match maybe_item {
                        None => return Err((CoreError::Provider(ProviderError::StreamCorrupted {
                            message: "stream ended before Done".to_owned(),
                        }), acc.emitted_any_delta)),
                        Some(Err(err)) => return Err((CoreError::Provider(err), acc.emitted_any_delta)),
                        Some(Ok(ModelStreamEvent::Done { stop_reason })) => {
                            if !acc.tool_map.is_empty() {
                                if stop_reason == StopReason::MaxTokens {
                                    // 输出触及 max_tokens 截断：丢弃未闭合或 JSON 不完整的工具调用，
                                    // 保留完整文本/思考与已完整闭合的工具调用，避免直接杀掉整个 Turn。
                                    let dropped = acc.drop_incomplete_tool_calls();
                                    if dropped > 0 {
                                        tracing::warn!(
                                            dropped,
                                            remaining = acc.tool_map.len(),
                                            "dropped truncated tool call(s) on StopReason::MaxTokens"
                                        );
                                        if acc.tool_map.is_empty() && acc.text_buf.trim().is_empty()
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
                                    return Ok(acc.finalize(StopReason::MaxTokens));
                                }

                                let all_complete_valid = acc.all_tool_calls_complete_and_valid();
                                if matches!(
                                    stop_reason,
                                    StopReason::EndTurn | StopReason::StopSequence
                                ) && all_complete_valid
                                {
                                    // 兼容部分网关随完整 tool call 返回 finish_reason: "stop" 的行为
                                    return Ok(acc.finalize(StopReason::ToolUse));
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
                            return Ok(acc.finalize(stop_reason));
                        }
                        Some(Ok(evt)) => {
                            acc.apply_event(turn_id, evt, &self.event_tx).await;
                        }
                    }
                }
            }
        }
    }

    async fn try_micro_compact(&self) -> Result<Option<SessionEntry>, CoreError> {
        let Some(plan) = self
            .journal
            .with_state(|state| plan_micro_compaction(state, MIN_KEEP_RECENT_TOOL_STEPS))
            .await?
        else {
            return Ok(None);
        };

        let entry = self
            .journal
            .append_payload(EntryPayload::ToolResultsPruned {
                covers_up_to: plan.covers_up_to,
                pruned_count: plan.pruned_count,
                saved_bytes: plan.saved_bytes,
            })
            .await?;
        Ok(Some(entry))
    }

    async fn emit_pruned_event(&self, entry: &SessionEntry) {
        if let EntryPayload::ToolResultsPruned {
            covers_up_to,
            pruned_count,
            saved_bytes,
        } = entry.payload
        {
            let _ = self
                .event_tx
                .send(AgentEvent::ContextPruned {
                    covers_up_to,
                    pruned_count,
                    saved_bytes,
                })
                .await;
        }
    }

    pub(super) async fn compact_active_branch(
        &self,
        instructions: Option<String>,
        mode: CompactionMode,
        allow_cache_warm: bool,
        emergency_deterministic_fallback: bool,
    ) -> Result<Option<SessionEntry>, CoreError> {
        let Some(plan) = self
            .journal
            .with_state(|state| {
                plan_compaction(
                    state,
                    mode,
                    &self.config.model,
                    self.config.projection.model_override.as_deref(),
                )
            })
            .await?
        else {
            return Ok(None);
        };

        let cached_prefix = if allow_cache_warm && self.config.projection.enable_prompt_cache {
            self.build_compaction_cache_prefix(&plan.entries_to_compact, plan.prune_up_to)
                .await
        } else {
            None
        };

        let target_max_tokens = (self.config.budget.effective_input_limit() / 4).clamp(256, 8_192);
        let compaction_req = CompactionRequest {
            session_id: self.journal.session_id,
            model: plan.model,
            entries: plan.entries_to_compact,
            instructions,
            target_max_tokens,
            cached_prefix,
        };

        let result = match self
            .compactor
            .compact(compaction_req.clone(), self.cancel.clone())
            .await
        {
            Ok(res) => res,
            Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(err) if emergency_deterministic_fallback => {
                tracing::warn!(
                    error = %err,
                    "emergency model compaction failed; falling back to DeterministicCompactor"
                );
                DeterministicCompactor
                    .compact(
                        CompactionRequest {
                            cached_prefix: None,
                            ..compaction_req
                        },
                        self.cancel.clone(),
                    )
                    .await?
            }
            Err(err) => return Err(err),
        };

        if self.cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let entry = self
            .journal
            .append_payload(EntryPayload::CompactionCheckpoint {
                summary: result.summary,
                covers_up_to: plan.covers_up_to,
                original_entry_count: plan.original_entry_count,
                estimated_tokens: result.estimated_tokens,
                usage: result.usage,
            })
            .await?;

        Ok(Some(entry))
    }

    async fn build_compaction_cache_prefix(
        &self,
        entries: &[SessionEntry],
        prune_up_to: Option<EntryId>,
    ) -> Option<CompactionCachePrefix> {
        let messages = project_messages_slice(entries, prune_up_to);
        if messages.is_empty() {
            return None;
        }
        let mode = self.pipeline.policy.read().await.mode();
        let live_thinking = self.thinking.read().await.clone();
        let proj = effective_projection_for_mode(&self.config.projection, mode);
        let system_prompt = self
            .journal
            .with_state(|s| resolve_effective_system_prompt(s, &proj))
            .await;
        let cache_key = proj
            .cache_key
            .or_else(|| Some(format!("medal-session-{}", self.journal.session_id)));

        Some(CompactionCachePrefix {
            system_prompt,
            tools: self.pipeline.registry.specs(),
            messages,
            thinking: live_thinking,
            cache_ttl: proj.cache_ttl,
            cache_key,
        })
    }

    async fn emit_compacted_event(&self, entry: &SessionEntry) {
        if let EntryPayload::CompactionCheckpoint {
            covers_up_to,
            estimated_tokens,
            ..
        } = entry.payload
        {
            let _ = self
                .event_tx
                .send(AgentEvent::ContextCompacted {
                    checkpoint_id: entry.id,
                    covers_up_to,
                    estimated_tokens,
                })
                .await;
        }
    }

    async fn persist_tool_outcomes(
        &self,
        turn_id: TurnId,
        outcomes: Vec<crate::pipeline::ToolCallOutcome>,
    ) -> Result<TokenUsage, CoreError> {
        let mut results = Vec::with_capacity(outcomes.len());
        let mut delegated_usage = TokenUsage::default();
        let mut todo_updates = Vec::new();
        for outcome in outcomes {
            if let Some(rec) = outcome.approval_record {
                self.journal
                    .append_payload(EntryPayload::ApprovalRecorded {
                        turn_id: rec.turn_id,
                        call_id: rec.call_id,
                        tool_name: rec.tool_name,
                        decision: rec.decision,
                    })
                    .await?;
            }
            delegated_usage.accumulate(&outcome.delegated_usage);
            if let Some(items) = outcome.todo_update {
                todo_updates.push(items);
            }
            results.push(outcome.result_block);
        }

        self.journal
            .append_payload(EntryPayload::ToolResults {
                turn_id,
                results,
                delegated_usage,
            })
            .await?;

        for items in todo_updates {
            self.journal
                .append_payload(EntryPayload::TodoListUpdated {
                    items: items.clone(),
                })
                .await?;
            let _ = self
                .event_tx
                .send(AgentEvent::TodoListUpdated { items })
                .await;
        }

        Ok(delegated_usage)
    }

    async fn drain_steer_messages(&self) -> Vec<Vec<ContentBlock>> {
        let mut queue = self.steer_queue.lock().await;
        queue.drain(..).collect()
    }

    async fn emit_turn_error(&self, turn_id: TurnId, code: ErrorCode, message: String) {
        let _ = self
            .event_tx
            .send(AgentEvent::Error {
                turn_id: Some(turn_id),
                code,
                message,
                recoverable: true,
            })
            .await;
    }
}
