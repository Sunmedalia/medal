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

mod approval;
mod budget;
mod execute;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use medal_protocol::{
    AgentEvent, ContentBlock, SessionId, TodoItem, TokenUsage, ToolCall, ToolCallId, TurnId,
};
use tokio::sync::{RwLock, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::error::CoreError;
use crate::policy::PolicyEngine;
use crate::ports::{ExecutionSandbox, Hook, UserQuestionBroker};
use crate::scheduler::{ExecutionBatch, partition_tool_calls};
use crate::tool::ToolRegistry;
use crate::truncation::{TruncationConfig, truncate_tool_output};

pub use approval::{ApprovalBroker, ApprovalRecord};
use budget::{compute_water_level, inline_text_bytes, interrupted_outcome};
use execute::CallExecution;

/// 单次工具调用经 6 步管线处理后的完整结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCallOutcome {
    /// 关联调用 ID。
    pub call_id: ToolCallId,
    /// 将写入 `EntryPayload::ToolResults` 并喂回模型的 [`ContentBlock::ToolResult`]。
    pub result_block: ContentBlock,
    /// 若本次调用经过了人工审批，附带其首次审批审计记录。
    pub approval_record: Option<ApprovalRecord>,
    /// 若本次调用触发了原地沙箱重试二次审批，追加保留后续审批审计记录（绝不覆盖首次记录）。
    pub extra_approval_records: Vec<ApprovalRecord>,
    /// 本次工具内部委派子代理产生的额外 Token 消耗。
    pub delegated_usage: TokenUsage,
    /// 本次工具产生的会话任务清单快照更新（如 `todo_write`）。
    pub todo_update: Option<Vec<TodoItem>>,
}

/// 统一执行并发/串行批次与 6 步拦截管线的工具执行器。
#[derive(Clone)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct ToolPipeline {
    pub(crate) recent_tools: Vec<String>,
    pub(crate) user_intent: String,
    pub(crate) session_id: SessionId,
    pub(crate) workspace_root: PathBuf,
    pub(crate) is_subagent: bool,
    pub(crate) allow_user_questions: bool,
    pub(crate) sandbox_enabled: bool,
    pub(crate) read_only_locked: bool,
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
            let results = self
                .run_batch(turn_id, calls, malformed_inputs, &batch_cancel)
                .await;
            let truncation = self.batch_truncation_config(&results);
            self.finalize_batch(turn_id, results, &truncation, &mut outcomes, &mut failure)
                .await;
        }
        (outcomes, failure)
    }

    async fn run_batch(
        &self,
        turn_id: TurnId,
        calls: Vec<ToolCall>,
        malformed_inputs: &MalformedInputMap,
        batch_cancel: &CancellationToken,
    ) -> Vec<CallExecution> {
        join_all(calls.into_iter().map(|call| {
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
        .await
    }

    fn batch_truncation_config(&self, results: &[CallExecution]) -> TruncationConfig {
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
        TruncationConfig {
            max_inline_bytes: effective_cap,
            spill_dir: self.truncation.spill_dir.clone(),
        }
    }

    async fn finalize_batch(
        &self,
        turn_id: TurnId,
        results: Vec<CallExecution>,
        truncation: &TruncationConfig,
        outcomes: &mut Vec<ToolCallOutcome>,
        failure: &mut Option<CoreError>,
    ) {
        for exec in results {
            match exec {
                CallExecution::Finished {
                    outcome,
                    failure: err,
                } => {
                    record_first_non_cancel_failure(failure, err);
                    outcomes.push(outcome);
                }
                CallExecution::PendingFinish {
                    call_id,
                    tool_name,
                    output,
                    approval_record,
                    extra_approval_records,
                    failure: err,
                } => {
                    record_first_non_cancel_failure(failure, err);
                    let truncated = truncate_tool_output(output, &call_id, truncation).await;
                    let outcome = self
                        .finish_outcome(
                            turn_id,
                            &call_id,
                            &tool_name,
                            truncated,
                            approval_record,
                            extra_approval_records,
                        )
                        .await;
                    outcomes.push(outcome);
                }
            }
        }
    }
}

fn record_first_non_cancel_failure(slot: &mut Option<CoreError>, err: Option<CoreError>) {
    if let Some(err) = err
        && matches!(slot, None | Some(CoreError::Cancelled))
    {
        // 兄弟任务的级联取消不能掩盖最初的执行错误。
        *slot = Some(err);
    }
}
