//! Shared decisions after an acknowledged fork or rewind. The actor has already
//! applied model and thinking locks, so use its live settings rather than replaying the log.
use crate::{
    auth::normalize_provider_id,
    error::AppError,
    settings::{PolicyChange, PolicyConstraints},
};
use medal_core::BranchState;
use medal_protocol::PolicyMode;

/// The adapters and restoration state currently installed by the client.
#[derive(Debug)]
pub struct BranchSettings<'a> {
    pub model: &'a str,
    pub provider: &'a str,
    pub mode: PolicyMode,
    pub supports_thinking: bool,
    pub sandbox_enabled: bool,
    pub sandbox_before_yolo: Option<bool>,
    pub constraints: PolicyConstraints<'a>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BranchAction {
    MetadataOnly,
    Reconfigure,
    ReplaceProvider,
}

/// Apply adapter changes before publishing the new settings to a client.
#[derive(Debug)]
pub struct BranchPlan {
    pub state: BranchState,
    pub action: BranchAction,
    pub sandbox_enabled: bool,
    pub sandbox_before_yolo: Option<bool>,
    pub sandbox_changed: bool,
    pub warnings: Vec<String>,
}

impl BranchPlan {
    pub fn needs_reconfigure(&self) -> bool {
        self.action != BranchAction::MetadataOnly
    }
}

impl BranchSettings<'_> {
    pub fn plan(&self, mut state: BranchState) -> Result<BranchPlan, AppError> {
        // A legacy log may omit the provider. Preserve the current adapter when
        // the model is unchanged, but resolve a new model without the old provider hint.
        let model_changed = state.model != self.model
            || state
                .provider
                .as_deref()
                .is_some_and(|p| normalize_provider_id(p) != normalize_provider_id(self.provider));
        // A locked model can differ from the one that wrote the historical settings.
        // For a replacement, check the capabilities once the target is resolved.
        let thinking_corrected =
            !model_changed && !self.supports_thinking && state.thinking.is_enabled();
        if thinking_corrected {
            state.thinking = medal_protocol::ThinkingConfig::disabled();
        }
        let previous = state.policy_mode;
        let mut warnings = Vec::new();
        state.policy_mode =
            self.constraints
                .restored_mode(previous, "rewound branch", &mut warnings);
        let policy_corrected = previous != state.policy_mode;
        let (sandbox_enabled, sandbox_before_yolo) = match self.constraints.plan(
            self.mode,
            state.policy_mode,
            self.sandbox_enabled,
            self.sandbox_before_yolo,
        )? {
            PolicyChange::InPlace => (self.sandbox_enabled, self.sandbox_before_yolo),
            PolicyChange::Reconfigure {
                sandbox_enabled,
                sandbox_before_yolo,
            } => (sandbox_enabled, sandbox_before_yolo),
        };
        let sandbox_changed = sandbox_enabled != self.sandbox_enabled;
        let action = if model_changed {
            BranchAction::ReplaceProvider
        } else if sandbox_changed || policy_corrected || thinking_corrected {
            BranchAction::Reconfigure
        } else {
            BranchAction::MetadataOnly
        };
        Ok(BranchPlan {
            state,
            action,
            sandbox_enabled,
            sandbox_before_yolo,
            sandbox_changed,
            warnings,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use medal_protocol::{EntryId, SessionId, ThinkingConfig};

    fn settings() -> BranchSettings<'static> {
        BranchSettings {
            model: "model",
            provider: "vendor",
            mode: PolicyMode::Standard,
            supports_thinking: true,
            sandbox_enabled: true,
            sandbox_before_yolo: None,
            constraints: PolicyConstraints {
                read_only: false,
                sandbox_lock: None,
                approver: "human",
            },
        }
    }
    fn branch(mode: PolicyMode) -> BranchState {
        BranchState {
            session_id: SessionId::new(),
            head_entry_id: Some(EntryId::new()),
            model: "model".into(),
            provider: Some(" VENDOR ".into()),
            policy_mode: mode,
            thinking: ThinkingConfig::disabled(),
            todos: vec![],
        }
    }

    #[test]
    fn same_model_preserves_adapter_unless_provider_changes() {
        let current = settings();
        let mut state = branch(PolicyMode::Plan);
        assert!(!current.plan(state.clone()).unwrap().needs_reconfigure());
        state.provider = Some("another".into());
        assert_eq!(
            current.plan(state.clone()).unwrap().action,
            BranchAction::ReplaceProvider
        );
        state.provider = None;
        assert_eq!(
            current.plan(state.clone()).unwrap().action,
            BranchAction::MetadataOnly
        );
        state.model = "new".into();
        let plan = current.plan(state).unwrap();
        assert_eq!(plan.action, BranchAction::ReplaceProvider);
        assert!(plan.state.provider.is_none());
    }

    #[test]
    fn restoring_mode_tracks_sandbox_even_when_the_model_is_unchanged() {
        for enabled in [true, false] {
            let mut current = settings();
            current.sandbox_enabled = enabled;
            let plan = current.plan(branch(PolicyMode::Yolo)).unwrap();
            assert_eq!(plan.sandbox_changed, enabled);
            assert!(!plan.sandbox_enabled);
            assert_eq!(plan.sandbox_before_yolo, Some(enabled));
            current.sandbox_enabled = false;
            current.mode = PolicyMode::Yolo;
            current.sandbox_before_yolo = plan.sandbox_before_yolo;
            let exit = current.plan(branch(PolicyMode::Plan)).unwrap();
            assert_eq!(exit.sandbox_enabled, enabled);
            assert_eq!(exit.sandbox_before_yolo, None);
        }
    }

    #[test]
    fn constrained_branch_requires_actor_update_even_without_adapter_changes() {
        let mut current = settings();
        current.constraints.sandbox_lock = Some(true);
        let locked = current.plan(branch(PolicyMode::Yolo)).unwrap();
        assert_eq!(locked.action, BranchAction::Reconfigure);
        assert!(locked.sandbox_enabled);
        assert_eq!(locked.state.policy_mode, PolicyMode::Standard);
        assert_eq!(locked.warnings.len(), 1);
        current.constraints.approver = "reviewer";
        let blocked = current.plan(branch(PolicyMode::BypassApprovals)).unwrap();
        assert_eq!(blocked.state.policy_mode, PolicyMode::Standard);
        current.constraints.read_only = true;
        let read_only = current.plan(branch(PolicyMode::AutoEdit)).unwrap();
        assert_eq!(read_only.state.policy_mode, PolicyMode::Plan);
    }
}
