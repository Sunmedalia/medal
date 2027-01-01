use super::{
    AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest, ApprovalRouter, CancellationToken,
    CapabilityKind, CoreError, ReviewAudit, ReviewOutcome, ReviewPolicy, ReviewTool,
    SandboxSnapshot, ToolCallId, ToolPipeline, ToolSpec, TurnId, Value, watch,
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

impl ToolPipeline {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn delegate(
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

    pub(super) fn delegated_decision(&self, review: &ReviewAudit) -> Option<ApprovalDecision> {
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
}
