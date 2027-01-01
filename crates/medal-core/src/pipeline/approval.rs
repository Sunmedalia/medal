//! 无死锁人工审批协调器与策略评估/会话审批等待逻辑。

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use medal_protocol::{
    AgentEvent, ApprovalDecision, ApprovalOptions, PolicyDecision, PolicyMode, ToolCallId,
    ToolSpec, TurnId,
};
use serde_json::Value;
use tokio::sync::{Mutex, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::error::CoreError;
use crate::policy::{PolicyContext, PolicyEvaluation};
use crate::ports::ToolOutput;

use super::ToolPipeline;
use crate::approval::{ApprovalRequest, ApprovalRouter, ReviewPolicy, ReviewTool, SandboxSnapshot};
use medal_protocol::{
    CapabilityKind,
    policy::{ApprovalKind, ReviewAudit, ReviewOutcome},
};

fn stale_review(req: &ApprovalRequest<'_>, router: &ApprovalRouter) -> ReviewAudit {
    ReviewAudit {
        approval_id: req.approval_id,
        reviewer: router.provider.name().to_owned(),
        kind: req.kind,
        outcome: ReviewOutcome::Stale,
        reason: "policy changed during review".into(),
        latency_ms: 0,
        usage: medal_protocol::TokenUsage::default(),
    }
}

fn classify(spec: &ToolSpec, input: &Value, policy: &str, retry: bool) -> ApprovalKind {
    if input["bypass_sandbox"] == true {
        return ApprovalKind::SandboxBypass;
    }
    if crate::has_sandbox_overrides(input) {
        return ApprovalKind::SandboxOverride;
    }
    if policy == "protected-paths" {
        return ApprovalKind::ProtectedPath;
    }
    if retry {
        return if matches!(
            (spec.capability, spec.name.as_str()),
            (CapabilityKind::ProcessExec, "shell_exec" | "shell_bg_start")
        ) && input["allow_network"] == true
        {
            ApprovalKind::NetworkAccess
        } else {
            ApprovalKind::SandboxRetry
        };
    }
    match (spec.capability, spec.name.as_str()) {
        (CapabilityKind::Network, _) => ApprovalKind::NetworkAccess,
        (CapabilityKind::ProcessExec, "shell_exec" | "shell_bg_start")
            if input["allow_network"] == true =>
        {
            ApprovalKind::NetworkAccess
        }
        (CapabilityKind::ProcessExec, "shell_exec" | "shell_bg_start")
        | (CapabilityKind::FsWrite, "write_file" | "edit_file" | "multi_edit") => {
            ApprovalKind::ToolCall
        }
        _ => ApprovalKind::Restricted,
    }
}

/// 无死锁人工审批协调器：关联等待确认的工具调用 `ToolCallId` 与唤醒用 `oneshot::Sender`。
///
/// 设计意图：顶层 Actor 主循环与正在运行工具的 Turn 任务并发运行；Actor 收到
/// `Command::ApproveTool` 后立刻调用 [`ApprovalBroker::resolve`] 唤醒挂起中的工具，绝不会
/// 因等待工具完成而无法读取审批指令。
#[derive(Clone, Default)]
pub struct ApprovalBroker {
    pub(crate) router: Option<ApprovalRouter>,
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
    pub review: Option<Box<ReviewAudit>>,
    /// 所属 Turn ID。
    pub turn_id: TurnId,
    /// 工具调用 ID。
    pub call_id: ToolCallId,
    /// 工具名称。
    pub tool_name: String,
    /// 最终审批决议。
    pub decision: ApprovalDecision,
}

/// 原地沙箱权限升级重试的审批结论。
pub(super) struct SandboxRetryApproval {
    pub(super) record: Option<ApprovalRecord>,
    pub(super) approved: bool,
    pub(super) deny_reason: Option<String>,
}

impl ToolPipeline {
    #[allow(clippy::too_many_arguments)]
    async fn delegate(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        spec: &ToolSpec,
        input: &Value,
        reason: &str,
        matched_policy: &str,
        retry: bool,
        revision: &mut watch::Receiver<u64>,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<ReviewAudit>>, CoreError> {
        let Some(router) = &self.approvals.router else {
            return Ok(None);
        };
        let kind = classify(spec, input, matched_policy, retry);
        let request = ApprovalRequest {
            version: 1,
            approval_id: medal_protocol::ApprovalId::new(),
            session_id: self.session_id,
            turn_id,
            call_id,
            kind,
            user_intent: &self.user_intent,
            recent_tools: &self.recent_tools,
            workspace_root: &self.workspace_root,
            tool: ReviewTool {
                name: &spec.name,
                input,
                capability: spec.capability,
            },
            policy: ReviewPolicy {
                decision: "ask",
                reason,
                matched_policy,
            },
            sandbox: SandboxSnapshot {
                enabled: self.sandbox.is_os_sandboxed(),
                read_only: self.read_only_locked,
                permissions: self.sandbox.review_permissions(),
            },
        };
        let mut audit = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            _ = revision.changed() => stale_review(&request, router),
            result = router.route(&request) => result,
        };
        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(CoreError::Cancelled),
            result = self.event_tx.reserve() => result.map_err(|_|CoreError::Cancelled)?,
        };
        // The actor may have changed the mode while the provider or event queue was busy.
        if revision.has_changed().unwrap_or(true) {
            audit = stale_review(&request, router);
        }
        let review = Box::new(audit);
        permit.send(AgentEvent::ApprovalReviewed {
            turn_id,
            call_id: call_id.clone(),
            tool_name: spec.name.clone(),
            review: review.clone(),
        });
        Ok(Some(review))
    }

    fn delegated_decision(&self, review: &ReviewAudit) -> Option<ApprovalDecision> {
        if review.outcome == ReviewOutcome::ApproveOnce {
            return Some(ApprovalDecision::ApproveOnce);
        }
        if matches!(
            review.outcome,
            ReviewOutcome::Escalate
                | ReviewOutcome::Error
                | ReviewOutcome::Timeout
                | ReviewOutcome::Restricted
        ) && self
            .approvals
            .router
            .as_ref()?
            .human_fallback
            .contains(&review.outcome)
        {
            return None;
        }
        Some(ApprovalDecision::Deny {
            reason: Some(format!("reviewer {}: {}", review.reviewer, review.reason)),
        })
    }

    async fn evaluate_policy_snapshot(&self, spec: &ToolSpec, input: &Value) -> PolicyEvaluation {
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

    pub(super) async fn evaluate_policy_and_approve(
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
                self.wait_for_approval(
                    turn_id,
                    call_id,
                    spec,
                    input,
                    reason,
                    eval.matched_policy,
                    &mut rev_rx,
                    cancel,
                )
                .await
            }
        }
    }

    #[expect(clippy::too_many_arguments, reason = "internal approval helper")]
    pub(super) async fn wait_for_approval(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        spec: &ToolSpec,
        input: &Value,
        mut reason: String,
        mut matched_policy: String,
        rev_rx: &mut watch::Receiver<u64>,
        cancel: &CancellationToken,
    ) -> Result<(Option<ApprovalRecord>, Option<ToolOutput>), CoreError> {
        // 注册并发送审批请求前再复核一次策略版本号，消除兄弟并行任务刚授予会话放行时的多余弹窗
        if let Some(early) = self
            .recheck_policy_revision(spec, input, &mut reason, &mut matched_policy, rev_rx)
            .await
        {
            return Ok(early);
        }

        let review = if self.approvals.router.is_some() {
            self.delegate(
                turn_id,
                call_id,
                spec,
                input,
                &reason,
                &matched_policy,
                false,
                rev_rx,
                cancel,
            )
            .await?
        } else {
            None
        };
        if let Some(decision) = review.as_deref().and_then(|a| self.delegated_decision(a)) {
            let (mut record, output) = self
                .apply_approval_decision(turn_id, call_id, spec, decision)
                .await;
            if let Some(r) = &mut record {
                r.review = review;
            }
            return Ok((record, output));
        }

        // 严格先注册 oneshot 再发事件，彻底消除快速自动审批场景下的竞态丢消息
        let mut rx = self.approvals.register(call_id.clone()).await;
        let options =
            crate::policy::compute_approval_options(&spec.name, input, self.read_only_locked);
        if self
            .event_tx
            .send(AgentEvent::ApprovalRequested {
                turn_id,
                call_id: call_id.clone(),
                tool_name: spec.name.clone(),
                input: input.clone(),
                capability: spec.capability,
                reason,
                options,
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

        let (mut record, output) = self
            .apply_approval_decision(turn_id, call_id, spec, decision)
            .await;
        if let Some(r) = &mut record {
            r.review = review;
        }
        Ok((record, output))
    }

    async fn apply_approval_decision(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        spec: &ToolSpec,
        decision: ApprovalDecision,
    ) -> (Option<ApprovalRecord>, Option<ToolOutput>) {
        let mut record = ApprovalRecord {
            review: None,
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

    /// 评估并对单次 OS 沙箱失败后的原地最小权限升级重试进行显式一次性审批。
    ///
    /// 返回 `Ok(None)` 表示策略直接拒绝重试（如 `Plan` / `HardDeny` / `Deny`），调用方应原样保留首次失败输出；
    /// 返回 `Ok(Some(SandboxRetryApproval))` 表示已产出审批结论：
    /// - 仅 `PolicyMode::Yolo` 可跳过弹窗；
    /// - 其余所有模式（含 `BypassApprovals`）均强制单次人工确认，禁止 `policy_revision` 静默放行，
    ///   禁止覆盖 `[SANDBOX RETRY]` 原因前缀，且禁用 `allow_auto_edit` 与任何会话级放行选项。
    #[allow(clippy::too_many_lines)]
    pub(super) async fn approve_sandbox_retry(
        &self,
        turn_id: TurnId,
        call_id: &ToolCallId,
        spec: &ToolSpec,
        patched_input: &Value,
        proposal_reason: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<SandboxRetryApproval>, CoreError> {
        let mut rev_rx = self.policy_revision.subscribe();
        let _ = rev_rx.borrow_and_update();

        let (mode, eval) = {
            let guard = self.policy.read().await;
            let mode = guard.mode();
            let pctx = PolicyContext {
                session_id: self.session_id,
                workspace_root: &self.workspace_root,
                spec,
                input: patched_input,
                is_subagent: self.is_subagent,
                sandbox_enabled: self.sandbox_enabled,
            };
            (mode, guard.evaluate(&pctx))
        };

        if matches!(eval.decision, PolicyDecision::Deny { .. }) {
            return Ok(None);
        }

        if mode == PolicyMode::Yolo && eval.decision == PolicyDecision::Allow {
            return Ok(Some(SandboxRetryApproval {
                record: None,
                approved: true,
                deny_reason: None,
            }));
        }

        let reason = format!("[SANDBOX RETRY] {proposal_reason}");
        let review = self
            .delegate(
                turn_id,
                call_id,
                spec,
                patched_input,
                &reason,
                &eval.matched_policy,
                true,
                &mut rev_rx,
                cancel,
            )
            .await?;
        if let Some(decision) = review.as_deref().and_then(|a| self.delegated_decision(a)) {
            return match decision {
                ApprovalDecision::ApproveOnce => Ok(Some(SandboxRetryApproval {
                    record: Some(ApprovalRecord {
                        turn_id,
                        call_id: call_id.clone(),
                        tool_name: spec.name.clone(),
                        review,
                        decision: ApprovalDecision::ApproveOnce,
                    }),
                    approved: true,
                    deny_reason: None,
                })),
                ApprovalDecision::Deny { reason } => Ok(Some(SandboxRetryApproval {
                    record: Some(ApprovalRecord {
                        turn_id,
                        call_id: call_id.clone(),
                        tool_name: spec.name.clone(),
                        review,
                        decision: ApprovalDecision::Deny {
                            reason: reason.clone(),
                        },
                    }),
                    approved: false,
                    deny_reason: reason,
                })),
                ApprovalDecision::ApproveForSession
                | ApprovalDecision::ApprovePatternForSession { .. } => Ok(None),
            };
        }
        let mut rx = self.approvals.register(call_id.clone()).await;
        let options = ApprovalOptions {
            session_decision: None,
            session_scope: None,
            allow_auto_edit: false,
        };
        if self
            .event_tx
            .send(AgentEvent::ApprovalRequested {
                turn_id,
                call_id: call_id.clone(),
                tool_name: spec.name.clone(),
                input: patched_input.clone(),
                capability: spec.capability,
                reason,
                options,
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
                    let (cur_mode, re_eval) = {
                        let guard = self.policy.read().await;
                        let m = guard.mode();
                        let pctx = PolicyContext {
                            session_id: self.session_id,
                            workspace_root: &self.workspace_root,
                            spec,
                            input: patched_input,
                            is_subagent: self.is_subagent,
                            sandbox_enabled: self.sandbox_enabled,
                        };
                        (m, guard.evaluate(&pctx))
                    };
                    if matches!(re_eval.decision, PolicyDecision::Deny { .. }) {
                        self.approvals.remove(call_id).await;
                        return Ok(None);
                    }
                    if cur_mode == PolicyMode::Yolo && re_eval.decision == PolicyDecision::Allow {
                        self.approvals.remove(call_id).await;
                        return Ok(Some(SandboxRetryApproval {
                            record: None,
                            approved: true,
                            deny_reason: None,
                        }));
                    }
                }
            }
        };

        // 原地沙箱升级重试严禁沉淀为会话级放行，任何 ApproveForSession/Pattern 均收敛为 ApproveOnce
        match decision {
            ApprovalDecision::ApproveOnce
            | ApprovalDecision::ApproveForSession
            | ApprovalDecision::ApprovePatternForSession { .. } => Ok(Some(SandboxRetryApproval {
                record: Some(ApprovalRecord {
                    review,
                    turn_id,
                    call_id: call_id.clone(),
                    tool_name: spec.name.clone(),
                    decision: ApprovalDecision::ApproveOnce,
                }),
                approved: true,
                deny_reason: None,
            })),
            ApprovalDecision::Deny { reason } => Ok(Some(SandboxRetryApproval {
                record: Some(ApprovalRecord {
                    review,
                    turn_id,
                    call_id: call_id.clone(),
                    tool_name: spec.name.clone(),
                    decision: ApprovalDecision::Deny {
                        reason: reason.clone(),
                    },
                }),
                approved: false,
                deny_reason: reason,
            })),
        }
    }

    async fn recheck_policy_revision(
        &self,
        spec: &ToolSpec,
        input: &Value,
        reason: &mut String,
        matched_policy: &mut String,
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
                    *matched_policy = re_eval.matched_policy;
                }
            }
        }
        None
    }
}
