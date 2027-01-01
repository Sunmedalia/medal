//! Session-private snapshot blobs and atomically published per-call references.
use crate::{
    FileBlobStore, MemoryBlobStore,
    blob::{is_valid_sha256_hex, read_verified_blob_file},
    sha256_hex,
};
use medal_core::{
    StoreError, ToolContext,
    snapshots::{FileEdit, MAX_SNAPSHOT_BYTES, SnapshotStore, snapshot_path_allowed},
};
use medal_protocol::{MediaSource, SessionId, ToolCallId, TurnId};
use std::{
    collections::HashMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Debug, Default)]
pub struct WorkspaceSnapshots {
    root: Option<PathBuf>,
    volatile: Mutex<HashMap<(SessionId, String), FileEdit>>,
    blobs: MemoryBlobStore,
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

    fn publish(dir: &Path, id: &str, edit: &FileEdit, replace: bool) -> Result<(), StoreError> {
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
            self.blobs.put_bytes(bytes)
        };
        match source {
            MediaSource::BlobRef { blob_id, .. } => Ok(blob_id),
            _ => Err(error("expected local blob")),
        }
    }
}

impl SnapshotStore for WorkspaceSnapshots {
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
                .get_bytes(hash)
                .ok_or_else(|| error("missing in-memory blob"))
        }
    }
}
