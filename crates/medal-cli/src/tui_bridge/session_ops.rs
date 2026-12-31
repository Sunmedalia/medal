//! 会话生命周期操作（提示词提交、模型/会话热切、分叉同步、元数据装配与历史持久化）。

use std::io::{self, Write};
use std::path::Path;

use medal_core::{SessionStatus, SessionStore, ThinkingConfig};
use medal_protocol::{AgentEvent, ContentBlock, EntryId, PolicyMode, SessionId};
use medal_store::JsonlSessionStore;
use medal_tui::{
    BannerInfo, SessionOption, TuiAction, TuiConfig, TuiEvent, TuiSessionInfo, TuiState,
    hydrate_from_entries,
};

use crate::commands::builtin::current_git_branch_async;
use crate::controller::SessionController;
use crate::doctor::StartupIssue;
use crate::error::CliError;
use crate::input::expand_at_mentions;
use crate::render::CommandSink;
use crate::tui_ops::{self, format_api_key_status};

use super::actions::dispatch_actions;
use super::slash::emit_slash_notice;
use super::{BridgeCtx, TuiCommandSink, TurnRestoreGuard, current_terminal_width};

pub(super) async fn submit_user_prompt(
    raw: &str,
    label: Option<&str>,
    temporary_mode: Option<PolicyMode>,
    temporary_thinking: Option<ThinkingConfig>,
    temporary_model: Option<&str>,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if !ctx.ctrl.provider_ready && temporary_model.is_none() {
        let pid = ctx.ctrl.cfg.catalog_entry.provider_id.clone();
        tui_ops::open_auth_overlay(ctx, Some(pid));
        return Ok(());
    }
    let content_blocks = if let Some(lbl) = label {
        ctx.state.apply_tui_event(
            TuiEvent::Notice {
                text: format!("running workflow '{lbl}'"),
                is_error: false,
            },
            width,
        );
        vec![ContentBlock::text(raw)]
    } else {
        let expanded = expand_at_mentions(raw, &ctx.ctrl.cfg.workspace_root);
        for warn in &expanded.warnings {
            ctx.state.apply_tui_event(
                TuiEvent::Notice {
                    text: warn.clone(),
                    is_error: true,
                },
                width,
            );
        }
        let attachments = to_attachment_summaries(&expanded.attachments);
        ctx.state.apply_tui_event(
            TuiEvent::PromptPrepared {
                text: raw.to_owned(),
                attachments,
            },
            width,
        );
        expanded.into_content_blocks()
    };

    if temporary_mode == Some(PolicyMode::Yolo) && !ctx.ctrl.yolo_confirmed {
        ctx.state.apply_tui_event(
            TuiEvent::Notice {
                text: "command/skill requires YOLO mode; run /yolo first to confirm disabling the OS sandbox".to_owned(),
                is_error: true,
            },
            width,
        );
        return Ok(());
    }

    ctx.restore_guard = TurnRestoreGuard {
        active: temporary_mode.is_some()
            || temporary_thinking.is_some()
            || temporary_model.is_some(),
        old_mode: temporary_mode.map(|_| ctx.ctrl.policy_mode),
        old_non_plan: ctx.ctrl.previous_non_plan_mode,
        old_yolo_restore: temporary_mode.map(|_| ctx.ctrl.save_yolo_restore_state()),
        old_thinking: temporary_thinking
            .as_ref()
            .map(|_| ctx.ctrl.cfg.thinking.clone()),
        old_cfg: temporary_model.map(|_| ctx.ctrl.cfg.clone()),
        switched_model: false,
    };

    let mut sink = TuiCommandSink::new(ctx.ctrl.cfg.catalog_entry.pricing, "turn", false);
    let prep: Result<(), CliError> = async {
        if let Some(mode) = temporary_mode {
            ctx.ctrl.set_policy_mode_live(mode, &mut sink).await?;
        }
        if let Some(model) = temporary_model {
            ctx.ctrl.switch_model(model, &mut sink).await?;
            ctx.restore_guard.switched_model = true;
        }
        if let Some(thinking) = temporary_thinking {
            ctx.ctrl.set_thinking_live(thinking, &mut sink).await?;
        }
        Ok(())
    }
    .await;
    let prep_actions = flush_sink_to_state(&mut sink, &mut ctx.state, &mut ctx.ctrl, width);
    let _ = prep_actions;

    if let Err(err) = prep {
        let restore_res = ctx
            .restore_guard
            .restore(&mut ctx.ctrl, &mut ctx.state, width)
            .await;
        ctx.state.apply_tui_event(
            TuiEvent::Notice {
                text: format!("command error: {err}"),
                is_error: true,
            },
            width,
        );
        restore_res?;
        return Ok(());
    }

    ctx.state.mark_turn_pending();
    if let Err(err) = ctx.ctrl.wired.handle.prompt_blocks(content_blocks).await {
        ctx.state.turn_pending = false;
        return Err(err.into());
    }
    Ok(())
}

