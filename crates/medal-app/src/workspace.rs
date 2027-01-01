//! Workspace history, preflight checks and bounded restore.
use crate::{
    changes::{Change, collect},
    error::AppError,
};
use medal_core::{
    PolicyEngine, SessionHandle,
    snapshots::{SnapshotStore, snapshot_path_allowed},
};
use medal_protocol::{PolicyMode, SessionId};
use std::{path::Path, sync::Arc};

/// Checked filesystem operations supplied by the host. Revalidate bytes at replacement time.
pub trait WorkspaceFiles: Send + 'static {
    fn canonical_root(&self) -> &Path;
    fn current(&self, path: &Path) -> Result<Option<String>, AppError>;
    fn restore_checked(
        &self,
        path: &Path,
        expected: &[u8],
        before: Option<&[u8]>,
    ) -> Result<(), AppError>;
    fn diff(&self, summary: String, path: &str, old: &str, new: &str) -> String;
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ready,
    Restored,
    Conflict,
}

#[derive(Debug)]
pub struct Row {
    pub change: Change,
    pub status: Status,
}
#[derive(Debug, Default)]
pub struct Report {
    pub rows: Vec<Row>,
    pub missing: usize,
    pub diff: Option<String>,
    pub restored: usize,
}

#[derive(Debug, Clone, Copy)]
pub enum Operation {
    List,
    Diff(usize),
    Restore(Option<usize>),
}

fn status(guard: &dyn WorkspaceFiles, change: &mut Change) -> Status {
    let Ok(hash) = guard.current(&change.edit.path) else {
        return Status::Conflict;
    };
    if hash == change.edit.before {
        Status::Restored
    } else if change.interrupted {
        Status::Conflict
    } else if hash.as_ref() == Some(&change.edit.after) {
        Status::Ready
    } else if let Some((target, restored)) = &change.edit.restored_to
        && *target > change.first
        && *target <= change.last
        && hash.as_ref() == Some(restored)
    {
        // Use the verified intermediate version for both the diff and the final byte check.
        change.edit.after.clone_from(restored);
        Status::Ready
    } else {
        Status::Conflict
    }
}

fn preview(
    guard: &dyn WorkspaceFiles,
    store: &dyn SnapshotStore,
    sid: SessionId,
    change: &Change,
) -> Result<String, AppError> {
    let edit = &change.edit;
    let old = edit
        .before
        .as_ref()
        .map(|id| store.contents(sid, id))
        .transpose()?
        .unwrap_or_default();
    let new = store.contents(sid, &edit.after)?;
    let path = edit.path.display().to_string();
    let summary = format!("{path} · {} → {} bytes\n", old.len(), new.len());
    if old.len() + new.len() > 1024 * 1024 || old.contains(&0) || new.contains(&0) {
        return Ok(format!("{summary}Binary or large file · preview omitted"));
    }
    let (Ok(old), Ok(new)) = (std::str::from_utf8(&old), std::str::from_utf8(&new)) else {
        return Ok(format!("{summary}Non-UTF-8 file · preview omitted"));
    };
    let text = guard.diff(summary, &path, old, new);
    let mut out = text.chars().take(48_000).collect::<String>();
    if out.len() < text.len() {
        out.push_str("\n… preview truncated");
    }
    Ok(out)
}

fn restore(
    guard: &dyn WorkspaceFiles,
    store: &dyn SnapshotStore,
    sid: SessionId,
    rows: &[Row],
    policy: &medal_core::PolicyEngine,
) -> Result<usize, AppError> {
    // Preflight the entire requested range, including blob integrity, before touching a file.
    let mut batch = Vec::new();
    let mut bytes = 0;
    for row in rows {
        let edit = &row.change.edit;
        match row.status {
            Status::Conflict => {
                return Err(AppError::Config(format!(
                    "restore conflict: {} · no files changed",
                    edit.path.display()
                )));
            }
            Status::Restored => continue,
            Status::Ready => {}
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
        batch.push((&row.change, before, after));
    }
    for (n, (change, before, after)) in batch.iter().enumerate() {
        let path = &change.edit.path;
        guard
            .restore_checked(path, after, before.as_deref())
            .map_err(|e| {
                AppError::Config(format!(
                    "restore stopped after {n} file(s); {}: {e}",
                    path.display()
                ))
            })?;
        let target = change.edit.before.clone().map(|hash| (change.first, hash));
        for (turn, call) in change.calls.iter().rev() {
            store
                .record_restore(sid, *turn, call, target.clone())
                .map_err(|err| {
                    AppError::Config(format!(
                        "restored {} file(s) but could not record progress for {}: {err}",
                        n + 1,
                        path.display()
                    ))
                })?;
        }
    }
    Ok(batch.len())
}

/// Execute file operations off the async executor. The caller retains the session event stream.
pub async fn inspect(
    handle: &SessionHandle,
    store: Arc<dyn SnapshotStore>,
    guard: impl WorkspaceFiles,
    policy: PolicyEngine,
    read_only: bool,
    from: usize,
    op: Operation,
) -> Result<Report, AppError> {
    if from == 0 {
        return Err(AppError::Parse("expected a positive turn".into()));
    }
    if matches!(op, Operation::Restore(_))
        && (read_only
            || policy.mode() == PolicyMode::Plan
            || handle.tool_policy().await?.policy_mode == PolicyMode::Plan)
    {
        return Err(AppError::Config(
            "file restore is disabled in read-only or plan mode".into(),
        ));
    }
    let sid = handle.session_id();
    let branch = if matches!(op, Operation::Restore(_)) {
        handle.idle_branch().await?
    } else {
        handle.active_branch().await?
    };
    tokio::task::spawn_blocking(move || {
        let root = guard.canonical_root();
        let set = collect(store.as_ref(), sid, root, &branch, from)?;
        // File numbers are relative to this range. Do not read every file in the workspace
        // when only a single diff or restore was requested.
        let files = match op {
            Operation::Diff(i) | Operation::Restore(Some(i)) => {
                let selected = i
                    .checked_sub(1)
                    .and_then(|idx| set.files.into_iter().nth(idx))
                    .ok_or_else(|| {
                        AppError::Parse(format!("unknown change #{i} · use /changes"))
                    })?;
                vec![selected]
            }
            Operation::List | Operation::Restore(None) => set.files,
        };
        let rows: Vec<_> = files
            .into_iter()
            .map(|mut change| Row {
                status: status(&guard, &mut change),
                change,
            })
            .collect();
        let mut report = Report {
            rows,
            missing: set.missing,
            ..Report::default()
        };
        match op {
            Operation::List => {}
            Operation::Diff(_) => {
                if let Some(row) = report.rows.first() {
                    report.diff = Some(preview(&guard, store.as_ref(), sid, &row.change)?);
                }
            }
            Operation::Restore(index) => {
                if report.missing > 0 && index.is_none() {
                    return Err(AppError::Config(
                        "missing snapshots · restore individual files instead".into(),
                    ));
                }
                report.restored = restore(&guard, store.as_ref(), sid, &report.rows, &policy)?;
            }
        }
        Ok(report)
    })
    .await
    .map_err(|e| AppError::Config(e.to_string()))?
}
