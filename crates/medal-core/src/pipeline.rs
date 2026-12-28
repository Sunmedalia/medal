//! 统一 6 步工具拦截管线（`Imperative Shell`）与无死锁人工审批调度器（[`ApprovalBroker`]）。
//!
//! # 6 步管线顺序（内置工具 / MCP 远端工具 / Subagent 全部统一经过）
//! 1. **工具查找 & 参数解析检验**：未找到或格式错误直接封装为模型可自纠错 `ToolResult`；
//! 2. **前置 Hooks & Tracing Span**：进入结构化 `tool_call` Span，执行 [`Hook::before_tool`]（支持改参或阻断）；
//! 3. **策略鉴权 & 审批挂起**：调用 [`PolicyEngine::evaluate`]；若为 `Ask`，先在 [`ApprovalBroker`]
//!    注册 `oneshot`，再发射 [`AgentEvent::ApprovalRequested`]，避免 Actor 并发收回复时的竞态或死锁；
//! 4. **沙箱与执行前事件**：发射 [`AgentEvent::ToolStarted`] 并注入工作区沙箱与进度上报通道；
//! 5. **异步超时/取消安全执行**：通过 `tokio::select!` 并发监听工具运行、超时与 `CancellationToken`；
//! 6. **后置 Hooks & 输出截断落盘**：先执行 [`Hook::after_tool`]（可观测真实入参并脱敏密钥），
//!    再执行 [`truncate_tool_output`] 截断落盘（保证落盘文件已脱敏且终值不越界），
//!    发射 [`AgentEvent::ToolFinished`] 并返回 [`ToolCallOutcome`]。

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use medal_protocol::{
    AgentEvent, ApprovalDecision, ContentBlock, PolicyDecision, SessionId, ToolCall, ToolCallId,
    ToolSpec, TurnId,
};
use serde_json::Value;
use tokio::sync::{Mutex, RwLock, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::error::{CoreError, ToolError};
use crate::policy::{PolicyContext, PolicyEngine};
use crate::ports::{
    ExecutionSandbox, Hook, PostToolHookAction, ProgressSender, Tool, ToolContext, ToolHookAction,
    ToolHookContext, ToolOutput,
};
use crate::scheduler::{ExecutionBatch, partition_tool_calls};
use crate::tool::ToolRegistry;
use crate::truncation::{TruncationConfig, truncate_tool_output};

/// 无死锁人工审批协调器：关联等待确认的工具调用 `ToolCallId` 与唤醒用 `oneshot::Sender`。
///
/// 设计意图：顶层 Actor 主循环与正在运行工具的 Turn 任务并发运行；Actor 收到
/// `Command::ApproveTool` 后立刻调用 [`ApprovalBroker::resolve`] 唤醒挂起中的工具，绝不会
/// 因等待工具完成而无法读取审批指令。
#[derive(Clone, Default)]
pub struct ApprovalBroker {
    pending: Arc<Mutex<HashMap<ToolCallId, oneshot::Sender<ApprovalDecision>>>>,
}

impl fmt::Debug for ApprovalBroker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApprovalBroker").finish_non_exhaustive()
    }
}

impl ApprovalBroker {
    /// 创建一个空的审批协调器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 为指定 `call_id` 注册审批通道并返回接收端（必须在发射 `ApprovalRequested` 前调用）。
    pub async fn register(&self, call_id: ToolCallId) -> oneshot::Receiver<ApprovalDecision> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(call_id, tx);
        rx
    }

    /// 投递操作员的审批决议；若对应工具仍在等待且投递成功返回 `true`。
    pub async fn resolve(&self, call_id: &ToolCallId, decision: ApprovalDecision) -> bool {
        let sender = self.pending.lock().await.remove(call_id);
        match sender {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }

    /// 移除指定等待条目（用于取消或超时后的资源清理）。
    pub async fn remove(&self, call_id: &ToolCallId) {
        self.pending.lock().await.remove(call_id);
    }

    /// 取消全部等待中的审批请求（丢弃全部发送端，使挂起任务立刻感知中断）。
    pub async fn cancel_all(&self) {
        self.pending.lock().await.clear();
    }
}

/// 由工具管线捕获的审批审计记录，交给 Actor / Turn 循环单写者顺序写入会话 DAG。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRecord {
    /// 所属 Turn ID。
    pub turn_id: TurnId,
    /// 工具调用 ID。
    pub call_id: ToolCallId,
    /// 工具名称。
    pub tool_name: String,
    /// 最终审批决议。
    pub decision: ApprovalDecision,
}