pub(crate) async fn open_session_picker(ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if ctx.ctrl.cfg.ephemeral {
        ctx.state.apply_tui_event(
            TuiEvent::Notice {
                text: "cannot resume disk sessions in --ephemeral mode".to_owned(),
                is_error: true,
            },
            width,
        );
        return Ok(());
    }
    let metas = JsonlSessionStore::new(&ctx.ctrl.cfg.session_dir)
        .list_sessions()
        .await?;
    let options: Vec<SessionOption> = metas
        .into_iter()
        .map(|m| SessionOption {
            is_current: m.id == ctx.ctrl.wired.session_id,
            id: m.id,
            model: m.model,
            title: m.title,
            workspace_root: m.workspace_root,
            entry_count: m.entry_count,
            updated_at_ms: m.updated_at_ms,
        })
        .collect();
    ctx.state
        .apply_tui_event(TuiEvent::OpenSessionPicker(options), width);
    Ok(())
}

pub(super) async fn switch_model_live(spec: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    if ctx.state.is_busy() || ctx.state.compacting {
        emit_slash_notice(
            ctx,
            "cannot switch model while a turn is running — wait or press Esc",
            true,
        );
        return Ok(());
    }
    let width = current_terminal_width(&ctx.terminal);
    let mut sink = TuiCommandSink::new(ctx.ctrl.cfg.catalog_entry.pricing, "model", false);
    match ctx.ctrl.switch_model_interactive(spec, &mut sink).await {
        Ok(ready) => {
            if !ready {
                let _ = sink.write_notice(&format!(
                    "{} · API key required",
                    ctx.ctrl.cfg.catalog_entry.provider_id
                ));
            }
        }
        Err(err) => {
            let _ = sink.write_notice(&err.to_string());
        }
    }
    let sink_actions = flush_sink_to_state(&mut sink, &mut ctx.state, &mut ctx.ctrl, width);
    tui_ops::refresh_all_ui_snapshots(ctx, None).await;
    let _ = Box::pin(dispatch_actions(sink_actions, ctx)).await?;
    Ok(())
}

pub(super) async fn switch_session_live(
    session_id: SessionId,
    fork_entry: Option<EntryId>,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    if ctx.state.is_busy() || ctx.state.compacting {
        emit_slash_notice(
            ctx,
            "cannot switch session while a turn is running — wait or press Esc",
            true,
        );
        return Ok(());
    }
    let width = current_terminal_width(&ctx.terminal);
    let mut sink = TuiCommandSink::new(ctx.ctrl.cfg.catalog_entry.pricing, "resume", false);
    if let Err(err) = ctx
        .ctrl
        .switch_session(session_id, fork_entry, &mut sink)
        .await
    {
        let _ = flush_sink_to_state(&mut sink, &mut ctx.state, &mut ctx.ctrl, width);
        ctx.state.apply_tui_event(
            TuiEvent::Notice {
                text: err.to_string(),
                is_error: true,
            },
            width,
        );
        return Ok(());
    }
    sync_after_session_reset(ctx).await?;
    let _ = flush_sink_to_state(&mut sink, &mut ctx.state, &mut ctx.ctrl, width);
    Ok(())
}

pub(super) async fn fork_to_entry_live(
    entry_id: EntryId,
    restored_input: Option<String>,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    if ctx.state.is_busy() || ctx.state.compacting {
        emit_slash_notice(
            ctx,
            "cannot rewind while a turn is running — wait or press Esc",
            true,
        );
        return Ok(());
    }
    ctx.ctrl.wired.handle.fork(entry_id).await?;
    if let Some(text) = restored_input
        && !text.trim().is_empty()
    {
        ctx.state.composer.set_text(&text);
        ctx.state.refresh_autocomplete();
    }
    Ok(())
}

pub(super) async fn sync_transcript_from_branch(ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let entries = ctx.ctrl.wired.handle.active_branch().await?;
    let hydrated = hydrate_from_entries(&entries, ctx.ctrl.cfg.catalog_entry.pricing);
    ctx.state
        .apply_tui_event(TuiEvent::SyncTranscript(hydrated), width);
    Ok(())
}

