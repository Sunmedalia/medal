use crate::changes::{Operation, Report, RowDisplay, inspect};
use crate::commands::CommandAction;
use crate::commands::CommandExecContext;
use crate::error::CliError;
use crate::render::CommandSink;
use crate::wiring::resolve_entry_id_prefix;
use medal_app::sessions::{Sessions, history as session_history};
use medal_core::SessionState;
use medal_protocol::AgentEvent;
use medal_protocol::EntryId;
use medal_store::JsonlSessionStore;
use std::fmt::Write as _;

pub(super) async fn handle_resume_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    if ctx.cfg.ephemeral {
        ctx.renderer
            .write_notice("cannot resume disk sessions in --ephemeral mode")?;
        return Ok(CommandAction::Continue);
    }
    let store = JsonlSessionStore::new(&ctx.cfg.session_dir);
    let Some(query) = arg else {
        let (_, metas) = store.recent_sessions(8, |_| true).await?;
        if metas.is_empty() {
            ctx.renderer.write_notice("no saved sessions found")?;
        } else {
            ctx.renderer
                .write_notice("usage: /resume <session_id|prefix|last> (recent sessions below):")?;
            for m in &metas {
                let title = m.title.as_deref().unwrap_or("(untitled)");
                ctx.renderer
                    .write_plain(&format!("  {} | {} | {}", m.id, m.model, title))?;
            }
        }
        return Ok(CommandAction::Continue);
    };

    let target = if query.eq_ignore_ascii_case("last") {
        let ws_str = ctx.cfg.workspace_root.display().to_string();
        let (_, recent) = store
            .recent_sessions(
                1,
                session_history::resume_filter(&ws_str, false, Some(ctx.session_id)),
            )
            .await?;
        recent
            .first()
            .map(|m| m.id)
            .ok_or_else(|| CliError::Config("no saved sessions found to resume".to_owned()))?
    } else {
        session_history::resolve_session_id(&store, query).await?
    };

    Ok(CommandAction::SwitchSession {
        session_id: target,
        fork_entry: None,
    })
}

pub(super) async fn handle_sessions_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let store = JsonlSessionStore::new(&ctx.cfg.session_dir);

    if let Some(raw) = arg {
        let mut parts = raw.splitn(2, char::is_whitespace);
        let sub = parts.next().unwrap_or("");
        let rest = parts.next().map(str::trim).filter(|s| !s.is_empty());
        if sub.eq_ignore_ascii_case("show") {
            let query = rest.ok_or_else(|| {
                CliError::Parse("usage: /sessions show <session_id|prefix>".to_owned())
            })?;
            let loaded = session_history::load_session(&store, query).await?;
            let branch = loaded.active_branch()?;
            let mut out = format!(
                "Session: {} | model={} | title={:?} | active_entries={}\n",
                loaded.session_id,
                loaded.state.model().unwrap_or("-"),
                loaded.state.title().unwrap_or("(untitled)"),
                branch.len()
            );
            for (idx, entry) in branch.iter().take(40).enumerate() {
                let _ = writeln!(
                    out,
                    "  [{idx:>3}] {}  {}",
                    entry.id,
                    crate::summarize_entry(&entry.payload)
                );
            }
            if branch.len() > 40 {
                let _ = writeln!(out, "  ... ({} total entries)", branch.len());
            }
            ctx.renderer.write_plain(out.trim_end())?;
            return Ok(());
        }
        if sub.eq_ignore_ascii_case("delete") {
            let query = rest.ok_or_else(|| {
                CliError::Parse("usage: /sessions delete <session_id|prefix>".to_owned())
            })?;
            let sid = Sessions {
                active: ctx.handle,
                ephemeral: ctx.cfg.ephemeral,
            }
            .delete_by_query(&store, query)
            .await?;
            ctx.renderer
                .write_notice(&format!("deleted session {sid}"))?;
            return Ok(());
        }
    }

    let (show_all, limit) = match arg {
        Some(a) if a.eq_ignore_ascii_case("all") => (true, 25),
        Some(a) => (true, a.parse::<usize>().unwrap_or(10).clamp(1, 100)),
        None => (false, 10),
    };

    let ws_str = ctx.cfg.workspace_root.display().to_string();
    let (total, filtered) = store
        .recent_sessions(limit, session_history::list_filter(&ws_str, show_all))
        .await?;
    if total == 0 {
        ctx.renderer.write_notice("no saved sessions found")?;
        return Ok(());
    }

    if filtered.is_empty() {
        ctx.renderer
            .write_notice("no sessions in this workspace (try /sessions all)")?;
        return Ok(());
    }

    for m in filtered {
        let marker = if m.id == ctx.session_id { "*" } else { " " };
        let title = m.title.as_deref().unwrap_or("(untitled)");
        ctx.renderer.write_notice(&format!(
            "{marker}{} | {} | entries={} | {}",
            m.id, m.model, m.entry_count, title
        ))?;
    }
    Ok(())
}

