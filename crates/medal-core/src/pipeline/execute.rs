//! 单次工具调用 6 步拦截执行、钩子校验、进度转发与落盘收口。

use std::sync::Arc;
use std::time::Duration;

use medal_protocol::{
    AgentEvent, ContentBlock, ErrorCode, ToolCall, ToolCallId, ToolOutputBlock, ToolSpec, TurnId,
};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::error::{CoreError, ToolError};
use crate::ports::{
    PostToolHookAction, ProgressSender, SandboxRetryProposal, Tool, ToolContext, ToolHookAction,
    ToolHookContext, ToolOutput, UserQuestionHandle,
};

use super::approval::{ApprovalRecord, ApprovalSubject};
use super::budget::{interrupted_outcome, summarize_tool_input};
use super::{ToolCallOutcome, ToolPipeline};

pub(super) enum CallExecution {
    Finished {
        outcome: ToolCallOutcome,
        failure: Option<CoreError>,
    },
    PendingFinish {
        call_id: ToolCallId,
        tool_name: String,
        output: ToolOutput,
        approval_record: Option<ApprovalRecord>,
        extra_approval_records: Vec<ApprovalRecord>,
        failure: Option<CoreError>,
    },
}

enum AuthorizedCall {
    Ready {
        tool: Arc<dyn Tool>,
        spec: ToolSpec,
        input: Value,
        approval_record: Option<ApprovalRecord>,
    },
    ShortCircuit(CallExecution),
}

struct ApprovedCall {
    turn_id: TurnId,
    call_id: ToolCallId,
    tool: Arc<dyn Tool>,
    spec: ToolSpec,
    input: Value,
    approval_record: Option<ApprovalRecord>,
}

struct EscalationContext<'a> {
    turn_id: TurnId,
    call_id: &'a ToolCallId,
    spec: &'a ToolSpec,
    raw: &'a mut ToolOutput,
    effective_input: &'a mut Value,
    final_approval: &'a mut Option<ApprovalRecord>,
    extra_approvals: &'a mut Vec<ApprovalRecord>,
}

impl ToolPipeline {
    pub(super) async fn execute_call(
        &self,
        turn_id: TurnId,
        call: ToolCall,
        malformed_reason: Option<String>,
        cancel: CancellationToken,
    ) -> CallExecution {
        let span = tracing::info_span!(
            "tool_call",
            session_id = %self.session_id,
            turn_id = %turn_id,
            call_id = %call.id,
            tool_name = %call.name
        );

        async move {
            let call_id = call.id.clone();
            match self
                .resolve_and_authorize_call(turn_id, call, malformed_reason, &cancel)
                .await
            {
                AuthorizedCall::ShortCircuit(exec) => exec,
                AuthorizedCall::Ready {
                    tool,
                    spec,
                    input,
                    approval_record,
                } => {
                    self.execute_approved_call(
                        ApprovedCall {
                            turn_id,
                            call_id,
                            tool,
                            spec,
                            input,
                            approval_record,
                        },
                        cancel,
                    )
                    .await
                }
            }
        }
        .instrument(span)
        .await
    }

