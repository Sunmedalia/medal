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
    AgentEvent, ApprovalDecision, ContentBlock, ErrorCode, PolicyDecision, SessionId, TodoItem,
    TokenUsage, ToolCall, ToolCallId, ToolOutputBlock, ToolSpec, TurnId,
};
use serde_json::Value;
use tokio::sync::{Mutex, RwLock, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::error::{CoreError, ToolError};
use crate::policy::{PolicyContext, PolicyEngine};
use crate::ports::{
    ExecutionSandbox, Hook, PostToolHookAction, ProgressSender, Tool, ToolContext, ToolHookAction,
    ToolHookContext, ToolOutput, UserQuestionBroker, UserQuestionHandle,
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
    /// 本次工具内部委派子代理产生的额外 Token 消耗。
    pub delegated_usage: TokenUsage,
    /// 本次工具产生的会话任务清单快照更新（如 `todo_write`）。
    pub todo_update: Option<Vec<TodoItem>>,
}

/// 统一执行并发/串行批次与 6 步拦截管线的工具执行器。
#[derive(Clone)]
pub(crate) struct ToolPipeline {
    pub(crate) session_id: SessionId,
    pub(crate) workspace_root: PathBuf,
    pub(crate) is_subagent: bool,
    pub(crate) allow_user_questions: bool,
    pub(crate) sandbox_enabled: bool,
    pub(crate) default_tool_timeout: Duration,
    pub(crate) truncation: TruncationConfig,
    pub(crate) max_batch_inline_bytes: usize,
    pub(crate) registry: Arc<ToolRegistry>,
    pub(crate) sandbox: Arc<dyn ExecutionSandbox>,
    pub(crate) policy: Arc<RwLock<PolicyEngine>>,
    pub(crate) policy_revision: Arc<watch::Sender<u64>>,
    pub(crate) hooks: Arc<Vec<Arc<dyn Hook>>>,
    pub(crate) approvals: ApprovalBroker,
    pub(crate) questions: UserQuestionBroker,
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

enum CallExecution {
    Finished {
        outcome: ToolCallOutcome,
        failure: Option<CoreError>,
    },
    PendingFinish {
        call_id: ToolCallId,
        tool_name: String,
        output: ToolOutput,
        approval_record: Option<ApprovalRecord>,
        failure: Option<CoreError>,
    },
}

fn inline_text_bytes(output: &ToolOutput) -> usize {
    let mut bytes = 0usize;
    let mut has_non_empty = false;
    for block in &output.content {
        if let ToolOutputBlock::Text { text } = block {
            if has_non_empty {
                bytes = bytes.saturating_add(1);
            }
            bytes = bytes.saturating_add(text.len());
            if !text.is_empty() {
                has_non_empty = true;
            }
        }
    }
    bytes
}

/// 按水位填充算法计算并行批次的单调用内联字节上限：
/// 保留小输出原样不截断，仅把超出公平水位的超大输出统一压低至同一水位线，确保批次总字节 `<= budget`。
fn compute_water_level(sizes: &[usize], budget: usize) -> usize {
    let mut sorted = sizes.to_vec();
    sorted.sort_unstable();
    let mut remaining_budget = budget;
    let len = sorted.len();
    for (idx, &size) in sorted.iter().enumerate() {
        let remaining_count = len - idx;
        let fair_share = remaining_budget / remaining_count;
        if size <= fair_share {
            remaining_budget = remaining_budget.saturating_sub(size);
        } else {
            return fair_share;
        }
    }
    budget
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
        delegated_usage: TokenUsage::default(),
        todo_update: None,
    }
}

impl ToolPipeline {
    /// 按 [`partition_tool_calls`] 划分的因果批次执行整组工具调用。
    #[allow(clippy::too_many_lines)]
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
                        return CallExecution::Finished {
                            outcome: interrupted_outcome(call.id),
                            failure: Some(CoreError::Cancelled),
                        };
                    }
                    let pre_err = malformed_inputs.get(&call.id).cloned();
                    let exec = self
                        .execute_call(turn_id, call, pre_err, token.clone())
                        .await;
                    let is_cancelled = match &exec {
                        CallExecution::Finished { failure, .. }
                        | CallExecution::PendingFinish { failure, .. } => {
                            matches!(failure, Some(CoreError::Cancelled))
                        }
                    };
                    if is_cancelled {
                        token.cancel();
                    }
                    exec
                }
            }))
            .await;

            // 先按单调用上限统计各调用的内联字节，仅当并行批次总字节超过 max_batch_inline_bytes 时
            // 启用水位填充算法，保护小输出不被误伤同时严守任意并发度下的批次总预算上限。
            let capped_sizes: Vec<usize> = results
                .iter()
                .filter_map(|exec| match exec {
                    CallExecution::PendingFinish { output, .. } => {
                        Some(inline_text_bytes(output).min(self.truncation.max_inline_bytes))
                    }
                    CallExecution::Finished { .. } => None,
                })
                .collect();
            let total_inline: usize = capped_sizes.iter().copied().sum();
            let effective_cap = if capped_sizes.len() > 1
                && self.max_batch_inline_bytes > 0
                && total_inline > self.max_batch_inline_bytes
            {
                let water_level = compute_water_level(&capped_sizes, self.max_batch_inline_bytes);
                self.truncation.max_inline_bytes.min(water_level)
            } else {
                self.truncation.max_inline_bytes
            };
            let effective_truncation = TruncationConfig {
                max_inline_bytes: effective_cap,
                spill_dir: self.truncation.spill_dir.clone(),
            };

            for exec in results {
                match exec {
                    CallExecution::Finished {
                        outcome,
                        failure: err,
                    } => {
                        if let Some(err) = err
                            && matches!(failure, None | Some(CoreError::Cancelled))
                        {
                            // 兄弟任务的级联取消不能掩盖最初的执行错误。
                            failure = Some(err);
                        }
                        outcomes.push(outcome);
                    }
                    CallExecution::PendingFinish {
                        call_id,
                        tool_name,
                        output,
                        approval_record,
                        failure: err,
                    } => {
                        if let Some(err) = err
                            && matches!(failure, None | Some(CoreError::Cancelled))
                        {
                            failure = Some(err);
                        }
                        let truncated =
                            truncate_tool_output(output, &call_id, &effective_truncation).await;
                        let outcome = self
                            .finish_outcome(
                                turn_id,
                                &call_id,
                                &tool_name,
                                truncated,
                                approval_record,
                            )
                            .await;
                        outcomes.push(outcome);
                    }
                }
            }
        }
        (outcomes, failure)
    }

    #[allow(clippy::too_many_lines)]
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
                return self
                    .emit_started_and_pending(
                        turn_id,
                        call.id,
                        call.name,
                        &call.input,
                        err_out,
                        None,
                    )
                    .await;
            }

            // 步骤 1：查找工具（未找到则以模型可自纠错错误返回）
            let Some(tool) = self.registry.get(&call.name) else {
                let err_out = ToolOutput::error(format!("unknown tool '{}'", call.name));
                return self
                    .emit_started_and_pending(
                        turn_id,
                        call.id,
                        call.name,
                        &call.input,
                        err_out,
                        None,
                    )
                    .await;
            };
            let spec = tool.spec();

            // 步骤 2：PreToolUse 钩子（可改写参数或提前阻断，并响应取消信号）
            let mut input = call.input;
            match self
                .run_pre_hooks(turn_id, &call.id, &spec, &mut input, &cancel)
                .await
            {
                Ok(Some(blocked_out)) => {
                    return self
                        .emit_started_and_pending(
                            turn_id,
                            call.id,
                            spec.name,
                            &input,
                            blocked_out,
                            None,
                        )
                        .await;
                }
                Ok(None) => {}
                Err(CoreError::Cancelled) => {
                    return CallExecution::Finished {
                        outcome: interrupted_outcome(call.id),
                        failure: Some(CoreError::Cancelled),
                    };
                }
                Err(err) => {
                    // 单个工具的前置钩子异常隔离为该 call_id 的错误结果，绝不取消健康兄弟工具或中止 Turn。
                    self.emit_recoverable_tool_error(turn_id, &err).await;
                    return self
                        .emit_started_and_pending(
                            turn_id,
                            call.id,
                            spec.name,
                            &input,
                            ToolOutput::error(
                                "Tool hook failed. Verify side effects before retrying.",
                            ),
                            None,
                        )
                        .await;
                }
            }

            // 步骤 3：PolicyEngine 策略评估与必要时的人工审批挂起
            let (approval_record, policy_blocked) = match self
                .evaluate_policy_and_approve(turn_id, &call.id, &spec, &input, &cancel)
                .await
            {
                Ok(res) => res,
                Err(err) => {
                    return CallExecution::Finished {
                        outcome: interrupted_outcome(call.id),
                        failure: Some(err),
                    };
                }
            };
            if let Some(denied_out) = policy_blocked {
                return self
                    .emit_started_and_pending(
                        turn_id,
                        call.id,
                        spec.name,
                        &input,
                        denied_out,
                        approval_record,
                    )
                    .await;
            }

            // 步骤 4-6：发射 ToolStarted、受控执行与后置脱敏钩子（截断落盘与 ToolFinished 交由批次水位收口）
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
        let event_input = summarize_tool_input(&hook_input);
        let _ = self
            .event_tx
            .send(AgentEvent::ToolStarted {
                turn_id,
                call_id: call_id.clone(),
                tool_name: spec.name.clone(),
                input: Some(event_input),
            })
            .await;

        let result = async {
            let raw = self
                .invoke_tool_with_progress(turn_id, &call_id, tool, input, cancel.clone())
                .await?;
            self.run_post_hooks(turn_id, &call_id, &spec, &hook_input, raw, &cancel)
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
            approval_record,
            failure,
        }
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

    async fn evaluate_policy_snapshot(
        &self,
        spec: &ToolSpec,
        input: &Value,
    ) -> crate::policy::PolicyEvaluation {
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
    }

    async fn evaluate_policy_and_approve(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        spec: &ToolSpec,
        input: &Value,
        cancel: &CancellationToken,
    ) -> Result<(Option<ApprovalRecord>, Option<ToolOutput>), CoreError> {
        // 设计意图：先订阅策略版本号再短暂持有读锁评估，等待人工确认前彻底释放锁；
        // 并行批次内任一兄弟任务授予 ApproveForSession / ApprovePatternForSession 时，
        // 其余挂起等待的兄弟任务会立刻唤醒重评估并自动放行。
        let mut rev_rx = self.policy_revision.subscribe();
        let _ = rev_rx.borrow_and_update();

        let eval = self.evaluate_policy_snapshot(spec, input).await;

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
                self.wait_for_approval(turn_id, call_id, spec, input, reason, &mut rev_rx, cancel)
                    .await
            }
        }
    }

    #[expect(clippy::too_many_arguments, reason = "internal approval helper")]
    async fn wait_for_approval(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        spec: &ToolSpec,
        input: &Value,
        mut reason: String,
        rev_rx: &mut watch::Receiver<u64>,
        cancel: &CancellationToken,
    ) -> Result<(Option<ApprovalRecord>, Option<ToolOutput>), CoreError> {
        // 注册并发送审批请求前再复核一次策略版本号，消除兄弟并行任务刚授予会话放行时的多余弹窗
        if let Some(early) = self
            .recheck_policy_revision(spec, input, &mut reason, rev_rx)
            .await
        {
            return Ok(early);
        }

        // 严格先注册 oneshot 再发事件，彻底消除快速自动审批场景下的竞态丢消息
        let mut rx = self.approvals.register(call_id.clone()).await;
        if self
            .event_tx
            .send(AgentEvent::ApprovalRequested {
                turn_id,
                call_id: call_id.clone(),
                tool_name: spec.name.clone(),
                input: input.clone(),
                capability: spec.capability,
                reason,
            })
            .await
            .is_err()
        {
            self.approvals.remove(call_id).await;
            return Err(CoreError::Cancelled);
        }

        let decision = loop {
            tokio::select! {
                () = cancel.cancelled() => {
                    self.approvals.remove(call_id).await;
                    return Err(CoreError::Cancelled);
                }
                res = &mut rx => match res {
                    Ok(dec) => break dec,
                    Err(_) => return Err(CoreError::Cancelled),
                },
                changed = rev_rx.changed() => {
                    if changed.is_err() {
                        continue;
                    }
                    let re_eval = self.evaluate_policy_snapshot(spec, input).await;
                    match re_eval.decision {
                        PolicyDecision::Allow => {
                            self.approvals.remove(call_id).await;
                            return Ok((None, None));
                        }
                        PolicyDecision::Deny { reason } => {
                            self.approvals.remove(call_id).await;
                            return Ok((
                                None,
                                Some(ToolOutput::error(format!(
                                    "denied by policy '{}': {reason}",
                                    re_eval.matched_policy
                                ))),
                            ));
                        }
                        PolicyDecision::Ask { .. } => {}
                    }
                }
            }
        };

        Ok(self
            .apply_approval_decision(turn_id, call_id, spec, decision)
            .await)
    }

    async fn apply_approval_decision(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        spec: &ToolSpec,
        decision: ApprovalDecision,
    ) -> (Option<ApprovalRecord>, Option<ToolOutput>) {
        let mut record = ApprovalRecord {
            turn_id,
            call_id: call_id.clone(),
            tool_name: spec.name.clone(),
            decision: decision.clone(),
        };

        match decision {
            ApprovalDecision::ApproveOnce => (Some(record), None),
            ApprovalDecision::ApproveForSession => {
                self.policy.write().await.approve_for_session(&spec.name);
                self.policy_revision
                    .send_modify(|rev| *rev = rev.wrapping_add(1));
                (Some(record), None)
            }
            ApprovalDecision::ApprovePatternForSession { pattern } => {
                let accepted = self
                    .policy
                    .write()
                    .await
                    .approve_pattern_for_session(&spec.name, &pattern);
                if accepted {
                    self.policy_revision
                        .send_modify(|rev| *rev = rev.wrapping_add(1));
                } else {
                    tracing::warn!(
                        tool = %spec.name,
                        pattern = %pattern,
                        "rejected unsafe session approval pattern; recording as ApproveOnce"
                    );
                    record.decision = ApprovalDecision::ApproveOnce;
                }
                (Some(record), None)
            }
            ApprovalDecision::Deny { reason } => {
                let msg = reason.unwrap_or_else(|| "denied by operator".to_owned());
                (
                    Some(record),
                    Some(ToolOutput::error(format!("tool call denied: {msg}"))),
                )
            }
        }
    }

    async fn recheck_policy_revision(
        &self,
        spec: &ToolSpec,
        input: &Value,
        reason: &mut String,
        rev_rx: &mut watch::Receiver<u64>,
    ) -> Option<(Option<ApprovalRecord>, Option<ToolOutput>)> {
        while rev_rx.has_changed().unwrap_or(false) {
            let _ = rev_rx.borrow_and_update();
            let re_eval = self.evaluate_policy_snapshot(spec, input).await;
            match re_eval.decision {
                PolicyDecision::Allow => return Some((None, None)),
                PolicyDecision::Deny {
                    reason: deny_reason,
                } => {
                    return Some((
                        None,
                        Some(ToolOutput::error(format!(
                            "denied by policy '{}': {deny_reason}",
                            re_eval.matched_policy
                        ))),
                    ));
                }
                PolicyDecision::Ask { reason: new_reason } => {
                    *reason = new_reason;
                }
            }
        }
        None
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
            failure: None,
        }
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
            delegated_usage: output.delegated_usage,
            todo_update: output.todo_update,
        }
    }
}

