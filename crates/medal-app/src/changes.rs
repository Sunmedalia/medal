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
    /// All tracked calls for this file in the selected turn range (in branch order).
    pub calls: Vec<(TurnId, ToolCallId)>,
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
                                file.interrupted |= edit.before != file.edit.before;
                            }
                            file.edit.after.clone_from(&edit.after);
                            file.edit.restored_to.clone_from(&edit.restored_to);
                            file.latest_call = (*turn_id, tool_use_id.clone());
                            file.calls.push((*turn_id, tool_use_id.clone()));
                            file.last = turn;
                            file.count += 1;
                        })
                        .or_insert(Change {
                            edit,
                            latest_call: (*turn_id, tool_use_id.clone()),
                            calls: vec![(*turn_id, tool_use_id.clone())],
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

#[cfg(test)]
mod tests {
    use super::*;
    use medal_core::{StoreError, ToolContext};
    use medal_protocol::{StopReason, TokenUsage, ToolOutputBlock};
    use std::collections::HashMap;
    use std::path::PathBuf;

    #[derive(Debug, Default)]
    struct MapStore {
        edits: HashMap<(SessionId, TurnId, ToolCallId), FileEdit>,
    }

    impl SnapshotStore for MapStore {
        fn capture(
            &self,
            _ctx: &ToolContext,
            _path: &Path,
            _before: Option<&[u8]>,
            _after: &[u8],
        ) -> Result<(), StoreError> {
            Ok(())
        }

        fn lookup(
            &self,
            session: SessionId,
            turn: TurnId,
            call: &ToolCallId,
        ) -> Result<Option<FileEdit>, StoreError> {
            Ok(self.edits.get(&(session, turn, call.clone())).cloned())
        }

        fn record_restore(
            &self,
            _session: SessionId,
            _turn: TurnId,
            _call: &ToolCallId,
            _target: Option<(usize, String)>,
        ) -> Result<(), StoreError> {
            Ok(())
        }

        fn contents(&self, _session: SessionId, _hash: &str) -> Result<Vec<u8>, StoreError> {
            Ok(Vec::new())
        }
    }

    fn turn_entries(
        parent: &mut Option<medal_protocol::EntryId>,
        turn_id: TurnId,
        call_id: &ToolCallId,
    ) -> Vec<SessionEntry> {
        let user = SessionEntry::new(
            *parent,
            1,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("edit")],
            },
        );
        let assistant = SessionEntry::new(
            Some(user.id),
            2,
            EntryPayload::AssistantMessage {
                turn_id,
                content: vec![ContentBlock::ToolUse {
                    id: call_id.clone(),
                    name: "edit_file".into(),
                    input: serde_json::json!({"path": "a.txt"}),
                }],
                usage: TokenUsage::default(),
                stop_reason: StopReason::ToolUse,
            },
        );
        let result = SessionEntry::new(
            Some(assistant.id),
            3,
            EntryPayload::ToolResults {
                turn_id,
                results: vec![ContentBlock::ToolResult {
                    tool_use_id: call_id.clone(),
                    content: vec![ToolOutputBlock::Text { text: "ok".into() }],
                    is_error: false,
                }],
                delegated_usage: TokenUsage::default(),
            },
        );
        *parent = Some(result.id);
        vec![user, assistant, result]
    }

    #[test]
    fn collect_preserves_interrupted_flag_and_tracks_all_calls_in_range() {
        let sid = SessionId::new();
        let root = PathBuf::from("/work");
        let (t1, t2, t3) = (TurnId::new(), TurnId::new(), TurnId::new());
        let (c1, c2, c3) = (
            ToolCallId::new("c1").unwrap(),
            ToolCallId::new("c2").unwrap(),
            ToolCallId::new("c3").unwrap(),
        );
        let mut store = MapStore::default();
        // Turn 1: v0 -> v1
        store.edits.insert(
            (sid, t1, c1.clone()),
            FileEdit {
                workspace: root.clone(),
                path: PathBuf::from("a.txt"),
                before: Some("v0".into()),
                after: "v1".into(),
                restored_to: None,
            },
        );
        // External edit v1 -> ext, then Turn 2: ext -> v2 (sets interrupted = true)
        store.edits.insert(
            (sid, t2, c2.clone()),
            FileEdit {
                workspace: root.clone(),
                path: PathBuf::from("a.txt"),
                before: Some("ext".into()),
                after: "v2".into(),
                restored_to: None,
            },
        );
        // External revert v2 -> v0, then Turn 3: v0 -> v3 (must NOT clear interrupted)
        store.edits.insert(
            (sid, t3, c3.clone()),
            FileEdit {
                workspace: root.clone(),
                path: PathBuf::from("a.txt"),
                before: Some("v0".into()),
                after: "v3".into(),
                restored_to: None,
            },
        );

        let mut parent = None;
        let mut branch = Vec::new();
        branch.extend(turn_entries(&mut parent, t1, &c1));
        branch.extend(turn_entries(&mut parent, t2, &c2));
        branch.extend(turn_entries(&mut parent, t3, &c3));

        let set = collect(&store, sid, &root, &branch, 1).unwrap();
        assert_eq!(set.files.len(), 1);
        let change = &set.files[0];
        assert!(
            change.interrupted,
            "earlier external-writer interruption must not be cleared by later edits"
        );
        assert_eq!(change.calls, vec![(t1, c1), (t2, c2), (t3, c3)]);
    }
}
