//! Turn 生命周期钩子、预算耗尽总结收口、Todo 提醒与步级系统提示。

use std::fmt::Write as _;
use std::time::Duration;

use medal_protocol::{
    AgentEvent, ContentBlock, EntryId, EntryPayload, ErrorCode, Message, Role, StopReason,
    TodoStatus, TokenUsage, TurnId,
};

use crate::error::{CoreError, ProviderError};
use crate::ports::{ModelRequest, TurnHookAction};

use super::{StepAction, TurnRunner};

impl TurnRunner {
    pub(super) async fn run_before_turn_hooks(&self, turn_id: TurnId) -> bool {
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

    pub(super) async fn run_after_turn_hooks(
        &self,
        turn_id: TurnId,
        total_usage: TokenUsage,
        stop_reason: StopReason,
    ) {
        let session_id = self.journal.session_id;
        for hook in self.hooks.iter() {
            if let Err(err) = hook
                .after_turn(session_id, turn_id, total_usage, stop_reason)
                .await
            {
                tracing::warn!(hook = %hook.name(), error = %err, "after_turn hook failed");
            }
        }
    }

    pub(super) async fn finalize_step(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
        usage: TokenUsage,
        action: StepAction,
    ) -> Option<(TokenUsage, StopReason)> {
        Some(match action {
            StepAction::Continue => return None,
            StepAction::Stop(reason) => (usage, reason),
            StepAction::TimeLimit => {
                self.finish_with_budget_exhausted(
                    turn_id,
                    turn_start,
                    usage,
                    "Time budget exhausted.",
                )
                .await
            }
            StepAction::Truncated => {
                self.finish_with_synthesis(
                    turn_id,
                    turn_start,
                    usage,
                    "Max-tokens tool-call truncation limit exhausted.",
                    StopReason::MaxTokens,
                )
                .await
            }
            StepAction::Guardrail(diagnostic) => {
                let _ = self
                    .emit_and_persist_notice(turn_id, &diagnostic, StopReason::EndTurn)
                    .await;
                (usage, StopReason::EndTurn)
            }
        })
    }

    pub(super) async fn finish_with_budget_exhausted(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
        total_usage: TokenUsage,
        reason: &str,
    ) -> (TokenUsage, StopReason) {
        self.finish_with_synthesis(
            turn_id,
            turn_start,
            total_usage,
            reason,
            StopReason::MaxSteps,
        )
        .await
    }

    async fn finish_with_synthesis(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
        mut total_usage: TokenUsage,
        reason: &str,
        final_stop_reason: StopReason,
    ) -> (TokenUsage, StopReason) {
        if self.config.synthesize_on_max_steps && !self.cancel.is_cancelled() {
            let synth_usage = self
                .run_max_steps_synthesis(turn_id, turn_start, reason, final_stop_reason)
                .await;
            total_usage.accumulate(&synth_usage);
        }
        (total_usage, final_stop_reason)
    }

    async fn run_max_steps_synthesis(
        &self,
        turn_id: TurnId,
        turn_start: EntryId,
        reason: &str,
        final_stop_reason: StopReason,
    ) -> TokenUsage {
        let synthesis_prompt = format!(
            "[System notice: {reason} Do not call any tools. Synthesize everything you observed into a concise, concrete final report citing file paths, findings, and any remaining gaps.]"
        );

        let synthesis_cancel = self.cancel.child_token();
        let synth_fut = self.invoke_with_overflow_recovery(
            turn_id,
            turn_start,
            &synthesis_cancel,
            false,
            None,
            |req| {
                // 保留既有 tools 规格以维持 Prompt Cache 前缀稳定并兼容 Anthropic 对历史 tool_use 的校验；
                // 若末尾已是 User 消息（如 ToolResults）则合并为同一条 User 消息避免连续 User 角色冲突。
                match req.messages.last_mut() {
                    Some(last) if last.role == Role::User => {
                        last.content
                            .push(ContentBlock::text(synthesis_prompt.clone()));
                    }
                    _ => {
                        req.messages
                            .push(Message::user_text(synthesis_prompt.clone()));
                    }
                }
            },
        );
        let result = if self.config.max_turn_duration.is_some() {
            if let Ok(res) = tokio::time::timeout(Duration::from_secs(30), synth_fut).await {
                res
            } else {
                synthesis_cancel.cancel();
                Err(CoreError::Provider(ProviderError::Transient {
                    status: None,
                    message: "synthesis step timed out".to_owned(),
                }))
            }
        } else {
            synth_fut.await
        };

        match result {
            Ok((outcome, compaction_usage)) => {
                let mut total = compaction_usage;
                total.accumulate(&outcome.usage);
                // 总结步不执行任何后续工具调用：过滤潜在的 ToolUse 块以防 DAG 出现悬空调用。
                let safe_blocks: Vec<ContentBlock> = outcome
                    .assistant_blocks
                    .into_iter()
                    .filter(|b| !matches!(b, ContentBlock::ToolUse { .. }))
                    .collect();
                let has_text = safe_blocks.iter().any(|b| match b {
                    ContentBlock::Text { text } => !text.trim().is_empty(),
                    _ => false,
                });
                if has_text {
                    let _ = self
                        .journal
                        .append_payload(EntryPayload::AssistantMessage {
                            turn_id,
                            content: safe_blocks,
                            usage: outcome.usage,
                            stop_reason: final_stop_reason,
                        })
                        .await;
                } else {
                    let fallback = format!(
                        "[Turn stopped: {reason} Final synthesis produced no summary text; review the tool outputs above.]"
                    );
                    let _ = self
                        .emit_and_persist_notice(turn_id, &fallback, final_stop_reason)
                        .await;
                }
                total
            }
            Err(err) => {
                tracing::warn!(error = %err, "max-steps synthesis step failed; emitting fallback summary");
                let fallback = format!(
                    "[Turn stopped: {reason} Final synthesis could not complete ({err}); review the partial progress above.]"
                );
                let _ = self
                    .emit_and_persist_notice(turn_id, &fallback, final_stop_reason)
                    .await;
                TokenUsage::default()
            }
        }
    }

    pub(super) async fn emit_and_persist_notice(
        &self,
        turn_id: TurnId,
        text: &str,
        stop_reason: StopReason,
    ) -> Result<(), CoreError> {
        let _ = self
            .event_tx
            .send(AgentEvent::ModelTextDelta {
                turn_id,
                delta: text.to_owned(),
            })
            .await;
        self.journal
            .append_payload(EntryPayload::AssistantMessage {
                turn_id,
                content: vec![ContentBlock::text(text)],
                usage: TokenUsage::default(),
                stop_reason,
            })
            .await?;
        Ok(())
    }

    pub(super) async fn build_unfinished_todo_nudge(&self) -> Option<String> {
        let todos = self.journal.with_state(|s| s.todos().to_vec()).await;
        let unfinished: Vec<_> = todos
            .into_iter()
            .filter(|item| matches!(item.status, TodoStatus::Pending | TodoStatus::InProgress))
            .collect();
        if unfinished.is_empty() {
            return None;
        }
        let mut msg = String::from("You still have unfinished items in your todo list:\n");
        for item in &unfinished {
            let status = match item.status {
                TodoStatus::Pending => "pending",
                TodoStatus::InProgress => "in_progress",
                TodoStatus::Completed => "completed",
                TodoStatus::Cancelled => "cancelled",
            };
            let _ = writeln!(msg, "- [{status}] ({}) {}", item.id, item.content);
        }
        msg.push_str(
            "Complete and verify these items before concluding, or explicitly update their status via todo_write (completed/cancelled) if they are already done or blocked.",
        );
        Some(msg)
    }
}

pub(super) fn push_nudge(slot: &mut Option<String>, addition: &str) {
    let trimmed = addition.trim();
    if trimmed.is_empty() {
        return;
    }
    match slot {
        Some(existing) => {
            existing.push_str("\n\n");
            existing.push_str(trimmed);
        }
        None => *slot = Some(trimmed.to_owned()),
    }
}

pub(super) fn apply_step_reminders(
    request: &mut ModelRequest,
    countdown_reminder: Option<&str>,
    step_nudge: Option<&str>,
) {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(c) = countdown_reminder.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(c);
    }
    if let Some(n) = step_nudge.map(str::trim).filter(|s| !s.is_empty()) {
        parts.push(n);
    }
    if parts.is_empty() {
        return;
    }
    let body = parts.join("\n\n");
    let block = ContentBlock::text(format!("<system_reminder>\n{body}\n</system_reminder>"));
    match request.messages.last_mut() {
        Some(last) if last.role == Role::User => {
            last.content.push(block);
        }
        Some(last) if last.role == Role::Tool => {
            request.messages.push(Message::new(Role::User, vec![block]));
        }
        Some(_) if step_nudge.is_some() => {
            // 续写、空回复恢复与未完成 Todo 收口提醒紧跟在 AssistantMessage 后，必须以独立 User 提醒消息触发续跑
            request.messages.push(Message::new(Role::User, vec![block]));
        }
        _ => {}
    }
}
