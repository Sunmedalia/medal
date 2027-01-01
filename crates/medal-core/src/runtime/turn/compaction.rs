//! 主动上下文管理、粘性微压缩、应急裁剪与溢出自恢复压缩。

use medal_protocol::{
    AgentEvent, EntryId, EntryPayload, SessionEntry, TodoItem, TokenUsage, TurnId,
};
use tokio_util::sync::CancellationToken;

use crate::compaction::DeterministicCompactor;
use crate::context::{
    plan_emergency_tail_prune, plan_micro_compaction, project_messages_slice,
    resolve_effective_system_prompt,
};
use crate::error::{CoreError, ProviderError};
use crate::ports::{CompactionCachePrefix, CompactionRequest, CompactionStrategy, ModelRequest};

use super::super::compaction_plan::{
    CompactionMode, MIN_KEEP_RECENT_TOOL_STEPS, checkpoint_usage, effective_projection_for_mode,
    map_error_code, plan_compaction,
};
use super::super::stream::ModelStepOutcome;
use super::TurnRunner;

impl TurnRunner {
    pub(super) async fn prepare_step_request(
        &self,
        turn_start: EntryId,
    ) -> Result<(Option<ModelRequest>, TokenUsage), CoreError> {
        let mut compaction_usage = TokenUsage::default();
        let projected = self.project_current().await?;

        // 投影后无异步间隔，直接交给本步首次调用。压缩及溢出恢复后必须读取最新状态。
        if !projected.needs_compaction {
            return Ok((Some(projected.request), compaction_usage));
        }
        drop(projected);
        if let Some(pruned_entry) = self.try_micro_compact().await? {
            self.emit_pruned_event(&pruned_entry).await;
            let pruned = self.project_current().await?;
            if !pruned.needs_compaction {
                return Ok((Some(pruned.request), compaction_usage));
            }
        }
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
                        message: format!("proactive compaction failed (continuing turn): {err}"),
                        recoverable: true,
                    })
                    .await;
            }
        }
        Ok((None, compaction_usage))
    }

    pub(super) async fn invoke_with_overflow_recovery<F>(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
        step_cancel: &CancellationToken,
        can_continue_max_tokens: bool,
        prepared: Option<ModelRequest>,
        mut decorate_request: F,
    ) -> Result<(ModelStepOutcome, TokenUsage), CoreError>
    where
        F: FnMut(&mut ModelRequest),
    {
        let mut compaction_usage = TokenUsage::default();
        match self
            .invoke_projected_once(
                turn_id,
                step_cancel,
                can_continue_max_tokens,
                prepared,
                &mut decorate_request,
            )
            .await
        {
            Ok(out) => return Ok((out, compaction_usage)),
            Err(CoreError::Provider(ProviderError::ContextOverflow { .. })) => {}
            Err(err) => return Err(err),
        }

        // 阶段 1：优先压缩触发本步之前的历史并保留最新用户输入/工具结果（OverflowPreserveTail）
        if let Some(cp) = self
            .compact_active_branch(
                None,
                CompactionMode::OverflowPreserveTail(turn_start),
                false,
                true,
            )
            .await?
        {
            compaction_usage.accumulate(&checkpoint_usage(&cp));
            self.emit_compacted_event(&cp).await;

            match self
                .invoke_projected_once(
                    turn_id,
                    step_cancel,
                    can_continue_max_tokens,
                    None,
                    &mut decorate_request,
                )
                .await
            {
                Ok(out) => return Ok((out, compaction_usage)),
                Err(CoreError::Provider(ProviderError::ContextOverflow { .. })) => {}
                Err(err) => return Err(err),
            }
        }

        // 阶段 2：在回退全量压缩前，尝试折叠最新一批超大 ToolResults，保住本轮用户目标与 spill_path
        if let Some(pruned_entry) = self.try_emergency_tail_prune().await? {
            self.emit_pruned_event(&pruned_entry).await;
            match self
                .invoke_projected_once(
                    turn_id,
                    step_cancel,
                    can_continue_max_tokens,
                    None,
                    &mut decorate_request,
                )
                .await
            {
                Ok(out) => return Ok((out, compaction_usage)),
                Err(CoreError::Provider(ProviderError::ContextOverflow { .. })) => {}
                Err(err) => return Err(err),
            }
        }

        // 阶段 3：仍溢出且存在未压缩尾部时，兜底执行全量压缩（Full）
        if let Some(cp) = self
            .compact_active_branch(None, CompactionMode::Full, false, true)
            .await?
        {
            compaction_usage.accumulate(&checkpoint_usage(&cp));
            self.emit_compacted_event(&cp).await;
            let out = self
                .invoke_projected_once(
                    turn_id,
                    step_cancel,
                    can_continue_max_tokens,
                    None,
                    &mut decorate_request,
                )
                .await?;
            return Ok((out, compaction_usage));
        }

        Err(CoreError::Provider(ProviderError::ContextOverflow {
            prompt_tokens: None,
            limit: None,
            message: "context remained over limit after compaction".to_owned(),
        }))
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
            .append_checkpoint(EntryPayload::ToolResultsPruned {
                covers_up_to: plan.covers_up_to,
                pruned_count: plan.pruned_count,
                saved_bytes: plan.saved_bytes,
            })
            .await?;
        Ok(Some(entry))
    }

    async fn try_emergency_tail_prune(&self) -> Result<Option<SessionEntry>, CoreError> {
        let Some(plan) = self.journal.with_state(plan_emergency_tail_prune).await? else {
            return Ok(None);
        };

        let entry = self
            .journal
            .append_checkpoint(EntryPayload::ToolResultsPruned {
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

    pub(in crate::runtime) async fn compact_active_branch(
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
            self.build_compaction_cache_prefix(
                &plan.entries_to_compact,
                plan.prune_up_to,
                &plan.pre_checkpoint_todos,
            )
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

        // Only emergency recovery needs a second owned request. Its deterministic
        // fallback never consumes a cache prefix.
        let fallback = emergency_deterministic_fallback.then(|| CompactionRequest {
            cached_prefix: None,
            entries: compaction_req.entries.clone(),
            model: compaction_req.model.clone(),
            instructions: compaction_req.instructions.clone(),
            ..compaction_req
        });
        let result = match self
            .compactor
            .compact(compaction_req, self.cancel.clone())
            .await
        {
            Ok(res) => res,
            Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(err) => {
                let Some(request) = fallback else {
                    return Err(err);
                };
                tracing::warn!(
                    error = %err,
                    "emergency model compaction failed; falling back to DeterministicCompactor"
                );
                DeterministicCompactor
                    .compact(request, self.cancel.clone())
                    .await?
            }
        };

        if self.cancel.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        let entry = self
            .journal
            .append_checkpoint(EntryPayload::CompactionCheckpoint {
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
        pre_checkpoint_todos: &[TodoItem],
    ) -> Option<CompactionCachePrefix> {
        let messages = project_messages_slice(entries, prune_up_to, pre_checkpoint_todos);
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
}