/// 单次工具调用经 6 步管线处理后的完整结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallOutcome {
    /// 关联调用 ID。
    pub call_id: ToolCallId,
    /// 将写入 `EntryPayload::ToolResults` 并喂回模型的 [`ContentBlock::ToolResult`]。
    pub result_block: ContentBlock,
    /// 若本次调用经过了人工审批，附带其审计记录。
    pub approval_record: Option<ApprovalRecord>,
}

/// 统一执行并发/串行批次与 6 步拦截管线的工具执行器。
#[derive(Clone)]
pub(crate) struct ToolPipeline {
    pub(crate) session_id: SessionId,
    pub(crate) workspace_root: PathBuf,
    pub(crate) is_subagent: bool,
    pub(crate) sandbox_enabled: bool,
    pub(crate) default_tool_timeout: Duration,
    pub(crate) truncation: TruncationConfig,
    pub(crate) registry: Arc<ToolRegistry>,
    pub(crate) sandbox: Arc<dyn ExecutionSandbox>,
    pub(crate) policy: Arc<RwLock<PolicyEngine>>,
    pub(crate) hooks: Arc<Vec<Arc<dyn Hook>>>,
    pub(crate) approvals: ApprovalBroker,
    pub(crate) event_tx: mpsc::Sender<AgentEvent>,
}

impl fmt::Debug for ToolPipeline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ToolPipeline")
            .field("session_id", &self.session_id)
            .field("workspace_root", &self.workspace_root)
            .field("is_subagent", &self.is_subagent)
            .finish_non_exhaustive()
    }
}

/// 在调用入口可能提前发现的参数预校验错误表（例如流式 JSON 拼接语法损坏）。
pub(crate) type MalformedInputMap = HashMap<ToolCallId, String>;

struct CallExecution {
    outcome: ToolCallOutcome,
    failure: Option<CoreError>,
}

fn interrupted_outcome(call_id: ToolCallId) -> ToolCallOutcome {
    ToolCallOutcome {
        result_block: ContentBlock::tool_result_text(
            call_id.clone(),
            "Tool call interrupted or skipped. Verify side effects before retrying.",
            true,
        ),
        call_id,
        approval_record: None,
    }
}

impl ToolPipeline {
    /// 按 [`partition_tool_calls`] 划分的因果批次执行整组工具调用。
    pub(crate) async fn execute_batches(
        &self,
        turn_id: TurnId,
        calls: Vec<ToolCall>,
        malformed_inputs: &MalformedInputMap,
        cancel: CancellationToken,
    ) -> (Vec<ToolCallOutcome>, Option<CoreError>) {
        // AssistantMessage 已提交，每个调用都必须有配对结果，包括取消时尚未开始的批次。
        let mut outcomes = Vec::with_capacity(calls.len());
        let mut failure = None;
        let batch_cancel = cancel.child_token();
        for batch in partition_tool_calls(calls, &self.registry) {
            let calls = match batch {
                ExecutionBatch::Serial(call) => vec![call],
                ExecutionBatch::Parallel(calls) => calls,
            };
            let results = join_all(calls.into_iter().map(|call| {
                let token = batch_cancel.clone();
                async move {
                    if token.is_cancelled() {
                        return CallExecution {
                            outcome: interrupted_outcome(call.id),
                            failure: Some(CoreError::Cancelled),
                        };
                    }
                    let pre_err = malformed_inputs.get(&call.id).cloned();
                    let exec = self
                        .execute_call(turn_id, call, pre_err, token.clone())
                        .await;
                    if exec.failure.is_some() {
                        token.cancel();
                    }
                    exec
                }
            }))
            .await;

            for exec in results {
                if let Some(err) = exec.failure
                    && matches!(failure, None | Some(CoreError::Cancelled))
                {
                    // 兄弟任务的级联取消不能掩盖最初的执行错误。
                    failure = Some(err);
                }
                outcomes.push(exec.outcome);
            }
        }
        (outcomes, failure)
    }

