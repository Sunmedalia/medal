use super::{
    AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest, ApprovalRouter, ApprovalSubject,
    CancellationToken, CapabilityKind, CoreError, ReviewAudit, ReviewOutcome, ReviewPolicy,
    ReviewTool, SandboxSnapshot, ToolPipeline, ToolSpec, Value, watch,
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
    pub(super) async fn delegate(
        &self,
        subject: &ApprovalSubject<'_>,
        reason: &str,
        matched_policy: &str,
        retry: bool,
        revision: &mut watch::Receiver<u64>,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<ReviewAudit>>, CoreError> {
        let Some(router) = &self.approvals.router else {
            return Ok(None);
        };
        let kind = classify(subject.spec, subject.input, matched_policy, retry);
        let request = ApprovalRequest {
            version: 1,
            approval_id: medal_protocol::ApprovalId::new(),
            session_id: self.session_id,
            turn_id: subject.turn_id,
            call_id: subject.call_id,
            kind,
            user_intent: &self.user_intent,
            recent_tools: &self.recent_tools,
            workspace_root: &self.workspace_root,
            tool: ReviewTool {
                name: &subject.spec.name,
                input: subject.input,
                capability: subject.spec.capability,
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
            result = self.event_tx.reserve() => result.map_err(|_| CoreError::Cancelled)?,
        };
        // The actor may have changed the mode while the provider or event queue was busy.
        if revision.has_changed().unwrap_or(true) {
            audit = stale_review(&request, router);
        }
        let review = Box::new(audit);
        permit.send(AgentEvent::ApprovalReviewed {
            turn_id: subject.turn_id,
            call_id: subject.call_id.clone(),
            tool_name: subject.spec.name.clone(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(name: &str, capability: CapabilityKind) -> ToolSpec {
        ToolSpec {
            name: name.to_owned(),
            description: String::new(),
            input_schema: json!({}),
            capability,
            concurrency: medal_protocol::ConcurrencySafety::MutatingSerial,
        }
    }

    #[test]
    fn classify_maps_sandbox_network_protected_and_tool_calls() {
        let shell = spec("shell_exec", CapabilityKind::ProcessExec);
        assert_eq!(
            classify(&shell, &json!({"bypass_sandbox": true}), "default", false),
            ApprovalKind::SandboxBypass
        );
        assert_eq!(
            classify(
                &shell,
                &json!({"extra_writable_paths": ["/tmp"]}),
                "default",
                false
            ),
            ApprovalKind::SandboxOverride
        );
        assert_eq!(
            classify(
                &shell,
                &json!({"command": "cat .env"}),
                "protected-paths",
                false
            ),
            ApprovalKind::ProtectedPath
        );
        assert_eq!(
            classify(&shell, &json!({"allow_network": true}), "default", true),
            ApprovalKind::NetworkAccess
        );
        assert_eq!(
            classify(&shell, &json!({"command": "cargo test"}), "default", true),
            ApprovalKind::SandboxRetry
        );
        assert_eq!(
            classify(&shell, &json!({"allow_network": true}), "default", false),
            ApprovalKind::NetworkAccess
        );
        assert_eq!(
            classify(&shell, &json!({"command": "ls"}), "default", false),
            ApprovalKind::ToolCall
        );

        let fetch = spec("web_fetch", CapabilityKind::Network);
        assert_eq!(
            classify(&fetch, &json!({}), "default", false),
            ApprovalKind::NetworkAccess
        );
        let edit = spec("edit_file", CapabilityKind::FsWrite);
        assert_eq!(
            classify(&edit, &json!({}), "default", false),
            ApprovalKind::ToolCall
        );
        let custom = spec("custom_tool", CapabilityKind::McpExternal);
        assert_eq!(
            classify(&custom, &json!({}), "default", false),
            ApprovalKind::Restricted
        );
    }
}
