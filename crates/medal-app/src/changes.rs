//! Project workspace edits using active DAG order, not timestamps or Git status.
use crate::error::AppError;
use medal_core::snapshots::{FileEdit, SnapshotStore, snapshot_path_allowed};
use medal_protocol::{ContentBlock, EntryPayload, SessionEntry, SessionId, ToolCallId, TurnId};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};

#[derive(Debug)]
pub struct Change {
    pub edit: FileEdit,
    pub latest_call: (TurnId, ToolCallId),
    pub first: usize,
    pub last: usize,
    pub count: usize,
    /// A different writer intervened between tracked edits to this file.
    pub interrupted: bool,
}

#[derive(Debug, Default)]
pub struct ChangeSet {
    pub files: Vec<Change>,
    pub missing: usize,
}

/// Live snapshots are keyed by the runtime turn and opaque tool ID. Never infer a creation
/// from a missing sidecar (old log, failed or interrupted write).
pub fn collect(
    store: &dyn SnapshotStore,
    sid: SessionId,
    root: &Path,
    branch: &[SessionEntry],
    from: usize,
) -> Result<ChangeSet, AppError> {
    let mut files = BTreeMap::new();
    let mut pending = HashSet::new();
    let mut turn = 0;
    let mut missing = 0;
    for entry in branch {
        match &entry.payload {
            EntryPayload::UserMessage { .. } => turn += 1,
            EntryPayload::AssistantMessage {
                turn_id, content, ..
            } => {
                for block in content {
                    if let ContentBlock::ToolUse { id, name, .. } = block
                        && matches!(name.as_str(), "write_file" | "edit_file" | "multi_edit")
                    {
                        pending.insert((*turn_id, id));
                    }
                }
            }
            EntryPayload::ToolResults {
                turn_id, results, ..
            } if turn >= from => {
                for result in results {
                    let ContentBlock::ToolResult {
                        tool_use_id,
                        is_error: false,
                        ..
                    } = result
                    else {
                        continue;
                    };
                    if !pending.remove(&(*turn_id, tool_use_id)) {
                        continue;
                    }
                    let Some(edit) = store.lookup(sid, *turn_id, tool_use_id)? else {
                        missing += 1;
                        continue;
                    };
                    if edit.workspace != root {
                        return Err(AppError::Config(
                            "snapshots belong to a different workspace".into(),
                        ));
                    }
                    if !snapshot_path_allowed(root, &edit.path, sid, None) {
                        missing += 1;
                        continue;
                    }
                    files
                        .entry(edit.path.clone())
                        .and_modify(|file: &mut Change| {
                            let resumed =
                                file.edit
                                    .restored_to
                                    .as_ref()
                                    .is_some_and(|(target, hash)| {
                                        *target >= from && Some(hash) == edit.before.as_ref()
                                    });
                            if !resumed && edit.before.as_ref() != Some(&file.edit.after) {
                                // A file-only restore can return to the initial preimage.
                                file.interrupted = edit.before != file.edit.before;
                            }
                            file.edit.after.clone_from(&edit.after);
                            file.edit.restored_to.clone_from(&edit.restored_to);
                            file.latest_call = (*turn_id, tool_use_id.clone());
                            file.last = turn;
                            file.count += 1;
                        })
                        .or_insert(Change {
                            edit,
                            latest_call: (*turn_id, tool_use_id.clone()),
                            first: turn,
                            last: turn,
                            count: 1,
                            interrupted: false,
                        });
                }
            }
            _ => {}
        }
    }
    Ok(ChangeSet {
        files: files.into_values().collect(),
        missing,
    })
}