    async fn resolve_and_authorize_call(
        &self,
        turn_id: TurnId,
        call: ToolCall,
        malformed_reason: Option<String>,
        cancel: &CancellationToken,
    ) -> AuthorizedCall {
        if let Some(parse_err) = malformed_reason {
            let err_out = ToolOutput::error(format!("invalid tool JSON arguments: {parse_err}"));
            return AuthorizedCall::ShortCircuit(
                self.emit_started_and_pending(
                    turn_id,
                    call.id,
                    call.name,
                    &call.input,
                    err_out,
                    None,
                )
                .await,
            );
        }

        // 步骤 1：查找工具（未找到则以模型可自纠错错误返回）
        let Some(tool) = self.registry.get(&call.name) else {
            let err_out = ToolOutput::error(format!("unknown tool '{}'", call.name));
            return AuthorizedCall::ShortCircuit(
                self.emit_started_and_pending(
                    turn_id,
                    call.id,
                    call.name,
                    &call.input,
                    err_out,
                    None,
                )
                .await,
            );
        };
        let spec = tool.spec();

        // 步骤 2：PreToolUse 钩子（可改写参数或提前阻断，并响应取消信号）
        let mut input = call.input;
        if let Some(early) = self
            .apply_pre_hooks_or_short_circuit(turn_id, &call.id, &spec, &mut input, cancel)
            .await
        {
            return AuthorizedCall::ShortCircuit(early);
        }

        // 步骤 3：PolicyEngine 策略评估与必要时的人工审批挂起
        let subject = ApprovalSubject {
            turn_id,
            call_id: &call.id,
            spec: &spec,
            input: &input,
        };
        let (approval_record, policy_blocked) =
            match self.evaluate_policy_and_approve(&subject, cancel).await {
                Ok(res) => res,
                Err(err) => {
                    return AuthorizedCall::ShortCircuit(CallExecution::Finished {
                        outcome: interrupted_outcome(call.id),
                        failure: Some(err),
                    });
                }
            };
        if let Some(denied_out) = policy_blocked {
            return AuthorizedCall::ShortCircuit(
                self.emit_started_and_pending(
                    turn_id,
                    call.id,
                    spec.name,
                    &input,
                    denied_out,
                    approval_record,
                )
                .await,
            );
        }

        AuthorizedCall::Ready {
            tool,
            spec,
            input,
            approval_record,
        }
    }

    async fn apply_pre_hooks_or_short_circuit(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        spec: &ToolSpec,
        input: &mut Value,
        cancel: &CancellationToken,
    ) -> Option<CallExecution> {
        match self
            .run_pre_hooks(turn_id, call_id, spec, input, cancel)
            .await
        {
            Ok(Some(blocked_out)) => Some(
                self.emit_started_and_pending(
                    turn_id,
                    call_id.clone(),
                    spec.name.clone(),
                    input,
                    blocked_out,
                    None,
                )
                .await,
            ),
            Ok(None) => None,
            Err(CoreError::Cancelled) => Some(CallExecution::Finished {
                outcome: interrupted_outcome(call_id.clone()),
                failure: Some(CoreError::Cancelled),
            }),
            Err(err) => {
                // 单个工具的前置钩子异常隔离为该 call_id 的错误结果，绝不取消健康兄弟工具或中止 Turn。
                self.emit_recoverable_tool_error(turn_id, &err).await;
                Some(
                    self.emit_started_and_pending(
                        turn_id,
                        call_id.clone(),
                        spec.name.clone(),
                        input,
                        ToolOutput::error("Tool hook failed. Verify side effects before retrying."),
                        None,
                    )
                    .await,
                )
            }
        }
    }

    async fn execute_approved_call(
        &self,
        approved: ApprovedCall,
        cancel: CancellationToken,
    ) -> CallExecution {
        let ApprovedCall {
            turn_id,
            call_id,
            tool,
            spec,
            input,
            approval_record,
        } = approved;

        // 自此处起无论执行成功、取消、内部出错还是后置钩子失败，均补齐 ToolFinished 并保留 approval_record。
        let mut effective_input = input;
        let event_input = summarize_tool_input(&effective_input);
        let _ = self
            .event_tx
            .send(AgentEvent::ToolStarted {
                turn_id,
                call_id: call_id.clone(),
                tool_name: spec.name.clone(),
                input: Some(event_input),
            })
            .await;

        let mut final_approval = approval_record;
        let mut extra_approvals = Vec::new();
        let result = async {
            let mut raw = self
                .invoke_tool_with_progress(
                    turn_id,
                    &call_id,
                    tool.as_ref(),
                    effective_input.clone(),
                    cancel.clone(),
                )
                .await?;

            if let Some(proposal) = raw.sandbox_retry.take()
                && self.sandbox_enabled
                && !self.read_only_locked
                && !self.is_subagent
            {
                let mut ctx = EscalationContext {
                    turn_id,
                    call_id: &call_id,
                    spec: &spec,
                    raw: &mut raw,
                    effective_input: &mut effective_input,
                    final_approval: &mut final_approval,
                    extra_approvals: &mut extra_approvals,
                };
                self.run_sandbox_escalation_retry(tool.as_ref(), proposal, &mut ctx, &cancel)
                    .await?;
            }

            self.run_post_hooks(turn_id, &call_id, &spec, &effective_input, raw, &cancel)
                .await
        }
        .await;

        // 仅 CancellationToken 中断整个批次/Turn；ToolError::Internal 与钩子故障隔离为单 call_id 的
        // 脱敏 ToolResult { is_error: true }，同时向观测面发射可恢复 Error 告警，绝不泄露原始诊断或杀死兄弟工具。
        let (output, failure) = match result {
            Ok(output) => (output, None),
            Err(CoreError::Cancelled) => (
                ToolOutput::error("Tool call cancelled. Verify side effects before retrying."),
                Some(CoreError::Cancelled),
            ),
            Err(err) => {
                self.emit_recoverable_tool_error(turn_id, &err).await;
                (
                    ToolOutput::error(
                        "Internal tool failure. Verify side effects before retrying.",
                    ),
                    None,
                )
            }
        };
        CallExecution::PendingFinish {
            call_id,
            tool_name: spec.name,
            output,
            approval_record: final_approval,
            extra_approval_records: extra_approvals,
            failure,
        }
    }

