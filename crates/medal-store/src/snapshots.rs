//! Session-private snapshot blobs and atomically published per-call references.
use crate::{
    FileBlobStore,
    blob::{is_valid_sha256_hex, read_verified_blob_file},
    sha256_hex,
};
use medal_core::{
    StoreError, ToolContext,
    snapshots::{
        FileEdit, MAX_SNAPSHOT_BYTES, RestoreProgress, SnapshotStore, snapshot_path_allowed,
    },
};
use medal_protocol::{MediaSource, SessionId, ToolCallId, TurnId};
use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Mutex,
};

/// Aggregate memory budget for in-memory (`--ephemeral`) snapshot blobs.
pub const MAX_VOLATILE_SNAPSHOT_BYTES: usize = 128 * 1024 * 1024;

#[derive(Debug, Default)]
struct VolatileBlobs {
    blobs: HashMap<String, Vec<u8>>,
    total_bytes: usize,
}

#[derive(Debug, Default)]
pub struct WorkspaceSnapshots {
    root: Option<PathBuf>,
    volatile: Mutex<HashMap<(SessionId, String), FileEdit>>,
    blobs: Mutex<VolatileBlobs>,
    progress: Mutex<HashMap<SessionId, RestoreProgress>>,
}

fn error(e: impl std::fmt::Display) -> StoreError {
    StoreError::Io {
        message: format!("workspace snapshot: {e}"),
    }
}

fn key(turn: TurnId, call: &ToolCallId) -> String {
    format!("{turn}-{}.json", sha256_hex(call.as_str().as_bytes()))
}

pub(crate) fn directory(root: &Path, sid: SessionId) -> PathBuf {
    root.join(format!("{sid}.snapshots"))
}

impl WorkspaceSnapshots {
    /// None keeps all data in memory, including blob contents.
    pub fn new(root: Option<PathBuf>) -> Self {
        Self {
            root,
            ..Self::default()
        }
    }

    fn dir(&self, sid: SessionId) -> Result<Option<PathBuf>, StoreError> {
        let Some(root) = &self.root else {
            return Ok(None);
        };
        let dir = directory(root, sid);
        if dir.is_symlink() {
            return Err(error("snapshot directory cannot be a symlink"));
        }
        Ok(Some(dir))
    }

    fn publish(
        dir: &Path,
        id: &str,
        edit: &impl serde::Serialize,
        replace: bool,
    ) -> Result<(), StoreError> {
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(error)?;
        serde_json::to_writer(&mut tmp, edit).map_err(error)?;
        tmp.as_file().sync_data().map_err(error)?;
        if replace {
            tmp.persist(dir.join(id)).map_err(error)?;
        } else {
            tmp.persist_noclobber(dir.join(id)).map_err(error)?;
        }
        crate::index::sync_dir_best_effort(dir);
        Ok(())
    }

    fn blob_path(dir: &Path, hash: &str) -> Result<PathBuf, StoreError> {
        if !is_valid_sha256_hex(hash) {
            return Err(error("invalid snapshot digest"));
        }
        let bucket = dir.join(&hash[..2]);
        let path = bucket.join(format!("{hash}.bin"));
        if bucket.is_symlink() || path.is_symlink() {
            return Err(error("snapshot blob cannot be a symlink"));
        }
        Ok(path)
    }

    fn put(&self, dir: Option<&Path>, bytes: &[u8]) -> Result<String, StoreError> {
        let source = if let Some(dir) = dir {
            let hash = sha256_hex(bytes);
            let target = Self::blob_path(dir, &hash)?;
            if target.try_exists().map_err(error)? {
                // Never overwrite a file on the assumption that a corrupt preimage is usable.
                read_verified_blob_file(&target, &hash)?;
                return Ok(hash);
            }
            FileBlobStore::new(dir).put_bytes(bytes, "application/octet-stream")?
        } else {
            let hash = sha256_hex(bytes);
            let mut store = self.blobs.lock().map_err(error)?;
            if !store.blobs.contains_key(&hash) {
                let next_total = store.total_bytes.saturating_add(bytes.len());
                if next_total > MAX_VOLATILE_SNAPSHOT_BYTES {
                    return Err(error("in-memory snapshot storage exceeds 128 MiB limit"));
                }
                store.blobs.insert(hash.clone(), bytes.to_vec());
                store.total_bytes = next_total;
            }
            return Ok(hash);
        };
        match source {
            MediaSource::BlobRef { blob_id, .. } => Ok(blob_id),
            _ => Err(error("expected local blob")),
        }
    }
}

