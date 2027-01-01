//! Persist an intent before touching the next file. Rebuild the plan from the active branch
//! on every retry. A checkpoint can restrict a restore but cannot supply paths or file data.
use super::{
    AppError, Change, EntryId, PolicyEngine, Report, RestoreProgress, SessionId, SnapshotStore,
    Status, WorkspaceFiles, snapshot_path_allowed,
};
use ring::digest::{Context, SHA256};

pub(super) fn plan(
    files: &[Change],
    head: EntryId,
    from: usize,
    index: Option<usize>,
    target: Option<EntryId>,
) -> Result<RestoreProgress, AppError> {
    let mut digest = Context::new(&SHA256);
    for change in files {
        let edit = &change.edit;
        // Exclude restored_to, which changes as each per-call record is committed.
        let bytes = serde_json::to_vec(&(
            &edit.workspace,
            &edit.path,
            &edit.before,
            &edit.after,
            &change.calls,
            change.first,
            change.last,
        ))
        .map_err(|e| AppError::Config(e.to_string()))?;
        digest.update(&bytes);
    }
    let mut plan = [0; 32];
    plan.copy_from_slice(digest.finish().as_ref());
    Ok(RestoreProgress {
        head,
        from,
        index,
        target,
        plan,
        next: 0,
        total: files.len(),
    })
}

pub(super) fn validate(
    mut intent: RestoreProgress,
    pending: Option<&RestoreProgress>,
) -> Result<RestoreProgress, AppError> {
    if let Some(old) = pending {
        intent.next = old.next;
        if old != &intent || old.next > old.total {
            return Err(AppError::Config("different or stale restore pending; preview changes and retry the original selection or forget the checkpoint".into()));
        }
    }
    Ok(intent)
}

fn record(store: &dyn SnapshotStore, sid: SessionId, change: &Change) -> Result<(), AppError> {
    let target = change.edit.before.clone().map(|hash| (change.first, hash));
    for (turn, call) in change.calls.iter().rev() {
        store
            .record_restore(sid, *turn, call, target.clone())
            .map_err(|err| {
                AppError::Config(format!(
                    "file restored but progress incomplete for {}: {err}; retry the same selection",
                    change.edit.path.display()
                ))
            })?;
    }
    Ok(())
}

pub(super) fn restore(
    guard: &dyn WorkspaceFiles,
    store: &dyn SnapshotStore,
    sid: SessionId,
    report: &Report,
    policy: &PolicyEngine,
    mut progress: RestoreProgress,
) -> Result<usize, AppError> {
    let mut batch = Vec::new();
    let mut bytes = 0;
    let mut repair = None;
    for (i, row) in report.rows.iter().enumerate() {
        let edit = &row.change.edit;
        if row.status == Status::Conflict || (i < progress.next && row.status != Status::Restored) {
            return Err(AppError::Config(format!(
                "restore conflict: {} · no files changed",
                edit.path.display()
            )));
        }
        let interrupted = report
            .pending
            .as_ref()
            .is_some_and(|old| old.head == progress.head && old.next == i);
        if row.status == Status::Restored && !interrupted {
            continue;
        }
        if !snapshot_path_allowed(guard.canonical_root(), &edit.path, sid, Some(policy)) {
            return Err(AppError::Config(format!(
                "restore denied by current policy: {}",
                edit.path.display()
            )));
        }
        let before = edit
            .before
            .as_ref()
            .map(|id| store.contents(sid, id))
            .transpose()?;
        let after = store.contents(sid, &edit.after)?;
        bytes += before.as_ref().map_or(0, Vec::len) + after.len();
        if bytes > 64 * 1024 * 1024 {
            return Err(AppError::Config(
                "restore exceeds 64 MiB · restore individual files instead".into(),
            ));
        }
        if row.status == Status::Restored {
            // The atomic file replacement succeeded but metadata publication may have failed.
            repair = Some(&row.change);
        } else {
            batch.push((i, &row.change, before, after));
        }
    }
    if let Some(change) = repair {
        record(store, sid, change)?;
    }
    for (n, (i, change, before, after)) in batch.iter().enumerate() {
        progress.next = *i;
        store.save_restore(sid, Some(&progress))?;
        let path = &change.edit.path;
        guard
            .restore_checked(path, after, before.as_deref())
            .map_err(|err| {
                AppError::Config(format!(
                    "restore stopped after {n} file(s); {}: {err}; retry the same selection",
                    path.display()
                ))
            })?;
        record(store, sid, change)?;
    }
    if progress.target.is_some() && progress.total > 0 {
        // Other processes can still edit an earlier file while we restore a later one.
        for row in &report.rows {
            let edit = &row.change.edit;
            if guard.current(&edit.path)? != edit.before {
                return Err(AppError::Config(format!(
                    "file changed during restore: {} · conversation unchanged",
                    edit.path.display()
                )));
            }
        }
        progress.next = progress.total;
        store.save_restore(sid, Some(&progress))?;
    } else if report.pending.is_some() || !batch.is_empty() {
        store.save_restore(sid, None)?;
    }
    Ok(batch.len())
}