pub(crate) async fn sync_after_session_reset(ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let snap = ctx.ctrl.wired.handle.status().await?;
    let info = build_session_info(&ctx.ctrl, &snap).await;
    let banner = BannerInfo {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        model_id: info.model_id.clone(),
        provider_id: info.provider_id.clone(),
        provider_ready: info.provider_ready,
        api_key_status: info.api_key_status.clone(),
        protocol: info.protocol,
        thinking: info.thinking,
        effort: info.effort.clone(),
        policy_mode: info.policy_mode,
        sandbox_enabled: ctx.ctrl.cfg.sandbox_enabled,
        workspace: ctx.ctrl.cfg.workspace_root.display().to_string(),
        git_branch: info.git_branch.clone(),
        session_id: info.session_id,
        memory_count: ctx.ctrl.cfg.memory_files.len(),
        builtin_command_count: ctx.ctrl.registry.builtin_command_count(),
        custom_command_count: ctx.ctrl.registry.custom_command_count(),
        skill_count: ctx.ctrl.cfg.skills.len(),
    };
    let entries = ctx.ctrl.wired.handle.active_branch().await?;
    let history = hydrate_from_entries(&entries, ctx.ctrl.cfg.catalog_entry.pricing);
    ctx.state.apply_tui_event(
        TuiEvent::ResetSession {
            session: Box::new(info),
            banner: Box::new(banner),
            history,
        },
        width,
    );
    if !snap.todos.is_empty() {
        ctx.state
            .apply_tui_event(TuiEvent::TodosUpdated(snap.todos), width);
    }
    ctx.state.apply_tui_event(
        TuiEvent::ModelCatalogUpdated(tui_ops::collect_model_options_with_auth(&ctx.ctrl)),
        width,
    );
    let _ = super::sync_background_jobs_status(ctx).await;
    Ok(())
}

pub(super) fn sync_ctrl_from_agent_event(ctrl: &mut SessionController, event: &AgentEvent) {
    if let AgentEvent::ContextCompacted { checkpoint_id, .. } = event {
        ctrl.wired.head_entry_id = Some(*checkpoint_id);
        ctrl.wired.clear_file_tracker();
    } else if let AgentEvent::SessionForked { new_head_id, .. } = event {
        ctrl.wired.head_entry_id = Some(*new_head_id);
        ctrl.wired.clear_file_tracker();
    } else if let AgentEvent::PolicyModeChanged { current, .. } = event {
        ctrl.policy_mode = *current;
        ctrl.cfg.policy_mode = *current;
        if *current != PolicyMode::Plan {
            ctrl.previous_non_plan_mode = Some(*current);
        }
    } else if let AgentEvent::ThinkingChanged { thinking } = event {
        ctrl.cfg.thinking = thinking.clone();
    }
}

pub(crate) fn flush_sink_to_state(
    sink: &mut TuiCommandSink,
    state: &mut TuiState,
    ctrl: &mut SessionController,
    width: u16,
) -> Vec<TuiAction> {
    let (tui_evts, agent_evts) = sink.drain();
    for ae in &agent_evts {
        sync_ctrl_from_agent_event(ctrl, ae);
    }
    state.config.sandbox_enabled = ctrl.cfg.sandbox_enabled;
    let actions = state.apply_agent_batch(agent_evts, width);
    for te in tui_evts {
        state.apply_tui_event(te, width);
    }
    actions
}

pub(super) fn build_tui_config(ctrl: &SessionController) -> TuiConfig {
    let ws_name = ctrl
        .cfg
        .workspace_root
        .file_name()
        .and_then(|s| s.to_str())
        .map_or_else(
            || ctrl.cfg.workspace_root.display().to_string(),
            str::to_owned,
        );
    TuiConfig {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        workspace_name: ws_name,
        workspace_path: ctrl.cfg.workspace_root.display().to_string(),
        sandbox_enabled: ctrl.cfg.sandbox_enabled,
        read_only: ctrl.cfg.read_only,
        use_color: ctrl.cfg.use_color,
        initial_fullscreen: ctrl.cfg.tui.fullscreen,
        mouse_scroll: ctrl.cfg.tui.mouse_scroll,
        markdown_line_numbers: ctrl.cfg.tui.markdown_line_numbers,
        status_bar: ctrl.cfg.tui.status_bar.clone(),
        memory_count: ctrl.cfg.memory_files.len(),
        builtin_command_count: ctrl.registry.builtin_command_count(),
        custom_command_count: ctrl.registry.custom_command_count(),
        skill_count: ctrl.cfg.skills.len(),
    }
}

