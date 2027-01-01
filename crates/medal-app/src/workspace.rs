//! Workspace history, preflight checks and bounded restore.
use crate::{
    changes::{Change, collect_history},
    error::AppError,
};
use medal_core::{
    PolicyEngine, SessionHandle,
    snapshots::{RestoreProgress, SnapshotStore, ToolHistory, snapshot_path_allowed},
};
use medal_protocol::{EntryId, PolicyMode, SessionId};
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
    pub pending: Option<RestoreProgress>,
}

#[derive(Debug, Clone, Copy)]
pub enum Operation {
    List,
    Diff(usize),
    Restore(Option<usize>),
    /// A confirmed file restore followed by a checked fork before the selected user message.
    Rewind {
        user: EntryId,
        parent: EntryId,
    },
    /// Forget only the interrupted operation, without changing files or chat.
    Forget,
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

mod recovery;

/// Read-only queries copy only successful tool identities. A restore retains the actor's
/// writer lease across preflight, blocking I/O, and the optional branch switch.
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
    let sid = handle.session_id();
    let context = Inspection {
        sid,
        guard,
        store: store.clone(),
        policy,
        from,
        op,
    };
    if matches!(op, Operation::List | Operation::Diff(_)) {
        let history = handle.tool_history().await?;
        return tokio::task::spawn_blocking(move || context.execute(&history))
            .await
            .map_err(|e| AppError::Config(e.to_string()))?;
    }
    let target = if let Operation::Rewind { parent, .. } = op {
        Some(parent)
    } else {
        None
    };
    handle
        .update_workspace(
            target,
            move |history, mode| {
                if matches!(context.op, Operation::Forget) {
                    if read_only {
                        return Err(AppError::Config(
                            "cannot clear restore checkpoint in read-only mode".into(),
                        ));
                    }
                } else if read_only
                    || context.policy.mode() == PolicyMode::Plan
                    || mode == PolicyMode::Plan
                {
                    return Err(AppError::Config(
                        "file restore is disabled in read-only or plan mode".into(),
                    ));
                }
                context.execute(&history)
            },
            move || {
                if let Err(err) = store.save_restore(sid, None) {
                    tracing::warn!(%err,"rewind committed; checkpoint cleanup pending");
                }
            },
        )
        .await
}

struct Inspection<G> {
    sid: SessionId,
    guard: G,
    store: Arc<dyn SnapshotStore>,
    policy: PolicyEngine,
    from: usize,
    op: Operation,
}

impl<G: WorkspaceFiles> Inspection<G> {
    fn execute(self, history: &ToolHistory) -> Result<Report, AppError> {
        let Self {
            sid,
            guard,
            store,
            policy,
            from,
            op,
        } = self;
        if matches!(op, Operation::Forget) {
            store.save_restore(sid, None)?;
            return Ok(Report::default());
        }
        let target = if let Operation::Rewind { user, parent } = op {
            if history.turns.get(from - 1) != Some(&(user, Some(parent))) {
                return Err(AppError::Config(
                    "rewind point changed; refresh and retry".into(),
                ));
            }
            Some(parent)
        } else {
            None
        };
        let raw_pending = store.pending_restore(sid).map_err(|e| {
            AppError::Config(format!(
                "{e}; inspect the session or forget the recovery record"
            ))
        })?;
        let committed = raw_pending
            .as_ref()
            .is_some_and(|progress| progress.committed_in(|id| history.contains(id)));
        let pending = raw_pending.filter(|_| !committed);
        let set = collect_history(store.as_ref(), sid, guard.canonical_root(), history, from)?;
        let index = match op {
            Operation::Diff(i) | Operation::Restore(Some(i)) => Some(i),
            _ => None,
        };
        let files = if let Some(i) = index {
            let selected = i
                .checked_sub(1)
                .and_then(|idx| set.files.into_iter().nth(idx))
                .ok_or_else(|| AppError::Parse(format!("unknown change #{i} · use /changes")))?;
            vec![selected]
        } else {
            set.files
        };
        let write = matches!(op, Operation::Restore(_) | Operation::Rewind { .. });
        let mut progress = None;
        if write {
            if committed {
                store.save_restore(sid, None)?;
            }
            if set.missing > 0 && index.is_none() {
                return Err(AppError::Config(
                    "missing snapshots · restore individual files instead".into(),
                ));
            }
            let head = history
                .head
                .ok_or_else(|| AppError::Config("missing session head".into()))?;
            let plan = recovery::plan(&files, head, from, index, target)?;
            progress = Some(recovery::validate(plan, pending.as_ref())?);
        }
        let rows = files
            .into_iter()
            .map(|mut change| Row {
                status: status(&guard, &mut change),
                change,
            })
            .collect();
        let mut report = Report {
            rows,
            missing: set.missing,
            pending,
            ..Report::default()
        };
        if matches!(op, Operation::Diff(_))
            && let Some(row) = report.rows.first()
        {
            report.diff = Some(preview(&guard, store.as_ref(), sid, &row.change)?);
        }
        if let Some(progress) = progress {
            report.restored =
                recovery::restore(&guard, store.as_ref(), sid, &report, &policy, progress)?;
            report.pending = None;
        }
        Ok(report)
    }
}
