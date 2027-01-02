//! Runtime revisions identify actor commits, including changes with no journal entry.
use medal_protocol::{PolicyMode, SessionId, ThinkingConfig};

use crate::CoreError;

/// Valid for one actor lifetime. Reopening the same session starts a new incarnation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RuntimeRevision {
    pub session_id: SessionId,
    incarnation: SessionId,
    pub generation: u64,
}

impl RuntimeRevision {
    pub fn check(self, actual: Self) -> Result<(), CoreError> {
        if self == actual {
            return Ok(());
        }
        Err(CoreError::Config {
            message: "stale runtime revision. Refresh the session before retrying".into(),
        })
    }
}

/// A cheap snapshot of the last committed runtime. No credentials or conversation data.
#[derive(Clone, Debug)]
pub struct RuntimeState {
    pub revision: RuntimeRevision,
    /// Last change that requires the host to publish a new adapter or configuration.
    pub adapters: RuntimeRevision,
    /// Generation of the last provider replacement, including credential rotation.
    pub provider_generation: u64,
    pub policy_mode: PolicyMode,
    pub thinking: ThinkingConfig,
}

impl RuntimeState {
    pub(super) fn new(
        session_id: SessionId,
        policy_mode: PolicyMode,
        thinking: ThinkingConfig,
    ) -> Self {
        let revision = RuntimeRevision {
            session_id,
            incarnation: SessionId::new(),
            generation: 0,
        };
        Self {
            revision,
            adapters: revision,
            provider_generation: 0,
            policy_mode,
            thinking,
        }
    }
}

/// The exact revision that produced this acknowledgement, even if a later command has run.
#[derive(Debug)]
pub struct RuntimeCommit<T> {
    pub revision: RuntimeRevision,
    pub value: T,
}

/// Preconditions and optional activation for a prepared adapter set.
pub struct RuntimeGuard {
    pub(super) expected: RuntimeRevision,
    pub(super) activate: Option<Box<dyn FnOnce() + Send>>,
}

impl std::fmt::Debug for RuntimeGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RuntimeGuard")
            .field("expected", &self.expected)
            .finish_non_exhaustive()
    }
}

impl RuntimeGuard {
    pub const fn new(expected: RuntimeRevision) -> Self {
        Self {
            expected,
            activate: None,
        }
    }

    /// Run an infallible in-memory activation on the actor after persistence and before
    /// the revision and events become visible. Must not block, panic or call the actor.
    #[must_use]
    pub fn on_commit(mut self, activate: impl FnOnce() + Send + 'static) -> Self {
        self.activate = Some(Box::new(activate));
        self
    }
}