// 直接从活跃运行时读取当前分支条目，同时兼容持久化会话与 `--ephemeral` 内存会话，且始终与运行时 HEAD 对齐。
pub(super) async fn active_session_state<S: CommandSink>(
    ctx: &CommandExecContext<'_, S>,
) -> Result<SessionState, CliError> {
    let entries = ctx.handle.active_branch().await?;
    Ok(SessionState::from_entries(ctx.session_id, entries)?)
}

pub(super) async fn handle_fork_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let Some(query) = arg else {
        let points = ctx.handle.rewind_points().await?;
        ctx.renderer
            .write_notice("usage: /fork <entry_id|prefix> (recent turn entries):")?;
        for rp in points.iter().rev().take(6) {
            ctx.renderer.write_plain(&format!(
                "  turn {:>2} | {} | {}",
                rp.turn_index, rp.user_entry_id, rp.preview
            ))?;
        }
        return Ok(());
    };

    let target_entry: EntryId = if let Ok(exact) = query.parse::<EntryId>() {
        exact
    } else {
        let state = active_session_state(ctx).await?;
        let branch = state.active_branch()?;
        resolve_entry_id_prefix(&branch, query)?
    };

    fork_and_refresh(ctx, target_entry).await?;
    Ok(())
}

async fn fork_and_refresh<S: CommandSink>(
    ctx: &mut CommandExecContext<'_, S>,
    from_entry_id: EntryId,
) -> Result<EntryId, CliError> {
    let new_head_id = ctx.handle.fork_confirmed(from_entry_id).await?;
    publish_fork(ctx, from_entry_id, new_head_id)
}
fn publish_fork<S: CommandSink>(
    ctx: &mut CommandExecContext<'_, S>,
    from_entry_id: EntryId,
    new_head_id: EntryId,
) -> Result<EntryId, CliError> {
    *ctx.head_entry_id = Some(new_head_id);
    ctx.file_tracker.clear();
    ctx.renderer.render_event(&AgentEvent::SessionForked {
        from_entry_id,
        new_head_id,
    })?;
    Ok(new_head_id)
}

fn print_changes<S: CommandSink>(report: &Report, sink: &mut S) -> Result<(), CliError> {
    sink.write_notice(&format!(
        "Session changes · {} files · built-in edits only (excludes shell and subagents)",
        report.rows.len()
    ))?;
    if let Some(progress) = &report.pending {
        sink.write_notice(&medal_bootstrap::workspace::restore_notice(progress))?;
    }
    if report.missing > 0 {
        sink.write_notice(&format!("{} writes without snapshots", report.missing))?;
    }
    for (idx, row) in report.rows.iter().enumerate() {
        sink.write_plain(&format!(
            "  [{}] {} · {}",
            idx + 1,
            row.label(),
            row.description()
        ))?;
    }
    Ok(())
}

pub(super) async fn handle_changes_cmd<S: CommandSink>(
    args: &str,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    let parts: Vec<_> = args.split_whitespace().collect();
    let number = |n: &str| {
        n.parse::<usize>()
            .ok()
            .filter(|&i| i > 0)
            .ok_or_else(|| CliError::Parse("expected a positive number".into()))
    };
    let (op, from) = match parts.as_slice() {
        [] | ["list"] => (Operation::List, 1),
        ["forget", "--confirm"] => (Operation::Forget, 1),
        ["forget"] => {
            return Err(CliError::Parse(
                "Review your files, then use /changes forget --confirm to remove only the restore checkpoint".into(),
            ));
        }
        [turn] => (Operation::List, number(turn)?),
        ["diff", i] => (Operation::Diff(number(i)?), 1),
        ["diff", i, turn] => (Operation::Diff(number(i)?), number(turn)?),
        ["restore", i, "--confirm"] => (Operation::Restore(Some(number(i)?)), 1),
        ["restore", i, turn, "--confirm"] => (Operation::Restore(Some(number(i)?)), number(turn)?),
        _ => {
            return Err(CliError::Parse(
                "Usage: /changes [turn] | diff <n> [turn] | restore <n> [turn] --confirm | forget --confirm".into(),
            ));
        }
    };
    let report = inspect(
        ctx.cfg,
        *ctx.policy_mode,
        ctx.handle,
        &ctx.file_tracker,
        from,
        op,
    )
    .await?;
    match op {
        Operation::List => print_changes(&report, ctx.renderer)?,
        Operation::Diff(_) => ctx
            .renderer
            .write_plain(report.diff.as_deref().unwrap_or_default())?,
        Operation::Forget => ctx
            .renderer
            .write_notice("Restore checkpoint removed · files and chat unchanged")?,
        Operation::Restore(_) | Operation::Rewind { .. } => ctx.renderer.write_notice(&format!(
            "Restored {} file(s) · conversation unchanged",
            report.restored
        ))?,
    }
    Ok(CommandAction::Continue)
}

fn parse_rewind(sub: &str) -> Result<(&str, &str, bool), CliError> {
    let parts: Vec<_> = sub.split_whitespace().collect();
    Ok(match parts.as_slice() {
        [target] => (*target, "chat", false),
        [target, scope @ ("files" | "both")] => (*target, *scope, false),
        [target, scope @ ("files" | "both"), "--confirm"] => (*target, *scope, true),
        _ => {
            return Err(CliError::Parse(
                "Usage: /rewind <turn|last> [files|both] [--confirm]".into(),
            ));
        }
    })
}

