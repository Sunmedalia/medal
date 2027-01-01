//! Join the session's edit history with the current workspace without invoking Git.
use crate::{config::ResolvedConfig, error::CliError};
use medal_app::changes::{Change, collect};
use medal_core::{
    PathAccess, SessionHandle,
    snapshots::{MAX_SNAPSHOT_BYTES, SnapshotStore, snapshot_path_allowed},
};
use medal_protocol::{PolicyMode, SessionId};
use medal_sandbox::WorkspacePathGuard;
use medal_tools::FileReadTracker;
use std::{io::Read, path::Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
    Ready,
    Restored,
    Conflict,
}

#[derive(Debug)]
pub(crate) struct Row {
    pub change: Change,
    pub status: Status,
}
impl Row {
    pub(crate) fn label(&self) -> String {
        let kind = if self.change.edit.before.is_some() {
            "M"
        } else {
            "A"
        };
        format!("{kind}  {}", self.change.edit.path.display())
    }
    pub(crate) fn description(&self) -> String {
        let state = match self.status {
            Status::Conflict => "conflict",
            Status::Restored => "restored",
            Status::Ready => "ready",
        };
        let c = &self.change;
        let turns = if c.first == c.last {
            format!("T{}", c.first)
        } else {
            format!("T{}–{}", c.first, c.last)
        };
        let edits = if c.count == 1 { "edit" } else { "edits" };
        format!("{turns} · {} {edits} · {state}", c.count)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Report {
    pub rows: Vec<Row>,
    pub missing: usize,
    pub diff: Option<String>,
    pub restored: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum Operation {
    List,
    Diff(usize),
    Restore(Option<usize>),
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

fn status(guard: &WorkspacePathGuard, change: &mut Change) -> Status {
    let Ok(hash) = current(guard, &change.edit.path) else {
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

fn preview(store: &dyn SnapshotStore, sid: SessionId, change: &Change) -> Result<String, CliError> {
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
    let text = medal_tools::with_unified_diff(summary, &path, old, new);
    let mut out = text.chars().take(48_000).collect::<String>();
    if out.len() < text.len() {
        out.push_str("\n… preview truncated");
    }
    Ok(crate::render::sanitize_terminal_text(&out))
}

fn restore(
    guard: &WorkspacePathGuard,
    store: &dyn SnapshotStore,
    sid: SessionId,
    rows: &[Row],
    policy: &medal_core::PolicyEngine,
) -> Result<usize, CliError> {
    // Preflight the entire requested range, including blob integrity, before touching a file.
    let mut batch = Vec::new();
    let mut bytes = 0;
    for row in rows {
        let edit = &row.change.edit;
        match row.status {
            Status::Conflict => {
                return Err(CliError::Config(format!(
                    "restore conflict: {} · no files changed",
                    edit.path.display()
                )));
            }
            Status::Restored => continue,
            Status::Ready => {}
        }
        if !snapshot_path_allowed(guard.canonical_root(), &edit.path, sid, Some(policy)) {
            return Err(CliError::Config(format!(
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
            return Err(CliError::Config(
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
                CliError::Config(format!(
                    "restore stopped after {n} file(s); {}: {e}",
                    path.display()
                ))
            })?;
        let target = change.edit.before.clone().map(|hash| (change.first, hash));
        for (turn, call) in change.calls.iter().rev() {
            store
                .record_restore(sid, *turn, call, target.clone())
                .map_err(|err| {
                    CliError::Config(format!(
                        "restored {} file(s) but could not record progress for {}: {err}",
                        n + 1,
                        path.display()
                    ))
                })?;
        }
    }
    Ok(batch.len())
}

pub(crate) async fn inspect(
    cfg: &ResolvedConfig,
    mode: PolicyMode,
    handle: &SessionHandle,
    tracker: &FileReadTracker,
    from: usize,
    op: Operation,
) -> Result<Report, CliError> {
    if matches!(op, Operation::Restore(_)) && (cfg.read_only || mode == PolicyMode::Plan) {
        return Err(CliError::Config(
            "file restore is disabled in read-only or plan mode".into(),
        ));
    }
    let store = tracker
        .history()
        .ok_or_else(|| CliError::Config("workspace snapshots are unavailable".into()))?;
    let root = cfg.workspace_root.clone();
    let sid = handle.session_id();
    let branch = handle.active_branch().await?;
    let mut policy = crate::wiring::build_policy_engine(cfg);
    policy.set_mode(mode);
    let result = tokio::task::spawn_blocking(move || {
        let guard = WorkspacePathGuard::new(&root)?;
        let set = collect(store.as_ref(), sid, &root, &branch, from)?;
        // File numbers are relative to this range. Do not read every file in the workspace
        // when only a single diff or restore was requested.
        let files = match op {
            Operation::Diff(i) | Operation::Restore(Some(i)) => {
                let selected = i
                    .checked_sub(1)
                    .and_then(|idx| set.files.into_iter().nth(idx))
                    .ok_or_else(|| {
                        CliError::Parse(format!("unknown change #{i} · use /changes"))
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
                    report.diff = Some(preview(store.as_ref(), sid, &row.change)?);
                }
            }
            Operation::Restore(index) => {
                if report.missing > 0 && index.is_none() {
                    return Err(CliError::Config(
                        "missing snapshots · restore individual files instead".into(),
                    ));
                }
                report.restored = restore(&guard, store.as_ref(), sid, &report.rows, &policy)?;
            }
        }
        Ok(report)
    })
    .await
    .map_err(|e| CliError::Config(e.to_string()))?;
    if matches!(op, Operation::Restore(_)) {
        tracker.clear();
    }
    result
}