    /// Codex 风格原地自动审批重试（最多 1 次，严格尊重只读/子代理/`PreToolUse` 钩子/策略红线）：
    /// 当命令在 OS 沙箱内失败且命中高置信度沙箱拦截时，先经 `PreToolUse` 钩子校验再向操作员
    /// 请求最小权限升级并在同意后原地重跑。
    async fn run_sandbox_escalation_retry(
        &self,
        tool: &dyn Tool,
        proposal: SandboxRetryProposal,
        ctx: &mut EscalationContext<'_>,
        cancel: &CancellationToken,
    ) -> Result<(), CoreError> {
        let mut patched_input = proposal.patched_input;
        if let Some(blocked_out) = self
            .run_pre_hooks(
                ctx.turn_id,
                ctx.call_id,
                ctx.spec,
                &mut patched_input,
                cancel,
            )
            .await?
        {
            ctx.raw.content.push(ToolOutputBlock::text(format!(
                "\n--- sandbox_retry ---\nEscalated retry blocked by PreToolUse hook: {}",
                blocked_out.preview(200)
            )));
            return Ok(());
        }

        let subject = ApprovalSubject {
            turn_id: ctx.turn_id,
            call_id: ctx.call_id,
            spec: ctx.spec,
            input: &patched_input,
        };
        let Some(retry_approval) = self
            .approve_sandbox_retry(&subject, &proposal.reason, cancel)
            .await?
        else {
            return Ok(());
        };
        if let Some(rec) = retry_approval.record {
            if ctx.final_approval.is_none() {
                *ctx.final_approval = Some(rec);
            } else {
                ctx.extra_approvals.push(rec);
            }
        }
        if !retry_approval.approved {
            let decline_msg = match retry_approval.deny_reason {
                Some(reason) if !reason.trim().is_empty() => format!(
                    "\n--- sandbox_retry ---\nOperator declined in-place sandbox escalation retry: {}",
                    reason.trim()
                ),
                _ => {
                    "\n--- sandbox_retry ---\nOperator declined in-place sandbox escalation retry."
                        .to_owned()
                }
            };
            ctx.raw.content.push(ToolOutputBlock::text(decline_msg));
            return Ok(());
        }

        let first_delegated_usage = ctx.raw.delegated_usage;
        *ctx.effective_input = patched_input;
        let progress_msg = if proposal.is_bypass_sandbox {
            "Retrying command outside OS sandbox after operator approval…"
        } else {
            "Retrying command with approved sandbox permission escalation…"
        };
        let _ = self
            .event_tx
            .send(AgentEvent::ToolProgress {
                turn_id: ctx.turn_id,
                call_id: ctx.call_id.clone(),
                message: progress_msg.to_owned(),
            })
            .await;
        let mut retried = self
            .invoke_tool_with_progress(
                ctx.turn_id,
                ctx.call_id,
                tool,
                ctx.effective_input.clone(),
                cancel.clone(),
            )
            .await?;
        retried.delegated_usage.accumulate(&first_delegated_usage);
        retried.sandbox_retry = None;
        *ctx.raw = retried;
        Ok(())
    }