pub(crate) async fn build_session_info(
    ctrl: &SessionController,
    snap: &SessionStatus,
) -> TuiSessionInfo {
    let pricing = ctrl.cfg.catalog_entry.pricing;
    let estimated_cost_usd = pricing.map(|p| p.estimate_cost_usd(snap.cumulative_usage));
    let api_key_status = format_api_key_status(&ctrl.cfg);
    let git_branch = current_git_branch_async(ctrl.cfg.workspace_root.clone()).await;
    TuiSessionInfo {
        approver: (ctrl.cfg.approval.provider != "human")
            .then(|| ctrl.cfg.approval.provider.clone()),
        session_id: snap.session_id,
        model_id: snap.model.clone(),
        provider_id: ctrl.cfg.catalog_entry.provider_id.clone(),
        provider_ready: ctrl.provider_ready,
        api_key_status,
        protocol: ctrl.cfg.catalog_entry.protocol,
        thinking: snap.thinking.mode,
        effort: snap.thinking.effort.map(|e| e.as_str().to_owned()),
        policy_mode: snap.policy_mode,
        context_utilization_percent: snap.context.utilization_percent,
        context_estimated_tokens: snap.context.total_estimated_tokens,
        context_window: snap.context.context_window,
        cumulative_usage: snap.cumulative_usage,
        estimated_cost_usd,
        pricing,
        git_branch,
    }
}

pub(super) fn emit_initial_setup_card(ctrl: &SessionController, state: &mut TuiState, width: u16) {
    if ctrl.startup_issues.is_empty() {
        return;
    }
    let issues = ctrl
        .startup_issues
        .iter()
        .map(|issue| match issue {
            StartupIssue::InvalidGlobalConfig { .. } => "config.toml",
            StartupIssue::InvalidAuthFile { .. } => "auth.json",
            StartupIssue::CorruptedCatalogCache { .. } => "models.dev cache",
        })
        .collect::<Vec<_>>()
        .join(", ");
    state.apply_tui_event(
        TuiEvent::ShowSetupCard {
            title: "Check configuration".into(),
            items: vec![(String::new(), issues)],
            hint: String::new(),
        },
        width,
    );
}

#[cfg(test)]
pub(super) fn collect_model_options(
    catalog: &medal_provider::ModelCatalog,
) -> Vec<medal_tui::ModelOption> {
    catalog
        .list_entries(None)
        .into_iter()
        .map(|e| medal_tui::ModelOption {
            provider_id: e.provider_id.clone(),
            model_id: e.model_id.clone(),
            display_name: e.display_name.clone(),
            protocol: e.protocol,
            context_window: e.capabilities.context_window,
            max_output_tokens: e.capabilities.max_output_tokens,
            supports_thinking: e.capabilities.supports_thinking,
            input_per_mtok: e.pricing.map(|p| p.input_per_mtok),
            output_per_mtok: e.pricing.map(|p| p.output_per_mtok),
            auth_ready: false,
            auth_tag: None,
        })
        .collect()
}

pub(super) fn to_attachment_summaries(
    items: &[crate::input::AttachedItem],
) -> Vec<medal_tui::AttachmentSummary> {
    items
        .iter()
        .map(|a| medal_tui::AttachmentSummary {
            display_path: a.display_path.clone(),
            is_dir: a.is_dir,
            bytes: a.bytes,
        })
        .collect()
}

pub(super) fn load_history_lines(path: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|line| *line != "#V2" && !line.trim().is_empty())
        .map(unescape_history_line)
        .collect()
}

pub(super) fn history_parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(crate) fn save_history_lines(path: &Path, items: &[String]) -> io::Result<()> {
    let parent = history_parent_dir(path);
    std::fs::create_dir_all(parent)?;
    // 同目录临时文件在 Unix 上默认以 0600 创建，写入成功后原子替换旧历史。
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    writeln!(tmp, "#V2")?;
    for item in items {
        writeln!(tmp, "{}", escape_history_line(item))?;
    }
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

fn escape_history_line(entry: &str) -> String {
    let mut out = String::with_capacity(entry.len());
    for ch in entry.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => {}
            other => out.push(other),
        }
    }
    out
}

fn unescape_history_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') | None => out.push('\\'),
                Some('n') => out.push('\n'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn map_tui_err(err: medal_tui::TuiError) -> CliError {
    match err {
        medal_tui::TuiError::Io(io_err) => CliError::Io(io_err),
        medal_tui::TuiError::Terminal(msg) => CliError::Config(msg),
    }
}