    async fn execute_call(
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
            if let Some(parse_err) = malformed_reason {
                let err_out =
                    ToolOutput::error(format!("invalid tool JSON arguments: {parse_err}"));
                let outcome = self
                    .finish_outcome(turn_id, &call.id, &call.name, err_out, None)
                    .await;
                return CallExecution {
                    outcome,
                    failure: None,
                };
            }

            // 步骤 1：查找工具（未找到则以模型可自纠错错误返回）
            let Some(tool) = self.registry.get(&call.name) else {
                let err_out = ToolOutput::error(format!("unknown tool '{}'", call.name));
                let outcome = self
                    .finish_outcome(turn_id, &call.id, &call.name, err_out, None)
                    .await;
                return CallExecution {
                    outcome,
                    failure: None,
                };
            };
            let spec = tool.spec();

            // 步骤 2：PreToolUse 钩子（可改写参数或提前阻断，并响应取消信号）
            let mut input = call.input;
            match self
                .run_pre_hooks(turn_id, &call.id, &spec, &mut input, &cancel)
                .await
            {
                Ok(Some(blocked_out)) => {
                    let outcome = self
                        .finish_outcome(turn_id, &call.id, &spec.name, blocked_out, None)
                        .await;
                    return CallExecution {
                        outcome,
                        failure: None,
                    };
                }
                Ok(None) => {}
                Err(err) => {
                    return CallExecution {
                        outcome: interrupted_outcome(call.id),
                        failure: Some(err),
                    };
                }
            }

            // 步骤 3：PolicyEngine 策略评估与必要时的人工审批挂起
            let (approval_record, policy_blocked) = match self
                .evaluate_policy_and_approve(turn_id, &call.id, &spec, &input, &cancel)
                .await
            {
                Ok(res) => res,
                Err(err) => {
                    return CallExecution {
                        outcome: interrupted_outcome(call.id),
                        failure: Some(err),
                    };
                }
            };
            if let Some(denied_out) = policy_blocked {
                let outcome = self
                    .finish_outcome(turn_id, &call.id, &spec.name, denied_out, approval_record)
                    .await;
                return CallExecution {
                    outcome,
                    failure: None,
                };
            }

            // 步骤 4-6：发射 ToolStarted、受控执行、后置脱敏钩子与截断落盘
            self.execute_approved_call(
                turn_id,
                call.id,
                tool.as_ref(),
                spec,
                input,
                approval_record,
                cancel,
            )
            .await
        }
        .instrument(span)
        .await
    }

    #[expect(clippy::too_many_arguments, reason = "internal step decomposition")]
    async fn execute_approved_call(
        &self,
        turn_id: TurnId,
        call_id: ToolCallId,
        tool: &dyn Tool,
        spec: ToolSpec,
        input: Value,
        approval_record: Option<ApprovalRecord>,
        cancel: CancellationToken,
    ) -> CallExecution {
        // 自此处起无论执行成功、取消、内部出错还是后置钩子失败，均补齐 ToolFinished 并保留 approval_record。
        let hook_input = input.clone();
        let _ = self
            .event_tx
            .send(AgentEvent::ToolStarted {
                turn_id,
                call_id: call_id.clone(),
                tool_name: spec.name.clone(),
            })
            .await;

        let raw_output = match self
            .invoke_tool_with_progress(turn_id, &call_id, tool, input, cancel.clone())
            .await
        {
            Ok(output) => output,
            Err(err) => {
                let msg = if matches!(err, CoreError::Cancelled) {
                    "Tool call cancelled. Verify side effects before retrying.".to_owned()
                } else {
                    err.to_string()
                };
                let outcome = self
                    .finish_outcome(
                        turn_id,
                        &call_id,
                        &spec.name,
                        ToolOutput::error(msg),
                        approval_record,
                    )
                    .await;
                return CallExecution {
                    outcome,
                    failure: Some(err),
                };
            }
        };

        // 步骤 6：先执行 PostToolUse 脱敏与审计，再执行截断落盘保护，确保敏感密钥不落盘且终值受上限约束
        let post_output = match self
            .run_post_hooks(turn_id, &call_id, &spec, &hook_input, raw_output, &cancel)
            .await
        {
            Ok(output) => output,
            Err(err) => {
                let msg = if matches!(err, CoreError::Cancelled) {
                    "Tool call cancelled. Verify side effects before retrying.".to_owned()
                } else {
                    err.to_string()
                };
                let outcome = self
                    .finish_outcome(
                        turn_id,
                        &call_id,
                        &spec.name,
                        ToolOutput::error(msg),
                        approval_record,
                    )
                    .await;
                return CallExecution {
                    outcome,
                    failure: Some(err),
                };
            }
        };

        let final_output = truncate_tool_output(post_output, &call_id, &self.truncation).await;
        let outcome = self
            .finish_outcome(turn_id, &call_id, &spec.name, final_output, approval_record)
            .await;
        CallExecution {
            outcome,
            failure: None,
        }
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

    async fn evaluate_policy_and_approve(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        spec: &ToolSpec,
        input: &Value,
        cancel: &CancellationToken,
    ) -> Result<(Option<ApprovalRecord>, Option<ToolOutput>), CoreError> {
        // 设计意图：仅在同步内存评估阶段短暂持有读锁，等待人工确认前必须彻底释放锁，
        // 避免与动态 SetPolicyMode 或 ApproveForSession 写锁产生死锁。
        let eval = {
            let guard = self.policy.read().await;
            let pctx = PolicyContext {
                session_id: self.session_id,
                workspace_root: &self.workspace_root,
                spec,
                input,
                is_subagent: self.is_subagent,
                sandbox_enabled: self.sandbox_enabled,
            };
            guard.evaluate(&pctx)
        };

        match eval.decision {
            PolicyDecision::Allow => {
                if eval.bypassed {
                    tracing::info!(
                        policy = %eval.matched_policy,
                        tool = %spec.name,
                        "tool call allowed via policy bypass mode"
                    );
                }
                Ok((None, None))
            }
            PolicyDecision::Deny { reason } => Ok((
                None,
                Some(ToolOutput::error(format!(
                    "denied by policy '{}': {reason}",
                    eval.matched_policy
                ))),
            )),
            PolicyDecision::Ask { reason } => {
                // 严格先注册 oneshot 再发事件，彻底消除快速自动审批场景下的竞态丢消息
                let rx = self.approvals.register(call_id.clone()).await;
                let _ = self
                    .event_tx
                    .send(AgentEvent::ApprovalRequested {
                        turn_id,
                        call_id: call_id.clone(),
                        tool_name: spec.name.clone(),
                        input: input.clone(),
                        capability: spec.capability,
                        reason,
                    })
                    .await;

                let decision = tokio::select! {
                    () = cancel.cancelled() => {
                        self.approvals.remove(call_id).await;
                        return Err(CoreError::Cancelled);
                    }
                    res = rx => match res {
                        Ok(dec) => dec,
                        Err(_) => return Err(CoreError::Cancelled),
                    }
                };

                let record = ApprovalRecord {
                    turn_id,
                    call_id: call_id.clone(),
                    tool_name: spec.name.clone(),
                    decision: decision.clone(),
                };

                match decision {
                    ApprovalDecision::ApproveOnce => Ok((Some(record), None)),
                    ApprovalDecision::ApproveForSession => {
                        self.policy.write().await.approve_for_session(&spec.name);
                        Ok((Some(record), None))
                    }
                    ApprovalDecision::Deny { reason } => {
                        let msg = reason.unwrap_or_else(|| "denied by operator".to_owned());
                        Ok((
                            Some(record),
                            Some(ToolOutput::error(format!("tool call denied: {msg}"))),
                        ))
                    }
                }
            }
        }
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
        let tool_ctx = ToolContext {
            session_id: self.session_id,
            turn_id,
            call_id: call_id.clone(),
            workspace_root: self.workspace_root.clone(),
            sandbox: Arc::clone(&self.sandbox),
            cancel: call_cancel.clone(),
            progress: ProgressSender::new(prog_tx),
        };

        let timeout_dur = self.default_tool_timeout;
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

        // `exec_fut` 已离开作用域释放 `tool_ctx`；若工具正常退出或超时优雅收尾则刷出进度消息
        match timed_out_grace_ok {
            Some(true) => {
                let _ = tokio::time::timeout(Duration::from_millis(50), progress_task).await;
            }
            Some(false) => {
                progress_task.abort();
            }
            None => {
                let _ = progress_task.await;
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

    async fn finish_outcome(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        tool_name: &str,
        output: ToolOutput,
        approval_record: Option<ApprovalRecord>,
    ) -> ToolCallOutcome {
        let preview = output.preview(200);
        let _ = self
            .event_tx
            .send(AgentEvent::ToolFinished {
                turn_id,
                call_id: call_id.clone(),
                tool_name: tool_name.to_owned(),
                is_error: output.is_error,
                output_preview: preview,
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
        }
    }
}