const PROGRESS_FILE: &str = "restore-v1.json";

impl SnapshotStore for WorkspaceSnapshots {
    fn pending_restore(&self, sid: SessionId) -> Result<Option<RestoreProgress>, StoreError> {
        let Some(dir) = self.dir(sid)? else {
            return Ok(self.progress.lock().map_err(error)?.get(&sid).cloned());
        };
        let path = dir.join(PROGRESS_FILE);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(error(e)),
            Ok(m) if !m.is_file() || m.len() > 4096 => {
                return Err(error("invalid restore checkpoint"));
            }
            Ok(_) => {}
        }
        serde_json::from_slice(&fs::read(path).map_err(error)?)
            .map(Some)
            .map_err(error)
    }

    fn save_restore(
        &self,
        sid: SessionId,
        progress: Option<&RestoreProgress>,
    ) -> Result<(), StoreError> {
        if let Some(dir) = self.dir(sid)? {
            if let Some(state) = progress {
                // The snapshot directory must already exist for a nonempty operation.
                return Self::publish(&dir, PROGRESS_FILE, state, true);
            }
            match fs::remove_file(dir.join(PROGRESS_FILE)) {
                Ok(()) => crate::index::sync_dir_best_effort(&dir),
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(error(e)),
            }
        } else {
            let mut entries = self.progress.lock().map_err(error)?;
            if let Some(state) = progress {
                entries.insert(sid, state.clone());
            } else {
                entries.remove(&sid);
            }
        }
        Ok(())
    }

    fn capture(
        &self,
        ctx: &ToolContext,
        path: &Path,
        before: Option<&[u8]>,
        after: &[u8],
    ) -> Result<(), StoreError> {
        if after.len() > MAX_SNAPSHOT_BYTES || before.is_some_and(|b| b.len() > MAX_SNAPSHOT_BYTES)
        {
            return Err(error("file exceeds 16 MiB snapshot limit"));
        }
        let relative = path.strip_prefix(&ctx.workspace_root).map_err(error)?;
        if !snapshot_path_allowed(&ctx.workspace_root, relative, ctx.session_id, None) {
            // An explicitly permitted Git write must not place protected data in history.
            return Ok(());
        }
        let dir = self.dir(ctx.session_id)?;
        if let Some(dir) = &dir {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            builder.create(dir).map_err(error)?;
        }
        let edit = FileEdit {
            workspace: ctx.workspace_root.clone(),
            path: relative.to_owned(),
            before: before.map(|b| self.put(dir.as_deref(), b)).transpose()?,
            after: self.put(dir.as_deref(), after)?,
            restored_to: None,
        };
        let id = key(ctx.turn_id, &ctx.call_id);
        if let Some(dir) = dir {
            Self::publish(&dir, &id, &edit, false)?;
        } else {
            let mut entries = self.volatile.lock().map_err(error)?;
            let slot = entries.entry((ctx.session_id, id));
            if matches!(slot, std::collections::hash_map::Entry::Occupied(_)) {
                return Err(error("duplicate tool call"));
            }
            slot.or_insert(edit);
        }
        Ok(())
    }

    fn lookup(
        &self,
        sid: SessionId,
        turn: TurnId,
        call: &ToolCallId,
    ) -> Result<Option<FileEdit>, StoreError> {
        let id = key(turn, call);
        let Some(dir) = self.dir(sid)? else {
            return Ok(self
                .volatile
                .lock()
                .map_err(error)?
                .get(&(sid, id))
                .cloned());
        };
        let path = dir.join(id);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(error(e)),
            Ok(m) if !m.is_file() || m.len() > 65536 => {
                return Err(error("invalid snapshot record"));
            }
            Ok(_) => {}
        }
        serde_json::from_slice(&fs::read(path).map_err(error)?)
            .map(Some)
            .map_err(error)
    }

    fn record_restore(
        &self,
        sid: SessionId,
        turn: TurnId,
        call: &ToolCallId,
        target: Option<(usize, String)>,
    ) -> Result<(), StoreError> {
        let id = key(turn, call);
        let mut edit = self
            .lookup(sid, turn, call)?
            .ok_or_else(|| error("missing snapshot record"))?;
        edit.restored_to = target;
        if let Some(dir) = self.dir(sid)? {
            Self::publish(&dir, &id, &edit, true)?;
        } else {
            self.volatile.lock().map_err(error)?.insert((sid, id), edit);
        }
        Ok(())
    }

    fn contents(&self, sid: SessionId, hash: &str) -> Result<Vec<u8>, StoreError> {
        if let Some(dir) = self.dir(sid)? {
            read_verified_blob_file(&Self::blob_path(&dir, hash)?, hash)
        } else {
            self.blobs
                .lock()
                .map_err(error)?
                .blobs
                .get(hash)
                .cloned()
                .ok_or_else(|| error("missing in-memory blob"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoints_survive_reopen_and_corrupt_records_can_be_forgotten() {
        let root = tempfile::tempdir().unwrap();
        let sid = SessionId::new();
        let dir = directory(root.path(), sid);
        fs::create_dir(&dir).unwrap();
        let open = || WorkspaceSnapshots::new(Some(root.path().to_owned()));
        let cursor = RestoreProgress {
            head: medal_protocol::EntryId::new(),
            from: 1,
            index: None,
            target: Some(medal_protocol::EntryId::new()),
            plan: [42; 32],
            next: 1,
            total: 2,
        };
        open().save_restore(sid, Some(&cursor)).unwrap();
        assert_eq!(open().pending_restore(sid).unwrap(), Some(cursor.clone()));
        assert!(open().pending_restore(SessionId::new()).unwrap().is_none());
        assert!(!cursor.committed_at(cursor.target));
        let target = cursor.target.unwrap();
        let later = medal_protocol::EntryId::new();
        assert!(!cursor.committed_in(|id| id == target || id == later));
        let mut done = cursor;
        done.next = done.total;
        assert!(done.committed_at(done.target));
        assert!(!done.committed_at(Some(done.head)));
        assert!(done.committed_in(|id| id == target || id == later));
        assert!(!done.committed_in(|id| id == target || id == done.head));
        let path = dir.join(PROGRESS_FILE);
        for bad in [b"{".to_vec(), vec![b' '; 4097]] {
            fs::write(&path, bad).unwrap();
            assert!(open().pending_restore(sid).is_err());
            open().save_restore(sid, None).unwrap();
            assert!(open().pending_restore(sid).unwrap().is_none());
        }
        let memory = WorkspaceSnapshots::new(None);
        memory.save_restore(sid, Some(&done)).unwrap();
        assert_eq!(memory.pending_restore(sid).unwrap(), Some(done));
        memory.save_restore(sid, None).unwrap();
        assert!(memory.pending_restore(sid).unwrap().is_none());
        assert!(!path.exists());
    }

    #[test]
    fn volatile_snapshots_enforce_aggregate_memory_cap_with_dedup() {
        let store = WorkspaceSnapshots::new(None);
        let sid = SessionId::new();
        let chunk = vec![b'a'; 16 * 1024 * 1024];
        // Identical content deduplicates without consuming extra budget.
        let first = store.put(None, &chunk).unwrap();
        let dup = store.put(None, &chunk).unwrap();
        assert_eq!(first, dup);
        assert_eq!(store.contents(sid, &first).unwrap().len(), chunk.len());

        // Fill up to the 128 MiB cap (8 unique 16 MiB blobs total).
        for byte in 1_u8..8 {
            let unique = vec![byte; 16 * 1024 * 1024];
            store.put(None, &unique).unwrap();
        }
        // The 9th unique 16 MiB blob exceeds 128 MiB and must be rejected cleanly.
        let overflow = vec![9_u8; 16 * 1024 * 1024];
        let err = store.put(None, &overflow).unwrap_err();
        assert!(err.to_string().contains("128 MiB"), "{err}");
    }
}