const MAX_TOOL_INPUT_LEAF_BYTES: usize = 16 * 1024;
const MAX_TOOL_INPUT_TOTAL_BYTES: usize = 32 * 1024;

fn summarize_tool_input(input: &Value) -> Value {
    summarize_tool_input_bounded(input, MAX_TOOL_INPUT_TOTAL_BYTES).map_or_else(
        || Value::String("[truncated]".to_owned()),
        |(value, _)| value,
    )
}

// 与紧凑 JSON 编码一致，包含引号、转义、分隔符及截断提示。只扫描预算内的前缀。
fn json_prefix(text: &str, budget: usize) -> (&str, usize) {
    let mut used = 0;
    for (idx, ch) in text.char_indices() {
        let bytes = match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
            '\x00'..='\x1f' => 6,
            _ => ch.len_utf8(),
        };
        if used + bytes > budget {
            return (&text[..idx], used);
        }
        used += bytes;
    }
    (text, used)
}

fn unique_truncated_key(map: &serde_json::Map<String, Value>) -> String {
    if !map.contains_key("_truncated") {
        return "_truncated".to_owned();
    }
    for n in 1usize.. {
        let candidate = format!("_truncated_{n}");
        if !map.contains_key(&candidate) {
            return candidate;
        }
    }
    unreachable!("unbounded range cannot exhaust")
}