    async fn emit_recoverable_tool_error(&self, turn_id: TurnId, err: &CoreError) {
        let code = match err {
            CoreError::Tool(_) => ErrorCode::Tool,
            CoreError::HookBlocked { .. } => ErrorCode::Policy,
            CoreError::Sandbox(_) => ErrorCode::Sandbox,
            CoreError::Store(_) => ErrorCode::Store,
            CoreError::Config { .. } | CoreError::State(_) => ErrorCode::InvalidState,
            _ => ErrorCode::Internal,
        };
        tracing::warn!(
            session_id = %self.session_id,
            %turn_id,
            ?code,
            error = %err,
            "isolated tool/hook failure into per-call error result"
        );
        let _ = self
            .event_tx
            .send(AgentEvent::Error {
                turn_id: Some(turn_id),
                code,
                message: err.to_string(),
                recoverable: true,
            })
            .await;
    }

    async fn run_pre_hooks(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        spec: &ToolSpec,
        input: &mut Value,
        cancel: &CancellationToken,
    ) -> Result<Option<ToolOutput>, CoreError> {
        let mut hook_ctx = ToolHookContext {
            session_id: self.session_id,
            turn_id,
            call_id: call_id.clone(),
            spec: spec.clone(),
            input: input.clone(),
        };

        for hook in self.hooks.iter() {
            let action = tokio::select! {
                () = cancel.cancelled() => return Err(CoreError::Cancelled),
                res = hook.before_tool(&hook_ctx) => res?,
            };
            match action {
                ToolHookAction::Continue => {}
                ToolHookAction::ModifyInput(new_input) => {
                    *input = new_input.clone();
                    hook_ctx.input = new_input;
                }
                ToolHookAction::Block { reason } => {
                    return Ok(Some(ToolOutput::error(format!(
                        "blocked by hook '{}': {reason}",
                        hook.name()
                    ))));
                }
            }
        }
        Ok(None)
    }

