//! All menu actions use the same checked slash commands as the REPL.
use super::{BridgeCtx, current_terminal_width, slash::emit_slash_notice};
use crate::{
    changes::{Operation, Report, RowDisplay, Status, inspect},
    error::CliError,
};
use medal_tui::{QuickSelectItem, QuickSelectOverlayState as Menu, TuiEvent};
use std::fmt::Write as _;

fn item(
    label: impl Into<String>,
    description: impl Into<String>,
    value: impl Into<String>,
    locked: bool,
) -> QuickSelectItem {
    QuickSelectItem {
        label: label.into(),
        description: description.into(),
        value: value.into(),
        locked,
        is_active: false,
    }
}

fn menu(report: &Report, from: usize, action: &str, read_only: bool) -> Result<Menu, CliError> {
    if !matches!(action, "list" | "files" | "both") {
        return file_menu(report, from, action, read_only);
    }
    let ready = report
        .rows
        .iter()
        .filter(|r| r.status == Status::Ready)
        .count();
    let conflicts = report
        .rows
        .iter()
        .filter(|r| r.status == Status::Conflict)
        .count();
    let blocked = read_only || conflicts > 0 || report.missing > 0 || report.rows.is_empty();
    let retry_files = report
        .pending
        .as_ref()
        .is_some_and(|p| p.from == from && p.index.is_none() && p.target.is_none());
    let mut title = format!("Session changes · T{from}+ · {ready} ready");
    if conflicts > 0 {
        let _ = write!(title, " · {conflicts} conflict(s)");
    }
    let mut items = Vec::new();
    let mut rows = Vec::new();
    for (idx, row) in report.rows.iter().enumerate() {
        rows.push(item(
            row.label(),
            row.description(),
            format!(":file {from} {}", idx + 1),
            false,
        ));
    }
    let warning = if read_only {
        "read-only mode".into()
    } else if report.missing > 0 {
        format!("{} missing snapshots", report.missing)
    } else if conflicts > 0 {
        "resolve conflicts first".into()
    } else if ready == 0 && retry_files {
        "finish interrupted restore".into()
    } else {
        format!("{ready} ready · built-in edits only")
    };
    if action == "list" {
        items.extend(rows);
        if items.is_empty() {
            items.push(item(
                "No tracked edits",
                "Shell and subagents excluded",
                "",
                true,
            ));
        }
        items.push(item(
            "Restore files…",
            &warning,
            format!(":files {from}"),
            blocked || (ready == 0 && !retry_files),
        ));
        items.push(item(
            "Restore files + chat…",
            &warning,
            format!(":both {from}"),
            blocked,
        ));
        Ok(Menu::new(title, "changes", items))
    } else {
        items.push(item("Cancel", "Keep workspace unchanged", "", false));
        let label = if action == "both" {
            "Restore files + rewind chat"
        } else {
            "Restore files only"
        };
        items.push(item(
            label,
            warning,
            format!("{from} {action} --confirm"),
            blocked || (action == "files" && ready == 0 && !retry_files),
        ));
        for mut row in rows {
            row.locked = true;
            items.push(row);
        }
        Ok(Menu::new(
            format!("Confirm rewind · before T{from}"),
            "rewind",
            items,
        ))
    }
}

fn file_menu(
    report: &Report,
    from: usize,
    action: &str,
    read_only: bool,
) -> Result<Menu, CliError> {
    let mut items = Vec::new();
    let invalid = || CliError::Parse("Invalid change selection · reopen /changes".into());
    let (kind, index) = action.split_once(' ').ok_or_else(invalid)?;
    let i = index.parse::<usize>().map_err(|_| invalid())?;
    let row = report
        .rows
        .get(i.checked_sub(1).ok_or_else(invalid)?)
        .ok_or_else(invalid)?;
    let retry_file = report
        .pending
        .as_ref()
        .is_some_and(|p| p.from == from && p.index == Some(i) && p.target.is_none());
    let repairing = retry_file && row.status == Status::Restored;
    let locked = read_only || !(row.status == Status::Ready || repairing);
    let back = item(
        "Back to changes",
        format!("From turn {from}"),
        format!(":list {from}"),
        false,
    );
    match kind {
        "file" => {
            items.push(item(
                "View diff",
                "Recorded before → after",
                format!("diff {i} {from}"),
                false,
            ));
            items.push(item(
                "Restore this file…",
                if read_only {
                    "read-only mode".into()
                } else if repairing {
                    "finish interrupted restore".into()
                } else {
                    row.description()
                },
                format!(":confirm {from} {i}"),
                locked,
            ));
            items.push(back);
        }
        "confirm" => {
            items.push(back);
            let label = if repairing {
                "Finish interrupted restore"
            } else if row.change.edit.before.is_none() {
                "Delete created file"
            } else {
                "Restore original contents"
            };
            items.push(item(
                label,
                "Keep conversation",
                format!("restore {i} {from} --confirm"),
                locked,
            ));
        }
        _ => return Err(invalid()),
    }
    Ok(Menu::new(row.label(), "changes", items))
}