fn summarize_tool_input_bounded(input: &Value, budget: usize) -> Option<(Value, usize)> {
    match input {
        Value::Null | Value::Bool(_) | Value::Number(_) => {
            let len = input.to_string().len();
            (len <= budget).then(|| (input.clone(), len))
        }
        Value::String(s) => {
            let cap = budget.checked_sub(2)?.min(MAX_TOOL_INPUT_LEAF_BYTES);
            let (prefix, len) = json_prefix(s, cap);
            if prefix.len() == s.len() {
                return Some((input.clone(), len + 2));
            }
            let suffix = format!("... [{} bytes]", s.len());
            let (prefix, len) = json_prefix(s, cap.checked_sub(suffix.len())?);
            Some((
                Value::String(format!("{prefix}{suffix}")),
                len + suffix.len() + 2,
            ))
        }
        Value::Array(items) => {
            let mut left = budget.checked_sub(2)?;
            let mut out = Vec::new();
            for (idx, item) in items.iter().enumerate() {
                left = left.checked_sub(usize::from(idx > 0))?;
                let rem = items.len() - idx;
                let unit = if rem == 1 { "item" } else { "items" };
                let marker = format!("... [{rem} more {unit}]");
                let reserve = if idx + 1 < items.len() {
                    marker.len() + 3
                } else {
                    0
                };
                if let Some((value, size)) = left
                    .checked_sub(reserve)
                    .and_then(|cap| summarize_tool_input_bounded(item, cap))
                {
                    left -= size;
                    out.push(value);
                } else {
                    left = left.checked_sub(marker.len() + 2)?;
                    out.push(Value::String(marker));
                    break;
                }
            }
            Some((Value::Array(out), budget - left))
        }
        Value::Object(map) => {
            let mut left = budget.checked_sub(2)?;
            let mut out = serde_json::Map::new();
            let trunc_key = unique_truncated_key(map);
            for (idx, (key, val)) in map.iter().enumerate() {
                left = left.checked_sub(usize::from(idx > 0))?;
                let marker = format!("{} more field(s)", map.len() - idx);
                let marker_size = trunc_key.len() + marker.len() + 5;
                let reserve = if idx + 1 < map.len() {
                    marker_size + 1
                } else {
                    0
                };
                let (prefix, len) = json_prefix(key, left);
                let child = left
                    .checked_sub(reserve + len + 3)
                    .filter(|_| prefix.len() == key.len())
                    .and_then(|cap| summarize_tool_input_bounded(val, cap));
                if let Some((value, size)) = child {
                    left -= len + 3 + size;
                    out.insert(key.clone(), value);
                } else {
                    left = left.checked_sub(marker_size)?;
                    out.insert(trunc_key, Value::String(marker));
                    break;
                }
            }
            Some((Value::Object(out), budget - left))
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn serialized_budget_includes_escaped_keys_values_and_markers() {
        let escaped = "\x00\x08\x0c\n\t\r\\\"汉";
        let text = escaped.repeat(3000);
        let small = json!({"str": escaped, "nested": [1, false, null]});
        assert_eq!(summarize_tool_input(&small), small);
        for input in [
            json!([text, text, text]),
            json!({(text.clone()): true}),
            json!({"a": [text, text], "b": text}),
        ] {
            let (summary, size) =
                summarize_tool_input_bounded(&input, MAX_TOOL_INPUT_TOTAL_BYTES).unwrap();
            assert_eq!(serde_json::to_vec(&summary).unwrap().len(), size);
            assert!(size <= MAX_TOOL_INPUT_TOTAL_BYTES);
        }

        // 输入自带 `_truncated` 键时不得覆盖原值，且精确字节统计仍需一致
        let collision = json!({
            "_truncated": "keep",
            "a": text,
            "b": text,
            "c": text,
            "d": text,
        });
        let (summary, size) =
            summarize_tool_input_bounded(&collision, MAX_TOOL_INPUT_TOTAL_BYTES).unwrap();
        assert_eq!(summary["_truncated"], "keep");
        assert!(summary.get("_truncated_1").is_some());
        assert_eq!(serde_json::to_vec(&summary).unwrap().len(), size);
        assert!(size <= MAX_TOOL_INPUT_TOTAL_BYTES);
    }

    #[test]
    fn summarize_tool_input_bounds_total_payload_across_large_arrays_and_objects() {
        let big_items: Vec<Value> = (0..500)
            .map(|i| Value::String(format!("entry-{i:04}-{}", "x".repeat(500))))
            .collect();
        let input = json!({ "items": big_items, "extra": "ignored-when-exhausted" });
        let summarized = summarize_tool_input(&input);
        let serialized = serde_json::to_string(&summarized).unwrap();
        assert!(
            serialized.len() <= MAX_TOOL_INPUT_TOTAL_BYTES,
            "serialized size unexpectedly large: {}",
            serialized.len()
        );
        assert!(serialized.contains("more items") || serialized.contains("_truncated"));
    }

    struct StubPipelineSandbox;

    #[async_trait::async_trait]
    impl ExecutionSandbox for StubPipelineSandbox {
        fn validate_path(
            &self,
            path: &std::path::Path,
            _access: crate::ports::PathAccess,
        ) -> Result<PathBuf, crate::error::SandboxError> {
            Ok(path.to_path_buf())
        }

        async fn exec(
            &self,
            _spec: crate::ports::CommandSpec,
            _cancel: CancellationToken,
        ) -> Result<crate::ports::CommandOutput, crate::error::SandboxError> {
            Ok(crate::ports::CommandOutput {
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
            })
        }
    }

    struct LeakingProgressTool;

    #[async_trait::async_trait]
    impl Tool for LeakingProgressTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "leak_prog".to_owned(),
                description: "leaks ProgressSender into background task".to_owned(),
                input_schema: json!({"type": "object"}),
                concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
                capability: medal_protocol::CapabilityKind::FsRead,
            }
        }

        async fn execute(&self, ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
            let leaked = ctx.progress.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                leaked.emit("too late");
            });
            ctx.progress.emit("starting");
            Ok(ToolOutput::text("done"))
        }
    }

    struct AskReadTool;

    #[async_trait::async_trait]
    impl Tool for AskReadTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "ask_read".to_owned(),
                description: "read-only tool that requires approval".to_owned(),
                input_schema: json!({"type": "object"}),
                concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
                capability: medal_protocol::CapabilityKind::FsRead,
            }
        }

        async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
            let tag = input["tag"].as_str().unwrap_or("ok");
            Ok(ToolOutput::text(format!("read:{tag}")))
        }
    }

    struct BlockingHook;

    #[async_trait::async_trait]
    impl Hook for BlockingHook {
        fn name(&self) -> &'static str {
            "blocking-hook"
        }

        async fn before_tool(&self, ctx: &ToolHookContext) -> Result<ToolHookAction, CoreError> {
            if ctx.input.get("block").and_then(Value::as_bool) == Some(true) {
                Ok(ToolHookAction::Block {
                    reason: "blocked by hook".to_owned(),
                })
            } else {
                Ok(ToolHookAction::Continue)
            }
        }
    }

    fn make_test_pipeline(
        registry: ToolRegistry,
        policy: PolicyEngine,
        hooks: Vec<Arc<dyn Hook>>,
    ) -> (ToolPipeline, mpsc::Receiver<AgentEvent>) {
        let (event_tx, event_rx) = mpsc::channel(64);
        let (rev_tx, _rev_rx) = watch::channel(0_u64);
        let pipeline = ToolPipeline {
            session_id: SessionId::new(),
            workspace_root: PathBuf::from("/tmp"),
            is_subagent: false,
            allow_user_questions: false,
            sandbox_enabled: true,
            default_tool_timeout: Duration::from_secs(5),
            truncation: TruncationConfig::default(),
            max_batch_inline_bytes: 96 * 1024,
            registry: Arc::new(registry),
            sandbox: Arc::new(StubPipelineSandbox),
            policy: Arc::new(RwLock::new(policy)),
            policy_revision: Arc::new(rev_tx),
            hooks: Arc::new(hooks),
            approvals: ApprovalBroker::new(),
            questions: UserQuestionBroker::new(),
            event_tx,
        };
        (pipeline, event_rx)
    }

    #[tokio::test]
    async fn leaked_progress_sender_does_not_hang_pipeline() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(LeakingProgressTool)).unwrap();
        let (pipeline, _rx) = make_test_pipeline(reg, PolicyEngine::safe_defaults(), Vec::new());

        let call = ToolCall {
            id: ToolCallId::new("c_leak").unwrap(),
            name: "leak_prog".to_owned(),
            input: json!({}),
        };
        let (outcomes, err) = tokio::time::timeout(
            Duration::from_secs(2),
            pipeline.execute_batches(
                TurnId::new(),
                vec![call],
                &MalformedInputMap::new(),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("pipeline must not hang when tool leaks ProgressSender");

        assert!(err.is_none());
        assert_eq!(outcomes.len(), 1);
    }

    #[tokio::test]
    async fn closed_event_channel_cancels_approval_instead_of_hanging() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(AskReadTool)).unwrap();
        let mut policy = PolicyEngine::safe_defaults();
        policy.prepend_policy(Arc::new(crate::policy::RulePolicy::new(vec![
            crate::policy::PolicyRule {
                id: "ask-all-read".to_owned(),
                tool_pattern: Some("ask_read".to_owned()),
                capability: None,
                action: crate::policy::PolicyAction::Ask,
                hard_deny: false,
                reason: Some("confirm".to_owned()),
            },
        ])));

        let (pipeline, event_rx) = make_test_pipeline(reg, policy, Vec::new());
        drop(event_rx);

        let call = ToolCall {
            id: ToolCallId::new("c_closed").unwrap(),
            name: "ask_read".to_owned(),
            input: json!({}),
        };
        let (_outcomes, err) = tokio::time::timeout(
            Duration::from_secs(2),
            pipeline.execute_batches(
                TurnId::new(),
                vec![call],
                &MalformedInputMap::new(),
                CancellationToken::new(),
            ),
        )
        .await
        .expect("approval wait must not hang when event_rx is dropped");
        assert!(matches!(err, Some(CoreError::Cancelled)));
    }

    #[tokio::test]
    async fn tool_started_and_finished_are_paired_across_all_early_error_paths() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(AskReadTool)).unwrap();
        let mut policy = PolicyEngine::safe_defaults();
        policy.prepend_policy(Arc::new(crate::policy::RulePolicy::new(vec![
            crate::policy::PolicyRule {
                id: "deny-ask-read".to_owned(),
                tool_pattern: Some("ask_read".to_owned()),
                capability: None,
                action: crate::policy::PolicyAction::Deny,
                hard_deny: false,
                reason: Some("denied".to_owned()),
            },
        ])));
        let (pipeline, mut event_rx) =
            make_test_pipeline(reg, policy, vec![Arc::new(BlockingHook)]);

        let id_bad_json = ToolCallId::new("c1").unwrap();
        let id_unknown = ToolCallId::new("c2").unwrap();
        let id_hook = ToolCallId::new("c3").unwrap();
        let id_policy = ToolCallId::new("c4").unwrap();
        let mut malformed = MalformedInputMap::new();
        malformed.insert(id_bad_json.clone(), "expected EOF".to_owned());

        let calls = vec![
            ToolCall {
                id: id_bad_json.clone(),
                name: "ask_read".to_owned(),
                input: Value::String("{bad".to_owned()),
            },
            ToolCall {
                id: id_unknown.clone(),
                name: "no_such_tool".to_owned(),
                input: json!({}),
            },
            ToolCall {
                id: id_hook.clone(),
                name: "ask_read".to_owned(),
                input: json!({"block": true}),
            },
            ToolCall {
                id: id_policy.clone(),
                name: "ask_read".to_owned(),
                input: json!({}),
            },
        ];

        let (outcomes, err) = pipeline
            .execute_batches(TurnId::new(), calls, &malformed, CancellationToken::new())
            .await;
        assert!(err.is_none());
        assert_eq!(outcomes.len(), 4);
        drop(pipeline);

        let mut started = Vec::new();
        let mut finished = Vec::new();
        while let Some(evt) = event_rx.recv().await {
            match evt {
                AgentEvent::ToolStarted { call_id, .. } => started.push(call_id),
                AgentEvent::ToolFinished { call_id, .. } => finished.push(call_id),
                _ => {}
            }
        }
        assert_eq!(started.len(), 4);
        assert_eq!(finished.len(), 4);
        for id in [id_bad_json, id_unknown, id_hook, id_policy] {
            assert!(started.contains(&id), "missing ToolStarted for {id}");
            assert!(finished.contains(&id), "missing ToolFinished for {id}");
        }
    }

    #[tokio::test]
    async fn parallel_batch_approve_for_session_unblocks_sibling_waiting_asks() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(AskReadTool)).unwrap();
        let mut policy = PolicyEngine::safe_defaults();
        policy.prepend_policy(Arc::new(crate::policy::RulePolicy::new(vec![
            crate::policy::PolicyRule {
                id: "ask-all-read".to_owned(),
                tool_pattern: Some("ask_read".to_owned()),
                capability: None,
                action: crate::policy::PolicyAction::Ask,
                hard_deny: false,
                reason: Some("confirm".to_owned()),
            },
        ])));

        let (pipeline, mut event_rx) = make_test_pipeline(reg, policy, Vec::new());
        let approvals = pipeline.approvals.clone();

        let calls = vec![
            ToolCall {
                id: ToolCallId::new("p1").unwrap(),
                name: "ask_read".to_owned(),
                input: json!({"tag": "a"}),
            },
            ToolCall {
                id: ToolCallId::new("p2").unwrap(),
                name: "ask_read".to_owned(),
                input: json!({"tag": "b"}),
            },
            ToolCall {
                id: ToolCallId::new("p3").unwrap(),
                name: "ask_read".to_owned(),
                input: json!({"tag": "c"}),
            },
        ];

        let exec_task = tokio::spawn(async move {
            pipeline
                .execute_batches(
                    TurnId::new(),
                    calls,
                    &MalformedInputMap::new(),
                    CancellationToken::new(),
                )
                .await
        });

        // 等待全部 3 个并行调用都挂起在 ApprovalRequested，然后只答复第 1 个 ApproveForSession
        let mut first_id = None;
        let mut ask_count = 0usize;
        while ask_count < 3 {
            let evt = tokio::time::timeout(Duration::from_secs(2), event_rx.recv())
                .await
                .unwrap()
                .unwrap();
            if let AgentEvent::ApprovalRequested { call_id, .. } = evt {
                if first_id.is_none() {
                    first_id = Some(call_id);
                }
                ask_count += 1;
            }
        }
        assert!(
            approvals
                .resolve(&first_id.unwrap(), ApprovalDecision::ApproveForSession)
                .await
        );

        let (outcomes, err) = tokio::time::timeout(Duration::from_secs(2), exec_task)
            .await
            .expect("sibling asks must unblock after ApproveForSession")
            .unwrap();
        assert!(err.is_none());
        assert_eq!(outcomes.len(), 3);
        let dump = format!("{outcomes:?}");
        assert!(dump.contains("read:a"));
        assert!(dump.contains("read:b"));
        assert!(dump.contains("read:c"));
    }

    #[tokio::test]
    async fn wait_for_approval_rechecks_policy_revision_before_emitting_prompt() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(AskReadTool)).unwrap();
        let mut policy = PolicyEngine::safe_defaults();
        policy.prepend_policy(Arc::new(crate::policy::RulePolicy::new(vec![
            crate::policy::PolicyRule {
                id: "ask-all-read".to_owned(),
                tool_pattern: Some("ask_read".to_owned()),
                capability: None,
                action: crate::policy::PolicyAction::Ask,
                hard_deny: false,
                reason: Some("confirm".to_owned()),
            },
        ])));

        let (pipeline, mut event_rx) = make_test_pipeline(reg, policy, Vec::new());
        let spec = AskReadTool.spec();
        let call_id = ToolCallId::new("c_pre_rev").unwrap();

        // 模拟初次评估 Ask 之后、尚未发射 ApprovalRequested 之前，兄弟并行任务已授予会话放行
        let mut rev_rx = pipeline.policy_revision.subscribe();
        let _ = rev_rx.borrow_and_update();
        pipeline
            .policy
            .write()
            .await
            .approve_for_session("ask_read");
        pipeline
            .policy_revision
            .send_modify(|rev| *rev = rev.wrapping_add(1));

        let (record, blocked) = pipeline
            .wait_for_approval(
                TurnId::new(),
                &call_id,
                &spec,
                &json!({"tag": "fast"}),
                "confirm".to_owned(),
                &mut rev_rx,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(record.is_none());
        assert!(blocked.is_none());
        assert!(
            event_rx.try_recv().is_err(),
            "must not emit spurious ApprovalRequested when policy revision already approved"
        );
    }

    struct InternalFaultReadTool;

    #[async_trait::async_trait]
    impl Tool for InternalFaultReadTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "faulty_read".to_owned(),
                description: "returns ToolError::Internal".to_owned(),
                input_schema: json!({"type": "object"}),
                concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
                capability: medal_protocol::CapabilityKind::FsRead,
            }
        }

        async fn execute(&self, _ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
            Err(ToolError::Internal {
                message: "secret internal stack trace".to_owned(),
            })
        }
    }

    struct BulkReadTool(usize);

    #[async_trait::async_trait]
    impl Tool for BulkReadTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "bulk_read".to_owned(),
                description: "emits large read output".to_owned(),
                input_schema: json!({"type": "object"}),
                concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
                capability: medal_protocol::CapabilityKind::FsRead,
            }
        }

        async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
            let tag = input["tag"].as_str().unwrap_or("x");
            let line = format!("{tag}:0123456789abcdef\n");
            let reps = (self.0 / line.len()).max(1);
            Ok(ToolOutput::text(line.repeat(reps)))
        }
    }

    #[tokio::test]
    async fn internal_tool_error_is_isolated_without_cancelling_parallel_siblings() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(InternalFaultReadTool)).unwrap();
        reg.register(Arc::new(AskReadTool)).unwrap();
        let (pipeline, mut event_rx) =
            make_test_pipeline(reg, PolicyEngine::safe_defaults(), Vec::new());

        let calls = vec![
            ToolCall {
                id: ToolCallId::new("bad_1").unwrap(),
                name: "faulty_read".to_owned(),
                input: json!({}),
            },
            ToolCall {
                id: ToolCallId::new("good_2").unwrap(),
                name: "ask_read".to_owned(),
                input: json!({"tag": "healthy_sibling"}),
            },
        ];

        let (outcomes, failure) = pipeline
            .execute_batches(
                TurnId::new(),
                calls,
                &MalformedInputMap::new(),
                CancellationToken::new(),
            )
            .await;

        assert!(
            failure.is_none(),
            "internal tool error must be isolated, not fail the batch"
        );
        assert_eq!(outcomes.len(), 2);
        let bad_dump = format!("{:?}", outcomes[0].result_block);
        assert!(bad_dump.contains("is_error: true"));
        assert!(!bad_dump.contains("secret internal stack trace"));
        let good_dump = format!("{:?}", outcomes[1].result_block);
        assert!(good_dump.contains("is_error: false"));
        assert!(good_dump.contains("read:healthy_sibling"));

        drop(pipeline);
        let mut saw_recoverable_err = false;
        while let Some(evt) = event_rx.recv().await {
            if matches!(
                evt,
                AgentEvent::Error {
                    recoverable: true,
                    code: ErrorCode::Tool,
                    ..
                }
            ) {
                saw_recoverable_err = true;
            }
        }
        assert!(saw_recoverable_err);
    }

    #[tokio::test]
    async fn parallel_batch_enforces_aggregate_inline_budget_and_populates_spill_metadata() {
        let spill = tempfile::tempdir().unwrap();
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(BulkReadTool(20_000))).unwrap();
        let (mut pipeline, mut event_rx) =
            make_test_pipeline(reg, PolicyEngine::safe_defaults(), Vec::new());
        pipeline.truncation = TruncationConfig {
            max_inline_bytes: 32 * 1024,
            spill_dir: Some(spill.path().to_path_buf()),
        };
        pipeline.max_batch_inline_bytes = 24 * 1024; // 4 parallel calls -> 6 KiB each

        let calls: Vec<ToolCall> = (0..4)
            .map(|i| ToolCall {
                id: ToolCallId::new(format!("b{i}")).unwrap(),
                name: "bulk_read".to_owned(),
                input: json!({"tag": format!("f{i}")}),
            })
            .collect();

        let (outcomes, failure) = pipeline
            .execute_batches(
                TurnId::new(),
                calls,
                &MalformedInputMap::new(),
                CancellationToken::new(),
            )
            .await;
        assert!(failure.is_none());
        assert_eq!(outcomes.len(), 4);

        drop(pipeline);
        let mut finished_spills = Vec::new();
        while let Some(evt) = event_rx.recv().await {
            if let AgentEvent::ToolFinished {
                call_id,
                spill_path,
                original_output_bytes,
                ..
            } = evt
            {
                finished_spills.push((call_id, spill_path, original_output_bytes));
            }
        }
        assert_eq!(finished_spills.len(), 4);
        for (_, spill_path, orig) in finished_spills {
            let path = spill_path.expect("expected spill_path on ToolFinished");
            assert!(std::path::Path::new(&path).exists());
            assert!(orig.unwrap_or(0) >= 19_000);
        }
    }

    struct SizedReadTool;

    #[async_trait::async_trait]
    impl Tool for SizedReadTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "sized_read".to_owned(),
                description: "returns exact-sized text payload".to_owned(),
                input_schema: json!({"type": "object"}),
                concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
                capability: medal_protocol::CapabilityKind::FsRead,
            }
        }

        async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
            let bytes = usize::try_from(input["bytes"].as_u64().unwrap_or(200)).unwrap_or(200);
            Ok(ToolOutput::text("x".repeat(bytes)))
        }
    }

    fn outcome_inline_text_bytes(outcome: &ToolCallOutcome) -> usize {
        let ContentBlock::ToolResult { content, .. } = &outcome.result_block else {
            return 0;
        };
        content
            .iter()
            .filter_map(|b| match b {
                ToolOutputBlock::Text { text } => Some(text.len()),
                _ => None,
            })
            .sum()
    }

    #[tokio::test]
    async fn water_filling_preserves_large_output_alongside_small_siblings_and_caps_wide_batches() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(SizedReadTool)).unwrap();
        let (mut pipeline, mut rx) =
            make_test_pipeline(reg, PolicyEngine::safe_defaults(), Vec::new());
        let drain_task = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        pipeline.truncation = TruncationConfig {
            max_inline_bytes: 32 * 1024,
            spill_dir: None,
        };
        pipeline.max_batch_inline_bytes = 96 * 1024;

        // (a) 7x200B + 1x28KiB = ~29.4KiB <= 96KiB -> 28KiB 输出必须 100% 完整保留无截断
        let mut skewed_calls: Vec<ToolCall> = (0..7)
            .map(|i| ToolCall {
                id: ToolCallId::new(format!("small_{i}")).unwrap(),
                name: "sized_read".to_owned(),
                input: json!({"bytes": 200}),
            })
            .collect();
        skewed_calls.push(ToolCall {
            id: ToolCallId::new("big_one").unwrap(),
            name: "sized_read".to_owned(),
            input: json!({"bytes": 28 * 1024}),
        });
        let (skewed_outcomes, failure) = pipeline
            .execute_batches(
                TurnId::new(),
                skewed_calls,
                &MalformedInputMap::new(),
                CancellationToken::new(),
            )
            .await;
        assert!(failure.is_none());
        assert_eq!(skewed_outcomes.len(), 8);
        assert_eq!(outcome_inline_text_bytes(&skewed_outcomes[7]), 28 * 1024);
        assert!(!format!("{:?}", skewed_outcomes[7].result_block).contains("TruncatedNotice"));

        // (b) 30x6KiB = 180KiB > 96KiB -> 即使超过 24 路并发，总内联字节也必须严守 <= 96KiB
        let wide_calls: Vec<ToolCall> = (0..30)
            .map(|i| ToolCall {
                id: ToolCallId::new(format!("wide_{i}")).unwrap(),
                name: "sized_read".to_owned(),
                input: json!({"bytes": 6 * 1024}),
            })
            .collect();
        let (wide_outcomes, failure) = pipeline
            .execute_batches(
                TurnId::new(),
                wide_calls,
                &MalformedInputMap::new(),
                CancellationToken::new(),
            )
            .await;
        assert!(failure.is_none());
        assert_eq!(wide_outcomes.len(), 30);
        let total_bytes: usize = wide_outcomes.iter().map(outcome_inline_text_bytes).sum();
        assert!(
            total_bytes <= 96 * 1024,
            "expected aggregate inline bytes <= 96KiB, got {total_bytes}"
        );
        drop(pipeline);
        let _ = drain_task.await;
    }
}
