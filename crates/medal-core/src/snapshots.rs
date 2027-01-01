//! Content-addressed preimages for workspace edits. Only successful tool results
//! on the active branch make a captured edit visible.
use crate::{
    Policy, PolicyContext, PolicyEngine, PolicyVerdict, ProtectedPathPolicy, StoreError,
    ToolContext,
};
use medal_protocol::{
    CapabilityKind, ConcurrencySafety, PolicyDecision, SessionId, ToolCallId, ToolSpec, TurnId,
};
use serde::{Deserialize, Serialize};
use std::{
    fmt::Debug,
    path::{Component, Path, PathBuf},
};

pub const MAX_SNAPSHOT_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileEdit {
    pub workspace: PathBuf,
    pub path: PathBuf,
    /// None means that this edit created a new file, distinct from an empty file.
    pub before: Option<String>,
    pub after: String,
    /// Earliest turn undone and its preimage, only after a successful file restore.
    /// Distinguishes a partial rewind from an untracked change to the same file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restored_to: Option<(usize, String)>,
}

/// Synchronous operations run on the blocking pool, including the pre-write capture.
pub trait SnapshotStore: Debug + Send + Sync {
    fn capture(
        &self,
        ctx: &ToolContext,
        path: &Path,
        before: Option<&[u8]>,
        after: &[u8],
    ) -> Result<(), StoreError>;
    fn lookup(
        &self,
        session: SessionId,
        turn: TurnId,
        call: &ToolCallId,
    ) -> Result<Option<FileEdit>, StoreError>;
    fn record_restore(
        &self,
        session: SessionId,
        turn: TurnId,
        call: &ToolCallId,
        target: Option<(usize, String)>,
    ) -> Result<(), StoreError>;
    fn contents(&self, session: SessionId, hash: &str) -> Result<Vec<u8>, StoreError>;
}

/// Only canonical relative paths may be captured or restored. Recheck user rules when
/// applying a restore, even if the snapshot was created under a different configuration.
pub fn snapshot_path_allowed(
    root: &Path,
    path: &Path,
    sid: SessionId,
    policy: Option<&PolicyEngine>,
) -> bool {
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        || path
            .to_str()
            .is_none_or(|s| s.chars().any(char::is_control))
        || crate::is_protected_credential_path(path)
    {
        return false;
    }
    let spec = ToolSpec {
        name: "write_file".into(),
        description: String::new(),
        input_schema: serde_json::Value::Null,
        concurrency: ConcurrencySafety::MutatingSerial,
        capability: CapabilityKind::FsWrite,
    };
    let input = serde_json::json!({"path":path});
    let ctx = PolicyContext {
        session_id: sid,
        workspace_root: root,
        spec: &spec,
        input: &input,
        is_subagent: false,
        sandbox_enabled: true,
    };
    matches!(
        ProtectedPathPolicy::default_write_protection().evaluate(&ctx),
        PolicyVerdict::Abstain | PolicyVerdict::Allow
    ) && !policy
        .is_some_and(|engine| matches!(engine.evaluate(&ctx).decision, PolicyDecision::Deny { .. }))
}
