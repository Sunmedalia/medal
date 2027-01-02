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
    sync::OnceLock,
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

/// Minimal branch projection for workspace queries. No message bodies, arguments or outputs.
#[derive(Debug, Default)]
pub struct ToolHistory {
    pub head: Option<medal_protocol::EntryId>,
    pub entries: Vec<medal_protocol::EntryId>,
    pub turns: Vec<(medal_protocol::EntryId, Option<medal_protocol::EntryId>)>,
    pub calls: Vec<SuccessfulCall>,
}

#[derive(Debug)]
pub struct SuccessfulCall {
    pub turn: usize,
    pub turn_id: TurnId,
    pub call_id: ToolCallId,
    pub name: String,
}

impl ToolHistory {
    pub fn project<'a>(branch: impl IntoIterator<Item = &'a medal_protocol::SessionEntry>) -> Self {
        use medal_protocol::{ContentBlock, EntryPayload};
        let mut pending = std::collections::HashMap::new();
        let mut history = Self::default();
        for entry in branch {
            history.head = Some(entry.id);
            history.entries.push(entry.id);
            match &entry.payload {
                EntryPayload::UserMessage { .. } => history.turns.push((entry.id, entry.parent_id)),
                EntryPayload::AssistantMessage {
                    turn_id, content, ..
                } => {
                    for block in content {
                        if let ContentBlock::ToolUse { id, name, .. } = block {
                            pending.insert((*turn_id, id), name);
                        }
                    }
                }
                EntryPayload::ToolResults {
                    turn_id, results, ..
                } => {
                    for result in results {
                        if let ContentBlock::ToolResult {
                            tool_use_id,
                            is_error: false,
                            ..
                        } = result
                            && let Some(name) = pending.remove(&(*turn_id, tool_use_id))
                        {
                            history.calls.push(SuccessfulCall {
                                turn: history.turns.len(),
                                turn_id: *turn_id,
                                call_id: tool_use_id.clone(),
                                name: name.clone(),
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        history
    }

    pub fn contains(&self, id: medal_protocol::EntryId) -> bool {
        self.entries.contains(&id)
    }
}

/// Durable cursor for a confirmed restore. Paths and bytes always come from verified
/// snapshots, never from this record. A cursor equal to total means files are done.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RestoreProgress {
    pub head: medal_protocol::EntryId,
    pub from: usize,
    pub index: Option<usize>,
    pub target: Option<medal_protocol::EntryId>,
    pub plan: [u8; 32],
    pub next: usize,
    pub total: usize,
}

impl RestoreProgress {
    /// A crash after publishing the fork may have left its checkpoint behind.
    /// Once `target` is on the active branch and the pre-rewind `head` is not,
    /// the branch switch has already taken effect even after subsequent turns.
    pub fn committed_in(&self, on_active_branch: impl Fn(medal_protocol::EntryId) -> bool) -> bool {
        self.next == self.total
            && self
                .target
                .is_some_and(|target| on_active_branch(target) && !on_active_branch(self.head))
    }

    /// Convenience check when only the current branch head is known.
    pub fn committed_at(&self, head: Option<medal_protocol::EntryId>) -> bool {
        self.committed_in(|id| Some(id) == head)
    }
}

/// Synchronous operations run on the blocking pool, including the pre-write capture.
pub trait SnapshotStore: Debug + Send + Sync {
    /// Legacy stores without a journal keep their original best-effort behavior.
    fn pending_restore(&self, _sid: SessionId) -> Result<Option<RestoreProgress>, StoreError> {
        Ok(None)
    }
    fn save_restore(
        &self,
        _sid: SessionId,
        _progress: Option<&RestoreProgress>,
    ) -> Result<(), StoreError> {
        Ok(())
    }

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

static SNAPSHOT_WRITE_FILE_SPEC: OnceLock<ToolSpec> = OnceLock::new();
static SNAPSHOT_DEFAULT_WRITE_PROTECTION: OnceLock<ProtectedPathPolicy> = OnceLock::new();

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
    {
        return false;
    }
    let Some(path_str) = path.to_str() else {
        return false;
    };
    if path_str.chars().any(char::is_control) || crate::is_protected_credential_path(path) {
        return false;
    }

    let spec = SNAPSHOT_WRITE_FILE_SPEC.get_or_init(|| ToolSpec {
        name: "write_file".into(),
        description: String::new(),
        input_schema: serde_json::Value::Null,
        concurrency: ConcurrencySafety::MutatingSerial,
        capability: CapabilityKind::FsWrite,
    });
    let default_protection = SNAPSHOT_DEFAULT_WRITE_PROTECTION
        .get_or_init(ProtectedPathPolicy::default_write_protection);

    let mut map = serde_json::Map::with_capacity(1);
    map.insert(
        "path".to_owned(),
        serde_json::Value::String(path_str.to_owned()),
    );
    let input = serde_json::Value::Object(map);
    let ctx = PolicyContext {
        session_id: sid,
        workspace_root: root,
        spec,
        input: &input,
        is_subagent: false,
        sandbox_enabled: true,
    };
    matches!(
        default_protection.evaluate(&ctx),
        PolicyVerdict::Abstain | PolicyVerdict::Allow
    ) && !policy
        .is_some_and(|engine| matches!(engine.evaluate(&ctx).decision, PolicyDecision::Deny { .. }))
}