pub(super) async fn handle_rewind_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<CommandAction, CliError> {
    let points = ctx.handle.rewind_points().await?;
    if points.is_empty() {
        ctx.renderer
            .write_notice("no user turns in active branch to rewind")?;
        return Ok(CommandAction::Continue);
    }

    let sub = arg.unwrap_or("list");
    if sub.eq_ignore_ascii_case("list") {
        if arg.is_none() {
            ctx.renderer
                .write_notice("Rewind points (use /rewind <turn> or /rewind last):")?;
        }
        for rp in &points {
            ctx.renderer.write_plain(&format!(
                "  [{:>2}] {}  {}",
                rp.turn_index, rp.user_entry_id, rp.preview
            ))?;
        }
        return Ok(CommandAction::Continue);
    }

    let (sub, scope, confirm) = parse_rewind(sub)?;
    let chosen = if sub.eq_ignore_ascii_case("last") {
        points.last()
    } else {
        let turn_num = sub
            .parse::<usize>()
            .map_err(|_| CliError::Parse(format!("invalid rewind target '{sub}'")))?;
        points.iter().find(|rp| rp.turn_index == turn_num)
    };

    let Some(point) = chosen else {
        ctx.renderer
            .write_notice(&format!("rewind target '{sub}' not found"))?;
        return Ok(CommandAction::Continue);
    };

    if scope != "chat" && !confirm {
        let report = inspect(
            ctx.cfg,
            *ctx.policy_mode,
            ctx.handle,
            &ctx.file_tracker,
            point.turn_index,
            Operation::List,
        )
        .await?;
        print_changes(&report, ctx.renderer)?;
        ctx.renderer.write_notice(&format!(
            "Preview only · run /rewind {} {scope} --confirm to apply",
            point.turn_index
        ))?;
        return Ok(CommandAction::Continue);
    }
    let parent = point
        .parent_entry_id
        .ok_or_else(|| CliError::Config("cannot rewind past session root".into()))?;
    if scope == "chat" {
        medal_app::session::rewind(ctx.handle, point, async { Ok::<_, CliError>(()) }).await?;
    } else {
        let op = if scope == "both" {
            Operation::Rewind {
                user: point.user_entry_id,
                parent,
            }
        } else {
            Operation::Restore(None)
        };
        let report = inspect(
            ctx.cfg,
            *ctx.policy_mode,
            ctx.handle,
            &ctx.file_tracker,
            point.turn_index,
            op,
        )
        .await?;
        if scope == "both" {
            *ctx.head_entry_id = Some(parent);
        }
        ctx.renderer.write_notice(&format!(
            "Restored {} file(s) · shell and subagent edits excluded",
            report.restored
        ))?;
        if scope == "files" {
            return Ok(CommandAction::Continue);
        }
    }
    let new_head = publish_fork(ctx, parent, parent)?;
    let note = if scope == "chat" {
        " (note: workspace files on disk are unchanged)"
    } else {
        ""
    };
    ctx.renderer.write_notice(&format!(
        "rewound before turn {} ('{}') -> head {new_head}{note}",
        point.turn_index, point.preview
    ))?;
    let restored_input = (!point.raw_input.trim().is_empty()).then(|| point.raw_input.clone());
    Ok(CommandAction::Rewound { restored_input })
}

pub(super) async fn handle_rename_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let Some(title) = arg else {
        let snap = ctx.handle.status().await?;
        let current = snap.title.as_deref().unwrap_or("(untitled)");
        ctx.renderer.write_notice(&format!(
            "current title: {current} | usage: /rename <title>"
        ))?;
        return Ok(());
    };
    if let Some(title) = ctx.handle.rename_confirmed(title).await? {
        ctx.renderer
            .render_event(&AgentEvent::SessionRenamed { title })?;
    }
    Ok(())
}

pub(super) async fn handle_compact_cmd<S: CommandSink>(
    focus: Option<String>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    // 先确保 Compact 请求已进入命令队列，再监听 Ctrl-C，避免 Cancel 在背压下反超 Compact。
    let pending = ctx.handle.start_compact_confirmed(focus).await?;
    let ack = pending.wait();
    tokio::pin!(ack);
    let outcome = tokio::select! {
        biased;
        res = &mut ack => res,
        ctrl = tokio::signal::ctrl_c() => {
            ctrl?;
            ctx.handle.cancel().await?;
            ack.await
        }
    };
    match outcome {
        Ok(event) => {
            if let AgentEvent::ContextCompacted { checkpoint_id, .. } = &event {
                *ctx.head_entry_id = Some(*checkpoint_id);
                ctx.file_tracker.clear();
            }
            ctx.renderer.render_event(&event)
        }
        Err(medal_core::CoreError::Cancelled) => ctx.renderer.write_notice("compaction cancelled"),
        Err(err) => Err(err.into()),
    }
}
