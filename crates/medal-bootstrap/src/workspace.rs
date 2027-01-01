//! Production path validation and checked workspace writes.
use crate::{config::ResolvedConfig, error::CliError};
use medal_app::{
    error::AppError,
    workspace::{Operation, Report, WorkspaceFiles},
};
use medal_core::{PathAccess, SessionHandle, snapshots::MAX_SNAPSHOT_BYTES};
use medal_protocol::PolicyMode;
use medal_sandbox::WorkspacePathGuard;
use medal_tools::FileReadTracker;
use std::{io::Read, path::Path};

struct Files(WorkspacePathGuard, std::sync::Arc<FileReadTracker>);
impl WorkspaceFiles for Files {
    fn canonical_root(&self) -> &Path {
        self.0.canonical_root()
    }
    fn current(&self, path: &Path) -> Result<Option<String>, AppError> {
        current(&self.0, path).map_err(|e| AppError::Config(e.to_string()))
    }
    fn restore_checked(
        &self,
        path: &Path,
        expected: &[u8],
        before: Option<&[u8]>,
    ) -> Result<(), AppError> {
        self.1.clear();
        self.0
            .restore_checked(path, expected, before)
            .map_err(|e| AppError::Config(e.to_string()))
    }
    fn diff(&self, summary: String, path: &str, old: &str, new: &str) -> String {
        medal_tools::with_unified_diff(summary, path, old, new)
    }
}
fn is_read_only_for_restore(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o200 == 0
    }
    #[cfg(not(unix))]
    {
        meta.permissions().readonly()
    }
}

fn current(guard: &WorkspacePathGuard, path: &Path) -> Result<Option<String>, CliError> {
    let full = guard.canonical_root().join(path);
    if guard.validate(path, PathAccess::Write)? != full {
        return Err(CliError::Config("redirected path".into()));
    }
    match full.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(meta) if !meta.is_file() || is_read_only_for_restore(&meta) => {
            return Err(CliError::Config("not a writable file".into()));
        }
        Ok(_) => {}
    }
    let (resolved, file) = guard.open_file_read(path)?;
    if resolved != full {
        return Err(CliError::Config("redirected path".into()));
    }
    let mut bytes = Vec::new();
    file.take(MAX_SNAPSHOT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    Ok(Some(medal_store::sha256_hex(&bytes)))
}

pub async fn inspect(
    cfg: &ResolvedConfig,
    mode: PolicyMode,
    handle: &SessionHandle,
    tracker: &std::sync::Arc<FileReadTracker>,
    from: usize,
    op: Operation,
) -> Result<Report, CliError> {
    let store = tracker
        .history()
        .ok_or_else(|| CliError::Config("workspace snapshots are unavailable".into()))?;

    let mut policy = crate::wiring::build_policy_engine(cfg);
    policy.set_mode(mode);
    let root = cfg.workspace_root.clone();
    let guard = Files(
        tokio::task::spawn_blocking(move || WorkspacePathGuard::new(&root))
            .await
            .map_err(|e| CliError::Config(e.to_string()))??,
        tracker.clone(),
    );
    medal_app::workspace::inspect(handle, store, guard, policy, cfg.read_only, from, op)
        .await
        .map_err(Into::into)
}

/// On resume, only report an interrupted operation. No workspace write is implicit.
pub async fn recovery_notice(dir: &Path, state: &medal_core::SessionState) -> Option<String> {
    use medal_core::snapshots::SnapshotStore;
    let sid = state.session_id();
    let store = medal_store::snapshots::WorkspaceSnapshots::new(Some(dir.to_owned()));
    match tokio::task::spawn_blocking(move || store.pending_restore(sid)).await {
        Ok(Ok(None)) => None,
        Ok(Ok(Some(progress))) if progress.committed_in(|id| state.is_active_entry(id)) => None,
        Ok(Ok(Some(progress))) => Some(restore_notice(&progress)),
        _ => Some(
            "Cannot read restore checkpoint. Inspect your files before using /changes forget --confirm."
                .into(),
        ),
    }
}

pub fn restore_notice(progress: &medal_core::snapshots::RestoreProgress) -> String {
    let from = progress.from;
    let retry = if let Some(i) = progress.index {
        format!("/changes restore {i} {from} --confirm")
    } else {
        let scope = if progress.target.is_some() {
            "both"
        } else {
            "files"
        };
        format!("/rewind {from} {scope} --confirm")
    };
    format!(
        "Interrupted restore. Review /changes {from} before retrying {retry}. /changes forget --confirm removes only the checkpoint."
    )
}