async fn open(ctx: &mut BridgeCtx, args: &str) -> Result<(), CliError> {
    if ctx.state.is_busy() || ctx.state.compacting {
        return Err(CliError::Config(
            "View workspace changes between turns".into(),
        ));
    }
    let parts: Vec<_> = args.split_whitespace().collect();
    let (action, turn) = match parts.as_slice() {
        [] => ("list".into(), "1"),
        [kind, turn] => (kind.trim_start_matches(':').to_owned(), *turn),
        [kind, turn, index] => (format!("{} {index}", kind.trim_start_matches(':')), *turn),
        _ => return Err(CliError::Parse("invalid changes menu".into())),
    };
    let from = turn
        .parse::<usize>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| CliError::Parse("invalid turn".into()))?;
    let ctrl = &ctx.ctrl;
    let report = inspect(
        &ctrl.cfg,
        ctrl.policy_mode,
        &ctrl.wired.handle,
        &ctrl.wired.file_tracker(),
        from,
        Operation::List,
    )
    .await?;
    if let Some(progress) = &report.pending {
        emit_slash_notice(
            ctx,
            medal_bootstrap::workspace::restore_notice(progress),
            false,
        );
    }
    let overlay = menu(
        &report,
        from,
        &action,
        ctx.ctrl.cfg.read_only || ctx.ctrl.policy_mode == medal_protocol::PolicyMode::Plan,
    )?;
    let width = current_terminal_width(&ctx.terminal);
    ctx.state
        .apply_tui_event(TuiEvent::OpenQuickSelect(overlay), width);
    Ok(())
}

pub(super) async fn show(ctx: &mut BridgeCtx, args: &str) {
    if let Err(err) = open(ctx, args).await {
        emit_slash_notice(ctx, err.to_string(), true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::changes::Row;
    use medal_app::changes::Change;
    use medal_core::snapshots::FileEdit;

    #[test]
    fn changes_default_to_preview_or_cancel_and_block_unsafe_restores() {
        let mut report = Report {
            rows: vec![Row {
                change: Change {
                    edit: FileEdit {
                        workspace: ".".into(),
                        path: "notes".into(),
                        before: None,
                        after: "hash".into(),
                        restored_to: None,
                    },
                    latest_call: (
                        medal_protocol::TurnId::new(),
                        medal_protocol::ToolCallId::new("test").unwrap(),
                    ),
                    calls: vec![(
                        medal_protocol::TurnId::new(),
                        medal_protocol::ToolCallId::new("test").unwrap(),
                    )],
                    first: 2,
                    last: 2,
                    count: 1,
                    interrupted: false,
                },
                status: Status::Ready,
            }],
            ..Report::default()
        };
        let file = menu(&report, 2, "file 1", false).unwrap();
        assert_eq!(file.items[file.selected].value, "diff 1 2");
        let confirm = menu(&report, 2, "confirm 1", false).unwrap();
        assert_eq!(confirm.items[confirm.selected].value, ":list 2");
        assert_eq!(confirm.items[1].label, "Delete created file");
        assert_eq!(confirm.items[1].value, "restore 1 2 --confirm");
        let both = menu(&report, 2, "both", false).unwrap();
        assert_eq!(both.items[both.selected].label, "Cancel");
        assert_eq!(both.items[1].value, "2 both --confirm");
        assert!(menu(&report, 2, "file 1", true).unwrap().items[1].locked);
        report.missing = 1;
        assert!(menu(&report, 2, "both", false).unwrap().items[1].locked);
        report.rows[0].status = Status::Conflict;
        assert!(menu(&report, 2, "confirm 1", false).unwrap().items[1].locked);
        assert!(menu(&report, 2, "confirm 0", false).is_err());

        report.missing = 0;
        report.rows[0].status = Status::Restored;
        // Without a matching pending checkpoint, already-restored entries stay locked.
        assert!(menu(&report, 2, "list", false).unwrap().items[1].locked);
        assert!(menu(&report, 2, "file 1", false).unwrap().items[1].locked);
        // Matching batch file-only checkpoint unlocks retry even when ready == 0.
        report.pending = Some(medal_core::snapshots::RestoreProgress {
            head: medal_protocol::EntryId::new(),
            from: 2,
            index: None,
            target: None,
            plan: [0; 32],
            next: 0,
            total: 1,
        });
        assert!(!menu(&report, 2, "list", false).unwrap().items[1].locked);
        assert!(!menu(&report, 2, "files", false).unwrap().items[1].locked);
        assert!(menu(&report, 2, "file 1", false).unwrap().items[1].locked);
        assert!(menu(&report, 2, "files", true).unwrap().items[1].locked);
        // Matching single-file checkpoint unlocks file repair menu and keeps conflict locked.
        report.pending.as_mut().unwrap().index = Some(1);
        assert!(menu(&report, 2, "list", false).unwrap().items[1].locked);
        assert!(!menu(&report, 2, "file 1", false).unwrap().items[1].locked);
        let repair = menu(&report, 2, "confirm 1", false).unwrap();
        assert!(!repair.items[1].locked);
        assert_eq!(repair.items[1].label, "Finish interrupted restore");
        report.rows[0].status = Status::Conflict;
        assert!(menu(&report, 2, "file 1", false).unwrap().items[1].locked);
    }
}
