use crate::commands::CommandAction;
use crate::commands::CommandExecContext;
use crate::error::CliError;
use crate::render::CommandSink;
use crate::wiring::resolve_entry_id_prefix;
use crate::wiring::resolve_session_id_prefix;
use medal_core::SessionState;
use medal_core::SessionStore;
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
    let metas = store.list_sessions().await?;
    let Some(query) = arg else {
        if metas.is_empty() {
            ctx.renderer.write_notice("no saved sessions found")?;
        } else {
            ctx.renderer
                .write_notice("usage: /resume <session_id|prefix|last> (recent sessions below):")?;
            for m in metas.iter().take(8) {
                let title = m.title.as_deref().unwrap_or("(untitled)");
                ctx.renderer
                    .write_plain(&format!("  {} | {} | {}", m.id, m.model, title))?;
            }
        }
        return Ok(CommandAction::Continue);
    };

    let target = if query.eq_ignore_ascii_case("last") {
        let ws_str = ctx.cfg.workspace_root.display().to_string();
        metas
            .iter()
            .find(|m| {
                m.id != ctx.session_id && m.workspace_root.as_deref() == Some(ws_str.as_str())
            })
            .map(|m| m.id)
            .ok_or_else(|| CliError::Config("no saved sessions found to resume".to_owned()))?
    } else {
        resolve_session_id_prefix(&metas, query)?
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
    let metas = store.list_sessions().await?;

    if let Some(raw) = arg {
        let mut parts = raw.splitn(2, char::is_whitespace);
        let sub = parts.next().unwrap_or("");
        let rest = parts.next().map(str::trim).filter(|s| !s.is_empty());
        if sub.eq_ignore_ascii_case("show") {
            let query = rest.ok_or_else(|| {
                CliError::Parse("usage: /sessions show <session_id|prefix>".to_owned())
            })?;
            let sid = resolve_session_id_prefix(&metas, query)?;
            let entries = store.load_entries(&sid).await?;
            let state = SessionState::from_entries(sid, entries)?;
            let branch = state.active_branch()?;
            let mut out = format!(
                "Session: {sid} | model={} | title={:?} | active_entries={}\n",
                state.model().unwrap_or("-"),
                state.title().unwrap_or("(untitled)"),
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
            if ctx.cfg.ephemeral {
                return Err(CliError::Config(
                    "cannot delete disk sessions in --ephemeral mode".to_owned(),
                ));
            }
            let query = rest.ok_or_else(|| {
                CliError::Parse("usage: /sessions delete <session_id|prefix>".to_owned())
            })?;
            let sid = resolve_session_id_prefix(&metas, query)?;
            if sid == ctx.session_id {
                return Err(CliError::Config(
                    "cannot delete the active session; switch with /new or /resume first"
                        .to_owned(),
                ));
            }
            let path = ctx.cfg.session_dir.join(format!("{sid}.jsonl"));
            std::fs::remove_file(&path)?;
            ctx.renderer
                .write_notice(&format!("deleted session {sid}"))?;
            return Ok(());
        }
    }

    if metas.is_empty() {
        ctx.renderer.write_notice("no saved sessions found")?;
        return Ok(());
    }

    let (show_all, limit) = match arg {
        Some(a) if a.eq_ignore_ascii_case("all") => (true, 25),
        Some(a) => (true, a.parse::<usize>().unwrap_or(10).clamp(1, 100)),
        None => (false, 10),
    };

    let ws_str = ctx.cfg.workspace_root.display().to_string();
    let filtered: Vec<_> = metas
        .into_iter()
        .filter(|m| {
            show_all
                || m.workspace_root.is_none()
                || m.workspace_root.as_deref() == Some(ws_str.as_str())
        })
        .take(limit)
        .collect();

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
        let snap = ctx.handle.snapshot().await?;
        ctx.renderer
            .write_notice("usage: /fork <entry_id|prefix> (recent turn entries):")?;
        for rp in snap.rewind_points.iter().rev().take(6) {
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
    *ctx.head_entry_id = Some(new_head_id);
    ctx.file_tracker.clear();
    ctx.renderer.render_event(&AgentEvent::SessionForked {
        from_entry_id,
        new_head_id,
    })?;
    Ok(new_head_id)
}

pub(super) async fn handle_rewind_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let snap = ctx.handle.snapshot().await?;
    if snap.rewind_points.is_empty() {
        ctx.renderer
            .write_notice("no user turns in active branch to rewind")?;
        return Ok(());
    }

    let Some(sub) = arg else {
        ctx.renderer
            .write_notice("Rewind points (use /rewind <turn> or /rewind last):")?;
        for rp in &snap.rewind_points {
            ctx.renderer.write_plain(&format!(
                "  [{:>2}] {}  {}",
                rp.turn_index, rp.user_entry_id, rp.preview
            ))?;
        }
        return Ok(());
    };

    if sub.eq_ignore_ascii_case("list") {
        for rp in &snap.rewind_points {
            ctx.renderer.write_plain(&format!(
                "  [{:>2}] {}  {}",
                rp.turn_index, rp.user_entry_id, rp.preview
            ))?;
        }
        return Ok(());
    }

    let chosen = if sub.eq_ignore_ascii_case("last") {
        snap.rewind_points.last()
    } else {
        let turn_num = sub
            .parse::<usize>()
            .map_err(|_| CliError::Parse(format!("invalid rewind target '{sub}'")))?;
        snap.rewind_points
            .iter()
            .find(|rp| rp.turn_index == turn_num)
    };

    let Some(point) = chosen else {
        ctx.renderer
            .write_notice(&format!("rewind target '{sub}' not found"))?;
        return Ok(());
    };

    let Some(parent_id) = point.parent_entry_id else {
        ctx.renderer
            .write_notice("cannot rewind past session root; use /new to start fresh")?;
        return Ok(());
    };

    let new_head = fork_and_refresh(ctx, parent_id).await?;
    ctx.renderer.write_notice(&format!(
            "rewound before turn {} ('{}') -> head {new_head} (note: workspace files on disk are unchanged)",
            point.turn_index, point.preview
        ))?;
    Ok(())
}

pub(super) async fn handle_rename_cmd<S: CommandSink>(
    arg: Option<&str>,
    ctx: &mut CommandExecContext<'_, S>,
) -> Result<(), CliError> {
    let Some(title) = arg else {
        let snap = ctx.handle.snapshot().await?;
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