    async fn invoke_tool_with_progress(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        tool: &dyn Tool,
        input: Value,
        cancel: CancellationToken,
    ) -> Result<ToolOutput, CoreError> {
        let (prog_tx, mut prog_rx) = mpsc::channel::<String>(32);
        let event_tx = self.event_tx.clone();
        let prog_call_id = call_id.clone();

        let progress_task = tokio::spawn(async move {
            while let Some(message) = prog_rx.recv().await {
                if event_tx
                    .send(AgentEvent::ToolProgress {
                        turn_id,
                        call_id: prog_call_id.clone(),
                        message,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });

        let call_cancel = cancel.child_token();
        let user_question = (self.allow_user_questions && !self.is_subagent).then(|| {
            UserQuestionHandle::new(
                self.questions.clone(),
                self.event_tx.clone(),
                turn_id,
                call_id.clone(),
            )
        });
        let tool_ctx = ToolContext {
            session_id: self.session_id,
            turn_id,
            call_id: call_id.clone(),
            workspace_root: self.workspace_root.clone(),
            sandbox: Arc::clone(&self.sandbox),
            cancel: call_cancel.clone(),
            progress: ProgressSender::new(prog_tx),
            user_question,
        };

        let timeout_dur = tool.max_timeout().unwrap_or(self.default_tool_timeout);
        let mut timed_out_grace_ok = None;
        let exec_result = {
            let mut exec_fut = std::pin::pin!(tool.execute(tool_ctx, input));
            tokio::select! {
                () = cancel.cancelled() => {
                    // 给予遵守 CancellationToken 契约的工具短暂的优雅清理窗口（须略长于子代理 200ms 退出等待），
                    // 无论清理是否提前返回，明确取消后统一返回 CoreError::Cancelled。
                    let _ = tokio::time::timeout(Duration::from_millis(350), &mut exec_fut).await;
                    progress_task.abort();
                    return Err(CoreError::Cancelled);
                }
                () = tokio::time::sleep(timeout_dur) => {
                    // 超时先取消单次调用专属子令牌并等待优雅清理，防止沙箱子进程或子代理继续空转
                    call_cancel.cancel();
                    let grace = tokio::time::timeout(Duration::from_millis(350), &mut exec_fut).await;
                    timed_out_grace_ok = Some(grace.is_ok());
                    Ok(ToolOutput::error(
                        ToolError::Timeout {
                            duration: timeout_dur,
                        }
                        .to_string(),
                    ))
                }
                res = &mut exec_fut => res,
            }
        };

        // `exec_fut` 已离开作用域释放 `tool_ctx`；即使工具将 `ProgressSender` 克隆至后台任务，
        // 也仅给予有限排空窗口并在超时后 `abort`，杜绝无限挂起。
        if let Some(false) = timed_out_grace_ok {
            progress_task.abort();
        } else {
            let drain_budget = if timed_out_grace_ok.is_some() {
                Duration::from_millis(50)
            } else {
                Duration::from_millis(100)
            };
            let abort_handle = progress_task.abort_handle();
            if tokio::time::timeout(drain_budget, progress_task)
                .await
                .is_err()
            {
                abort_handle.abort();
            }
        }

        match exec_result {
            Ok(out) => Ok(out),
            Err(tool_err) => {
                if tool_err.is_model_recoverable() {
                    Ok(ToolOutput::error(tool_err.to_string()))
                } else if matches!(tool_err, ToolError::Cancelled) {
                    Err(CoreError::Cancelled)
                } else {
                    Err(CoreError::Tool(tool_err))
                }
            }
        }
    }

    async fn run_post_hooks(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        spec: &ToolSpec,
        input: &Value,
        mut output: ToolOutput,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput, CoreError> {
        let hook_ctx = ToolHookContext {
            session_id: self.session_id,
            turn_id,
            call_id: call_id.clone(),
            spec: spec.clone(),
            input: input.clone(),
        };

        for hook in self.hooks.iter() {
            let action = tokio::select! {
                () = cancel.cancelled() => return Err(CoreError::Cancelled),
                res = hook.after_tool(&hook_ctx, &output) => res?,
            };
            if let PostToolHookAction::ModifyOutput(modified) = action {
                output = modified;
            }
        }
        Ok(output)
    }

    async fn emit_started_and_pending(
        &self,
        turn_id: TurnId,
        call_id: ToolCallId,
        tool_name: String,
        input: &Value,
        output: ToolOutput,
        approval_record: Option<ApprovalRecord>,
    ) -> CallExecution {
        let event_input = summarize_tool_input(input);
        let _ = self
            .event_tx
            .send(AgentEvent::ToolStarted {
                turn_id,
                call_id: call_id.clone(),
                tool_name: tool_name.clone(),
                input: Some(event_input),
            })
            .await;
        CallExecution::PendingFinish {
            call_id,
            tool_name,
            output,
            approval_record,
            extra_approval_records: Vec::new(),
            failure: None,
        }
    }

    pub(super) async fn finish_outcome(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        tool_name: &str,
        output: ToolOutput,
        approval_record: Option<ApprovalRecord>,
        extra_approval_records: Vec<ApprovalRecord>,
    ) -> ToolCallOutcome {
        let preview = output.preview(200);
        let display_output = output.display_text(64 * 1024);
        let (spill_path, original_output_bytes) = output
            .content
            .iter()
            .find_map(|block| match block {
                ToolOutputBlock::TruncatedNotice {
                    original_bytes,
                    spill_path,
                    ..
                } => Some((spill_path.clone(), Some(*original_bytes))),
                _ => None,
            })
            .unwrap_or((None, None));
        let _ = self
            .event_tx
            .send(AgentEvent::ToolFinished {
                turn_id,
                call_id: call_id.clone(),
                tool_name: tool_name.to_owned(),
                is_error: output.is_error,
                output_preview: preview,
                output: display_output,
                spill_path,
                original_output_bytes,
            })
            .await;

        ToolCallOutcome {
            call_id: call_id.clone(),
            result_block: ContentBlock::ToolResult {
                tool_use_id: call_id.clone(),
                content: output.content,
                is_error: output.is_error,
            },
            approval_record,
            extra_approval_records,
            delegated_usage: output.delegated_usage,
            todo_update: output.todo_update,
        }
    }
}
