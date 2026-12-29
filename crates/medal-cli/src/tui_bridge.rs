//! 富终端 TUI 组合根桥接层：连接 [`medal_tui`] 纯状态机与 [`SessionController`] 运行时。

use std::io::{self, Stdout, Write};
use std::path::Path;
use std::time::Duration;

use crossterm::event::{Event as CrosstermEvent, EventStream, KeyEventKind};
use futures::StreamExt;
use medal_core::{SessionSnapshot, SessionStore, ThinkingConfig};
use medal_protocol::{AgentEvent, ApprovalDecision, EntryId, PolicyMode, SessionId};
use medal_provider::{ModelCatalog, ModelPricing};
use medal_store::JsonlSessionStore;
use medal_tui::{
    BannerInfo, CrosstermSurface, InlineTerminal, SessionOption, SlashCommandItem,
    SlashCompleterKind, TerminalGuard, TerminalSurface, TuiAction, TuiConfig, TuiEvent,
    TuiSessionInfo, TuiState, desired_viewport_height, hydrate_from_entries,
    render_inline_viewport, spawn_workspace_indexer,
};
use tokio::sync::mpsc;

use crate::auth::AuthStore;
use crate::commands::builtin::current_git_branch;
use crate::commands::{ArgCompleterKind, CommandAction, SlashCommandRegistry};
use crate::config::{FileConfig, ResolvedConfig};
use crate::controller::SessionController;
use crate::doctor::StartupIssue;
use crate::error::CliError;
use crate::input::{expand_at_mentions, run_local_shell};
use crate::render::CommandSink;
use crate::tui_ops::{
    self, BackgroundResult, collect_model_options_with_auth, collect_provider_ids,
    count_doctor_issues, format_api_key_status,
};
use crate::wiring::WiredSession;

/// 将斜杠命令与本地确认事件的文本/报表输出捕获为 [`TuiEvent`] 的前端无关适配器。
#[derive(Debug, Default)]
pub struct TuiCommandSink {
    events: Vec<TuiEvent>,
    agent_events: Vec<AgentEvent>,
    pricing: Option<ModelPricing>,
    report_title: String,
    diff_mode: bool,
}

impl TuiCommandSink {
    /// 构造默认命令输出接收器。
    pub fn new(
        pricing: Option<ModelPricing>,
        report_title: impl Into<String>,
        diff_mode: bool,
    ) -> Self {
        Self {
            events: Vec::new(),
            agent_events: Vec::new(),
            pricing,
            report_title: report_title.into(),
            diff_mode,
        }
    }

    /// 取出已收集的 [`TuiEvent`] 与控制面 [`AgentEvent`]。
    pub fn drain(&mut self) -> (Vec<TuiEvent>, Vec<AgentEvent>) {
        (
            std::mem::take(&mut self.events),
            std::mem::take(&mut self.agent_events),
        )
    }
}

impl CommandSink for TuiCommandSink {
    fn write_notice(&mut self, msg: &str) -> Result<(), CliError> {
        self.events.push(TuiEvent::Notice {
            text: msg.to_owned(),
            is_error: false,
        });
        Ok(())
    }

    fn write_plain(&mut self, text: &str) -> Result<(), CliError> {
        self.events.push(TuiEvent::CommandReport {
            title: self.report_title.clone(),
            body: text.to_owned(),
            is_diff: self.diff_mode,
        });
        Ok(())
    }

    fn render_context_breakdown(
        &mut self,
        breakdown: &medal_core::ContextBreakdown,
    ) -> Result<(), CliError> {
        self.events
            .push(TuiEvent::ContextBreakdown(breakdown.clone()));
        Ok(())
    }

    fn render_event(&mut self, event: &AgentEvent) -> Result<(), CliError> {
        self.agent_events.push(event.clone());
        Ok(())
    }

    fn pricing(&self) -> Option<ModelPricing> {
        self.pricing
    }

    fn set_pricing(&mut self, pricing: Option<ModelPricing>) {
        self.pricing = pricing;
        self.events.push(TuiEvent::PricingUpdated(pricing));
    }
}

#[derive(Debug, Default)]
struct TurnRestoreGuard {
    active: bool,
    old_mode: Option<PolicyMode>,
    old_non_plan: Option<PolicyMode>,
    old_thinking: Option<ThinkingConfig>,
    old_cfg: Option<ResolvedConfig>,
    switched_model: bool,
}

impl TurnRestoreGuard {
    async fn restore(
        &mut self,
        ctrl: &mut SessionController,
        state: &mut TuiState,
        width: u16,
    ) -> Result<(), CliError> {
        if !self.active {
            return Ok(());
        }
        self.active = false;
        let mut sink = TuiCommandSink::new(ctrl.cfg.catalog_entry.pricing, "restore", false);
        let res: Result<(), CliError> = async {
            if let Some(old_mode) = self.old_mode.take() {
                if ctrl.policy_mode != old_mode {
                    ctrl.set_policy_mode_live(old_mode, &mut sink).await?;
                }
                ctrl.previous_non_plan_mode = self.old_non_plan.take();
            }

            if self.switched_model
                && let Some(old_cfg) = self.old_cfg.take()
            {
                self.switched_model = false;
                ctrl.install_model(old_cfg, &mut sink).await?;
            } else if let Some(old_thinking) = self.old_thinking.take()
                && ctrl.cfg.thinking != old_thinking
            {
                ctrl.set_thinking_live(old_thinking, &mut sink).await?;
            }
            Ok(())
        }
        .await;

        let _ = flush_sink_to_state(&mut sink, state, ctrl, width);
        res
    }
}

pub(crate) struct BridgeCtx {
    pub(crate) ctrl: SessionController,
    pub(crate) terminal: InlineTerminal<CrosstermSurface<Stdout>>,
    pub(crate) state: TuiState,
    restore_guard: TurnRestoreGuard,
    history_path: std::path::PathBuf,
    pub(crate) bg_tx: mpsc::Sender<BackgroundResult>,
}

/// 启动富终端 Inline TUI 交互会话，统一驱动按键流、智能体事件流、异步索引与审批面板。
#[allow(clippy::too_many_arguments)]
pub async fn run_tui_session(
    cfg: &ResolvedConfig,
    global_cfg: Option<FileConfig>,
    project_cfg: Option<FileConfig>,
    catalog: ModelCatalog,
    wired: WiredSession,
    auth_store: AuthStore,
    provider_ready: bool,
    startup_issues: Vec<StartupIssue>,
    initial_prompt: Option<String>,
) -> Result<(), CliError> {
    let mut term_guard = TerminalGuard::enter().map_err(map_tui_err)?;
    let terminal = InlineTerminal::new(CrosstermSurface::new(io::stdout())).map_err(map_tui_err)?;
    let ctrl = SessionController::with_auth_and_issues(
        wired,
        cfg.clone(),
        global_cfg,
        project_cfg,
        catalog,
        auth_store,
        provider_ready,
        startup_issues,
    );
    let snap = ctrl.wired.handle.snapshot().await?;
    let init_w = current_terminal_width(&terminal);

    let mut state = TuiState::new(
        build_tui_config(&ctrl),
        build_session_info(&ctrl, &snap),
        collect_slash_items(&ctrl.registry),
        collect_model_options_with_auth(&ctrl),
        init_w,
    );
    state.apply_tui_event(
        TuiEvent::ProviderListUpdated(collect_provider_ids(&ctrl)),
        init_w,
    );
    emit_initial_setup_card(&ctrl, &mut state, init_w);

    let history_path = ctrl.cfg.medal_home.join("history.txt");
    if !cfg.ephemeral {
        state
            .composer
            .set_history(load_history_lines(&history_path));
    }

    if ctrl.wired.head_entry_id.is_some() {
        let entries = ctrl.wired.handle.active_branch().await?;
        let hydrated = hydrate_from_entries(&entries, ctrl.cfg.catalog_entry.pricing);
        state.apply_tui_event(TuiEvent::HydrateHistory(hydrated), init_w);
    }

    let (file_tx, mut file_rx) = mpsc::channel(4);
    spawn_workspace_indexer(ctrl.cfg.workspace_root.clone(), file_tx);
    let (bg_tx, mut bg_rx) = mpsc::channel(8);

    let mut ctx = Box::new(BridgeCtx {
        ctrl,
        terminal,
        state,
        restore_guard: TurnRestoreGuard::default(),
        history_path,
        bg_tx,
    });

    let loop_res: Result<(), CliError> = async {
        if let Some(first) = initial_prompt
            && !first.trim().is_empty()
        {
            dispatch_actions(vec![TuiAction::SubmitPrompt(first)], &mut ctx).await?;
        }

        render_current_frame(&mut ctx.terminal, &mut ctx.state)?;
        run_event_loop(&mut ctx, &mut file_rx, &mut bg_rx).await
    }
    .await;

    let _ = ctx
        .restore_guard
        .restore(
            &mut ctx.ctrl,
            &mut ctx.state,
            current_terminal_width(&ctx.terminal),
        )
        .await;
    if !ctx.ctrl.cfg.ephemeral
        && let Err(err) = save_history_lines(&ctx.history_path, ctx.state.composer.history())
    {
        tracing::warn!(%err, "failed to save TUI history");
    }
    let _ = ctx.ctrl.wired.handle.shutdown().await;
    let finish_res = ctx.terminal.finish_inline().map_err(map_tui_err);
    term_guard.restore();
    finish_res?;

    if !ctx.ctrl.cfg.ephemeral {
        let sid = ctx.ctrl.wired.session_id.to_string();
        let short = &sid[..sid.len().min(8)];
        println!("Session {sid} ended. Resume with: medal -r {short}");
    }

    loop_res
}

async fn run_event_loop(
    ctx: &mut BridgeCtx,
    file_rx: &mut mpsc::Receiver<Vec<String>>,
    bg_rx: &mut mpsc::Receiver<BackgroundResult>,
) -> Result<(), CliError> {
    let mut event_stream = EventStream::new();
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut file_rx_open = true;
    let mut bg_rx_open = true;

    loop {
        let animate = ctx.state.needs_animation_tick();
        tokio::select! {
            maybe_ct = event_stream.next() => {
                match maybe_ct {
                    Some(Ok(ct_evt)) => {
                        let (should_quit, needs_redraw) = handle_crossterm_event(ct_evt, ctx).await?;
                        if should_quit {
                            break;
                        }
                        if !needs_redraw {
                            continue;
                        }
                    }
                    Some(Err(err)) => return Err(CliError::Io(err)),
                    None => break,
                }
            }
            maybe_agent = ctx.ctrl.wired.events.recv() => {
                let Some(evt) = maybe_agent else {
                    break;
                };
                if handle_agent_event(evt, ctx).await? {
                    break;
                }
            }
            maybe_files = file_rx.recv(), if file_rx_open => {
                if let Some(files) = maybe_files {
                    let w = current_terminal_width(&ctx.terminal);
                    ctx.state.apply_tui_event(TuiEvent::FileIndexReady(files), w);
                } else {
                    file_rx_open = false;
                    continue;
                }
            }
            maybe_bg = bg_rx.recv(), if bg_rx_open => {
                if let Some(res) = maybe_bg {
                    tui_ops::handle_background_result(res, ctx).await;
                } else {
                    bg_rx_open = false;
                    continue;
                }
            }
            _ = ticker.tick(), if animate => {
                ctx.state.tick();
            }
        }
        render_current_frame(&mut ctx.terminal, &mut ctx.state)?;
    }

    Ok(())
}

async fn handle_crossterm_event(
    event: CrosstermEvent,
    ctx: &mut BridgeCtx,
) -> Result<(bool, bool), CliError> {
    let size = ctx.terminal.surface().size().map_err(map_tui_err)?;
    match event {
        CrosstermEvent::Key(key) if key.kind != KeyEventKind::Release => {
            let actions = ctx.state.handle_key(key, size.width, size.height);
            let quit = dispatch_actions(actions, ctx).await?;
            Ok((quit, true))
        }
        CrosstermEvent::Paste(text) => {
            ctx.state.handle_paste(&text);
            Ok((false, true))
        }
        CrosstermEvent::Resize(_, _) => {
            ctx.terminal.invalidate();
            Ok((false, true))
        }
        _ => Ok((false, false)),
    }
}

async fn handle_agent_event(event: AgentEvent, ctx: &mut BridgeCtx) -> Result<bool, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let should_refresh_snap = matches!(
        event,
        AgentEvent::TurnCompleted { .. }
            | AgentEvent::ContextCompacted { .. }
            | AgentEvent::SessionForked { .. }
            | AgentEvent::PolicyModeChanged { .. }
            | AgentEvent::ThinkingChanged { .. }
            | AgentEvent::ModelChanged { .. }
    );
    let is_forked = matches!(event, AgentEvent::SessionForked { .. });
    let is_fatal_turn_end = matches!(
        event,
        AgentEvent::TurnCompleted { .. }
            | AgentEvent::Error {
                recoverable: false,
                ..
            }
    );

    sync_ctrl_from_agent_event(&mut ctx.ctrl, &event);

    let actions = ctx.state.apply_agent_event(event, width);

    if is_fatal_turn_end {
        ctx.restore_guard
            .restore(&mut ctx.ctrl, &mut ctx.state, width)
            .await?;
    }

    if is_forked {
        sync_transcript_from_branch(ctx).await?;
    }

    if should_refresh_snap {
        if let Ok(snap) = ctx.ctrl.wired.handle.snapshot().await {
            ctx.state.apply_tui_event(
                TuiEvent::SessionUpdated(build_session_info(&ctx.ctrl, &snap)),
                width,
            );
        }
        let branch = current_git_branch(&ctx.ctrl.cfg.workspace_root);
        ctx.state
            .apply_tui_event(TuiEvent::GitBranchUpdated(branch), width);
    }

    dispatch_actions(actions, ctx).await
}

async fn dispatch_actions(actions: Vec<TuiAction>, ctx: &mut BridgeCtx) -> Result<bool, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    for action in actions {
        match action {
            TuiAction::Quit => return Ok(true),
            TuiAction::EnterAltScreen => {
                ctx.terminal.enter_alt_screen().map_err(map_tui_err)?;
            }
            TuiAction::LeaveAltScreen => {
                ctx.terminal.leave_alt_screen().map_err(map_tui_err)?;
            }
            TuiAction::RedrawScreen => {
                ctx.terminal
                    .reset_screen_for_redraw()
                    .map_err(map_tui_err)?;
            }
            TuiAction::Cancel => {
                let _ = ctx.ctrl.wired.handle.cancel().await;
            }
            TuiAction::SubmitPrompt(raw) => {
                submit_user_prompt(&raw, None, None, None, None, ctx).await?;
            }
            TuiAction::Steer(raw) => {
                let expanded = expand_at_mentions(&raw, &ctx.ctrl.cfg.workspace_root);
                for warn in expanded.warnings {
                    ctx.state.apply_tui_event(
                        TuiEvent::Notice {
                            text: warn,
                            is_error: true,
                        },
                        width,
                    );
                }
                let attachments = to_attachment_summaries(&expanded.attachments);
                ctx.state.apply_tui_event(
                    TuiEvent::PromptPrepared {
                        text: raw,
                        attachments,
                    },
                    width,
                );
                ctx.ctrl.wired.handle.steer(expanded.final_prompt).await?;
            }
            TuiAction::RunLocalShell(command) => handle_local_shell(&command, ctx).await?,
            TuiAction::ExecuteSlash { name, args } => {
                if handle_slash_command(&name, &args, ctx).await? {
                    return Ok(true);
                }
            }
            TuiAction::ApprovalResponse {
                call_id,
                decision,
                switch_to_auto_edit,
            } => handle_approval_response(call_id, decision, switch_to_auto_edit, ctx).await?,
            TuiAction::SetPolicyMode(target) => request_policy_mode_async(target, ctx).await?,
            TuiAction::SwitchModel(spec) => switch_model_live(&spec, ctx).await?,
            TuiAction::SwitchSession(sid) => switch_session_live(sid, None, ctx).await?,
            TuiAction::ForkToEntry(entry_id) => fork_to_entry_live(entry_id, ctx).await?,
            other => dispatch_overlay_or_session_action(other, ctx).await?,
        }
    }
    Ok(false)
}

async fn dispatch_overlay_or_session_action(
    action: TuiAction,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    match action {
        TuiAction::SaveProviderAuth {
            provider_id,
            api_key,
            base_url,
            protocol,
            default_model,
            is_custom,
        } => {
            tui_ops::handle_save_provider_auth(
                ctx,
                provider_id,
                api_key,
                base_url,
                protocol,
                default_model,
                is_custom,
            )
            .await;
        }
        TuiAction::RemoveProviderAuth { provider_id } => {
            tui_ops::handle_remove_provider_auth(ctx, &provider_id).await;
        }
        TuiAction::TestProviderConnection {
            provider_id,
            api_key,
            base_url,
            protocol,
        } => {
            tui_ops::handle_test_provider_connection(
                ctx,
                &provider_id,
                api_key,
                base_url,
                protocol,
            );
        }
        TuiAction::UpdateSetting { key, value } => {
            tui_ops::handle_update_setting(ctx, key, value).await?;
        }
        TuiAction::ReloadConfigFromDisk => {
            tui_ops::handle_reload_config_from_disk(ctx).await;
        }
        TuiAction::RunDoctorRepair { repair_id } => {
            tui_ops::handle_doctor_repair(ctx, &repair_id).await;
        }
        TuiAction::RunDoctorRepairAll => {
            tui_ops::handle_doctor_repair_all(ctx).await;
        }
        TuiAction::RefreshDoctor => {
            tui_ops::handle_refresh_doctor(ctx).await;
        }
        TuiAction::SyncModelsCatalog => {
            tui_ops::handle_sync_models_catalog(ctx);
        }
        TuiAction::OpenAuthForProvider(focus) => {
            tui_ops::open_auth_overlay(ctx, focus);
        }
        TuiAction::OpenSettings => {
            tui_ops::open_settings_overlay(ctx);
        }
        TuiAction::OpenDoctor => {
            tui_ops::open_doctor_overlay(ctx);
        }
        TuiAction::DeleteSession(sid) => {
            tui_ops::handle_delete_session(ctx, sid).await;
        }
        TuiAction::RenameSession { session_id, title } => {
            tui_ops::handle_rename_session(ctx, session_id, &title).await;
        }
        TuiAction::ExportSession(sid) => {
            tui_ops::handle_export_session(ctx, sid).await;
        }
        _ => {}
    }
    Ok(())
}

async fn request_policy_mode_async(
    target: PolicyMode,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if ctx.ctrl.cfg.read_only && target != PolicyMode::Plan {
        ctx.state.apply_tui_event(
            TuiEvent::Notice {
                text: "cannot change mode under --sandbox read-only".to_owned(),
                is_error: true,
            },
            width,
        );
        return Ok(());
    }
    ctx.ctrl.wired.handle.set_policy_mode(target).await?;
    Ok(())
}

async fn handle_local_shell(command: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if command.trim().is_empty() {
        ctx.state.apply_tui_event(
            TuiEvent::Notice {
                text: "usage: !<shell command> (for example !git status)".to_owned(),
                is_error: true,
            },
            width,
        );
        return Ok(());
    }
    if ctx.ctrl.cfg.read_only {
        ctx.state.apply_tui_event(
            TuiEvent::Notice {
                text: "local shell disabled by --sandbox read-only".to_owned(),
                is_error: true,
            },
            width,
        );
        return Ok(());
    }
    let ws = ctx.ctrl.cfg.workspace_root.clone();
    let cmd_owned = command.to_owned();
    let exec_res = ctx
        .terminal
        .suspend_for_external(|| async move { run_local_shell(&cmd_owned, &ws).await })
        .await
        .map_err(map_tui_err)?;

    let (exit_code, notice) = match exec_res {
        Ok(code) => (Some(code), None),
        Err(CliError::Interrupted) => (None, Some("local shell interrupted".to_owned())),
        Err(err) => (None, Some(err.to_string())),
    };
    ctx.state.apply_tui_event(
        TuiEvent::LocalShellFinished {
            command: command.to_owned(),
            exit_code,
            notice,
        },
        current_terminal_width(&ctx.terminal),
    );
    let branch = current_git_branch(&ctx.ctrl.cfg.workspace_root);
    ctx.state.apply_tui_event(
        TuiEvent::GitBranchUpdated(branch),
        current_terminal_width(&ctx.terminal),
    );
    Ok(())
}

async fn handle_approval_response(
    call_id: medal_protocol::ToolCallId,
    decision: ApprovalDecision,
    switch_to_auto_edit: bool,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    if switch_to_auto_edit {
        request_policy_mode_async(PolicyMode::AutoEdit, ctx).await?;
    }
    ctx.ctrl
        .wired
        .handle
        .approve_tool(call_id, decision)
        .await?;
    Ok(())
}

async fn try_handle_tui_overlay_slash(
    name: &str,
    trimmed: &str,
    ctx: &mut BridgeCtx,
) -> Result<bool, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if matches!(name, "login" | "auth" | "key" | "keys") {
        let focus = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        tui_ops::open_auth_overlay(ctx, focus);
        return Ok(true);
    }
    if name == "logout" {
        if trimmed.is_empty() {
            tui_ops::open_auth_overlay(ctx, None);
        } else {
            tui_ops::handle_remove_provider_auth(ctx, trimmed).await;
        }
        return Ok(true);
    }
    if matches!(name, "settings" | "prefs")
        || (name == "config" && trimmed.eq_ignore_ascii_case("edit"))
    {
        tui_ops::open_settings_overlay(ctx);
        return Ok(true);
    }
    if name == "doctor" {
        if trimmed.is_empty() {
            tui_ops::open_doctor_overlay(ctx);
            return Ok(true);
        }
        if trimmed.eq_ignore_ascii_case("fix") {
            tui_ops::open_doctor_overlay(ctx);
            tui_ops::handle_doctor_repair_all(ctx).await;
            return Ok(true);
        }
    }
    if name == "models" && trimmed.eq_ignore_ascii_case("sync") {
        tui_ops::handle_sync_models_catalog(ctx);
        return Ok(true);
    }
    if name == "sessions" && trimmed.is_empty() {
        open_session_picker(ctx).await?;
        return Ok(true);
    }
    if matches!(name, "model" | "m") && trimmed.is_empty() {
        ctx.state.apply_tui_event(TuiEvent::OpenModelPicker, width);
        return Ok(true);
    }
    if matches!(name, "resume" | "r") && trimmed.is_empty() {
        open_session_picker(ctx).await?;
        return Ok(true);
    }
    if matches!(name, "rewind" | "undo") && trimmed.is_empty() {
        let snap = ctx.ctrl.wired.handle.snapshot().await?;
        ctx.state
            .apply_tui_event(TuiEvent::OpenRewindPicker(snap.rewind_points), width);
        return Ok(true);
    }
    if matches!(name, "help" | "?") && trimmed.is_empty() {
        ctx.state.apply_tui_event(TuiEvent::OpenHelp, width);
        return Ok(true);
    }
    if name == "compact" {
        let focus = (!trimmed.is_empty()).then(|| trimmed.to_owned());
        ctx.ctrl.wired.handle.compact(focus).await?;
        ctx.state
            .apply_tui_event(TuiEvent::CompactionStarted, width);
        return Ok(true);
    }
    Ok(false)
}

async fn handle_slash_command(
    name: &str,
    args: &str,
    ctx: &mut BridgeCtx,
) -> Result<bool, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let trimmed = args.trim();
    if try_handle_tui_overlay_slash(name, trimmed, ctx).await? {
        return Ok(false);
    }

    let prev_gen = ctx.ctrl.session_generation;
    let prev_head = ctx.ctrl.wired.head_entry_id;
    let is_diff = name == "diff";
    let mut sink = TuiCommandSink::new(
        ctx.ctrl.cfg.catalog_entry.pricing,
        format!("/{name}"),
        is_diff,
    );
    let action_res = ctx.ctrl.execute_slash(name, args, &mut sink).await;
    let sink_actions = flush_sink_to_state(&mut sink, &mut ctx.state, &mut ctx.ctrl, width);

    match action_res {
        Ok(CommandAction::Exit) => return Ok(true),
        Ok(CommandAction::SubmitPrompt {
            prompt,
            label,
            temporary_mode,
            temporary_thinking,
            temporary_model,
        }) => {
            if !sink_actions.is_empty() && Box::pin(dispatch_actions(sink_actions, ctx)).await? {
                return Ok(true);
            }
            submit_user_prompt(
                &prompt,
                label.as_deref(),
                temporary_mode,
                temporary_thinking,
                temporary_model.as_deref(),
                ctx,
            )
            .await?;
        }
        Ok(_) => {
            if sync_state_after_slash_continue(
                name,
                trimmed,
                prev_gen,
                prev_head,
                sink_actions,
                ctx,
            )
            .await?
            {
                return Ok(true);
            }
        }
        Err(err) => {
            ctx.state.apply_tui_event(
                TuiEvent::Notice {
                    text: format!("command error: {err}"),
                    is_error: true,
                },
                width,
            );
            if !sink_actions.is_empty() && Box::pin(dispatch_actions(sink_actions, ctx)).await? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

async fn sync_state_after_slash_continue(
    name: &str,
    trimmed: &str,
    prev_gen: u64,
    prev_head: Option<EntryId>,
    sink_actions: Vec<TuiAction>,
    ctx: &mut BridgeCtx,
) -> Result<bool, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if ctx.ctrl.session_generation == prev_gen {
        if ctx.ctrl.wired.head_entry_id != prev_head {
            sync_transcript_from_branch(ctx).await?;
        }
        if name == "memory" && trimmed.eq_ignore_ascii_case("reload") {
            ctx.state.commands = collect_slash_items(&ctx.ctrl.registry);
            ctx.state.config.memory_count = ctx.ctrl.cfg.memory_files.len();
            ctx.state.config.builtin_command_count = ctx.ctrl.registry.builtin_command_count();
            ctx.state.config.custom_command_count = ctx.ctrl.registry.custom_command_count();
        } else if matches!(name, "model" | "m" | "models" | "config" | "logout") {
            tui_ops::refresh_all_ui_snapshots(ctx, None).await;
        } else if matches!(name, "doctor") {
            ctx.state.apply_tui_event(
                TuiEvent::ModelCatalogUpdated(collect_model_options_with_auth(&ctx.ctrl)),
                width,
            );
        }
        if let Ok(snap) = ctx.ctrl.wired.handle.snapshot().await {
            ctx.state.apply_tui_event(
                TuiEvent::SessionUpdated(build_session_info(&ctx.ctrl, &snap)),
                width,
            );
        }
        if !sink_actions.is_empty() && Box::pin(dispatch_actions(sink_actions, ctx)).await? {
            return Ok(true);
        }
    } else {
        sync_after_session_reset(ctx).await?;
    }
    Ok(false)
}

async fn submit_user_prompt(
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
        ctx.state.apply_tui_event(
            TuiEvent::Notice {
                text: format!(
                    "No API key configured for '{pid}'. Configure credentials in /login to start chatting."
                ),
                is_error: true,
            },
            width,
        );
        tui_ops::open_auth_overlay(ctx, Some(pid));
        return Ok(());
    }
    let prompt = if let Some(lbl) = label {
        ctx.state.apply_tui_event(
            TuiEvent::Notice {
                text: format!("running workflow '{lbl}'"),
                is_error: false,
            },
            width,
        );
        raw.to_owned()
    } else {
        let expanded = expand_at_mentions(raw, &ctx.ctrl.cfg.workspace_root);
        for warn in expanded.warnings {
            ctx.state.apply_tui_event(
                TuiEvent::Notice {
                    text: warn,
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
        expanded.final_prompt
    };

    ctx.restore_guard = TurnRestoreGuard {
        active: temporary_mode.is_some()
            || temporary_thinking.is_some()
            || temporary_model.is_some(),
        old_mode: temporary_mode.map(|_| ctx.ctrl.policy_mode),
        old_non_plan: ctx.ctrl.previous_non_plan_mode,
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

    ctx.ctrl.wired.handle.prompt(prompt).await?;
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

async fn switch_model_live(spec: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let mut sink = TuiCommandSink::new(ctx.ctrl.cfg.catalog_entry.pricing, "model", false);
    match ctx.ctrl.switch_model_interactive(spec, &mut sink).await {
        Ok(ready) => {
            if !ready {
                let _ = sink.write_notice(&format!(
                    "switched to '{}' without API key; run /login {} to configure credentials",
                    ctx.ctrl.cfg.model_id, ctx.ctrl.cfg.catalog_entry.provider_id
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

async fn switch_session_live(
    session_id: SessionId,
    fork_entry: Option<EntryId>,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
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
    let _ = flush_sink_to_state(&mut sink, &mut ctx.state, &mut ctx.ctrl, width);
    sync_after_session_reset(ctx).await
}

async fn fork_to_entry_live(entry_id: EntryId, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    ctx.ctrl.wired.handle.fork(entry_id).await?;
    Ok(())
}

async fn sync_transcript_from_branch(ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let entries = ctx.ctrl.wired.handle.active_branch().await?;
    let hydrated = hydrate_from_entries(&entries, ctx.ctrl.cfg.catalog_entry.pricing);
    ctx.state
        .apply_tui_event(TuiEvent::SyncTranscript(hydrated), width);
    Ok(())
}

pub(crate) async fn sync_after_session_reset(ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let snap = ctx.ctrl.wired.handle.snapshot().await?;
    let info = build_session_info(&ctx.ctrl, &snap);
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
        doctor_issue_count: info.doctor_issue_count,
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
    Ok(())
}

fn sync_ctrl_from_agent_event(ctrl: &mut SessionController, event: &AgentEvent) {
    if let AgentEvent::ContextCompacted { checkpoint_id, .. } = event {
        ctrl.wired.head_entry_id = Some(*checkpoint_id);
    } else if let AgentEvent::SessionForked { new_head_id, .. } = event {
        ctrl.wired.head_entry_id = Some(*new_head_id);
    } else if let AgentEvent::PolicyModeChanged { current, .. } = event {
        ctrl.policy_mode = *current;
        ctrl.cfg.policy_mode = *current;
        if *current != PolicyMode::Plan {
            ctrl.previous_non_plan_mode = Some(*current);
        }
    }
}

pub(crate) fn flush_sink_to_state(
    sink: &mut TuiCommandSink,
    state: &mut TuiState,
    ctrl: &mut SessionController,
    width: u16,
) -> Vec<TuiAction> {
    let (tui_evts, agent_evts) = sink.drain();
    let mut actions = Vec::new();
    for ae in agent_evts {
        sync_ctrl_from_agent_event(ctrl, &ae);
        actions.extend(state.apply_agent_event(ae, width));
    }
    for te in tui_evts {
        state.apply_tui_event(te, width);
    }
    actions
}

pub(crate) fn current_terminal_width(terminal: &InlineTerminal<CrosstermSurface<Stdout>>) -> u16 {
    terminal
        .surface()
        .size()
        .map_or(terminal.viewport_area().width, |s| s.width)
}

fn render_current_frame(
    terminal: &mut InlineTerminal<CrosstermSurface<Stdout>>,
    state: &mut TuiState,
) -> Result<(), CliError> {
    if state.is_alt_screen() {
        let theme = state.theme.clone();
        let transcript = &state.transcript;
        let viewer = &mut state.viewer;
        terminal
            .draw_fullscreen(|area, buf| viewer.render(area, buf, transcript, &theme))
            .map_err(map_tui_err)?;
        return Ok(());
    }

    let scrollback = state.take_pending_scrollback();
    let size = terminal.surface().size().map_err(map_tui_err)?;
    let desired_h = desired_viewport_height(state, size.width, size.height);
    terminal
        .sync_inline_frame(&scrollback, desired_h, |area, buf| {
            render_inline_viewport(state, area, size.height, buf)
        })
        .map_err(map_tui_err)?;
    Ok(())
}

fn build_tui_config(ctrl: &SessionController) -> TuiConfig {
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
        memory_count: ctrl.cfg.memory_files.len(),
        builtin_command_count: ctrl.registry.builtin_command_count(),
        custom_command_count: ctrl.registry.custom_command_count(),
    }
}

pub(crate) fn build_session_info(
    ctrl: &SessionController,
    snap: &SessionSnapshot,
) -> TuiSessionInfo {
    let pricing = ctrl.cfg.catalog_entry.pricing;
    let estimated_cost_usd = pricing.map(|p| p.estimate_cost_usd(snap.cumulative_usage));
    let (api_key_status, doctor_issue_count) =
        (format_api_key_status(&ctrl.cfg), count_doctor_issues(ctrl));
    TuiSessionInfo {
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
        cumulative_usage: snap.cumulative_usage,
        estimated_cost_usd,
        pricing,
        git_branch: current_git_branch(&ctrl.cfg.workspace_root),
        doctor_issue_count,
    }
}

pub(crate) fn collect_slash_items(registry: &SlashCommandRegistry) -> Vec<SlashCommandItem> {
    registry
        .all_commands()
        .into_iter()
        .map(|meta| SlashCommandItem {
            name: meta.name.clone(),
            aliases: meta.aliases.clone(),
            category: meta.category.title().to_owned(),
            arg_hint: meta.arg_hint.clone(),
            summary: meta.summary.clone(),
            completer: map_completer(meta.completer),
        })
        .collect()
}

const fn map_completer(kind: ArgCompleterKind) -> SlashCompleterKind {
    match kind {
        ArgCompleterKind::None => SlashCompleterKind::None,
        ArgCompleterKind::CommandName => SlashCompleterKind::CommandName,
        ArgCompleterKind::PolicyMode => SlashCompleterKind::PolicyMode,
        ArgCompleterKind::Effort => SlashCompleterKind::Effort,
        ArgCompleterKind::ModelId => SlashCompleterKind::ModelId,
        ArgCompleterKind::SessionId => SlashCompleterKind::SessionId,
        ArgCompleterKind::PlanArg => SlashCompleterKind::PlanArg,
        ArgCompleterKind::PermissionsAction => SlashCompleterKind::PermissionsAction,
        ArgCompleterKind::MemoryAction => SlashCompleterKind::MemoryAction,
        ArgCompleterKind::ReviewFlag => SlashCompleterKind::ReviewFlag,
        ArgCompleterKind::FilePath => SlashCompleterKind::FilePath,
        ArgCompleterKind::ProviderId => SlashCompleterKind::ProviderId,
        ArgCompleterKind::ModelsAction => SlashCompleterKind::ModelsAction,
        ArgCompleterKind::ConfigAction => SlashCompleterKind::ConfigAction,
        ArgCompleterKind::DoctorAction => SlashCompleterKind::DoctorAction,
        ArgCompleterKind::SessionsAction => SlashCompleterKind::SessionsAction,
    }
}

fn emit_initial_setup_card(ctrl: &SessionController, state: &mut TuiState, width: u16) {
    if ctrl.provider_ready && ctrl.startup_issues.is_empty() {
        return;
    }
    let mut items = Vec::new();
    if !ctrl.provider_ready {
        items.push((
            "auth".to_owned(),
            format!(
                "No API key for '{}' ({}) — configure with /login",
                ctrl.cfg.catalog_entry.provider_id, ctrl.cfg.model_id
            ),
        ));
    }
    for issue in ctrl.startup_issues.iter().take(3) {
        match issue {
            StartupIssue::InvalidGlobalConfig { path, .. } => items.push((
                "config".to_owned(),
                format!("Invalid {} — inspect or fix in /doctor", path.display()),
            )),
            StartupIssue::InvalidAuthFile { path, .. } => items.push((
                "auth.json".to_owned(),
                format!("Corrupted {} — rebuild in /doctor", path.display()),
            )),
            StartupIssue::CorruptedCatalogCache { .. } => items.push((
                "cache".to_owned(),
                "Corrupted models.dev cache — remove or sync in /doctor".to_owned(),
            )),
        }
    }
    state.apply_tui_event(
        TuiEvent::ShowSetupCard {
            title: "Setup & Diagnostics".to_owned(),
            items,
            hint: "Run /login to save API keys, /settings to edit config, or /doctor to repair."
                .to_owned(),
        },
        width,
    );
}

#[cfg(test)]
fn collect_model_options(catalog: &ModelCatalog) -> Vec<medal_tui::ModelOption> {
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

fn to_attachment_summaries(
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

fn load_history_lines(path: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|line| *line != "#V2" && !line.trim().is_empty())
        .map(unescape_history_line)
        .collect()
}

fn history_parent_dir(path: &Path) -> &Path {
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

fn map_tui_err(err: medal_tui::TuiError) -> CliError {
    match err {
        medal_tui::TuiError::Io(io_err) => CliError::Io(io_err),
        medal_tui::TuiError::Terminal(msg) => CliError::Config(msg),
    }
}

#[cfg(test)]
mod tests {
    use medal_core::{ContextBreakdown, HeuristicTokenEstimator};
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn tui_command_sink_collects_notices_diffs_and_context_breakdowns() {
        let mut sink = TuiCommandSink::new(None, "/diff", true);
        sink.write_notice("working tree clean").unwrap();
        sink.write_plain("+++ a/src/lib.rs\n@@ -1 +1 @@\n+ok")
            .unwrap();
        sink.render_context_breakdown(&ContextBreakdown {
            context_window: 200_000,
            checkpoint_id: None,
            effective_input_limit: 191_808,
            compaction_trigger_tokens: 153_446,
            system_prompt_tokens: 500,
            tools_tokens: 1_000,
            compaction_summary_tokens: 0,
            messages_tokens: 2_000,
            total_estimated_tokens: 3_500,
            utilization_percent: 2,
            active_entry_count: 4,
            active_message_count: 2,
            total_dag_entries: 4,
            needs_compaction: false,
        })
        .unwrap();

        let (evts, _) = sink.drain();
        assert_eq!(evts.len(), 3);
        assert!(matches!(
            evts[0],
            TuiEvent::Notice {
                is_error: false,
                ..
            }
        ));
        assert!(matches!(
            evts[1],
            TuiEvent::CommandReport { is_diff: true, .. }
        ));
        assert!(matches!(evts[2], TuiEvent::ContextBreakdown(_)));
        let _ = HeuristicTokenEstimator;
    }

    #[test]
    fn history_round_trip_supports_multiline_and_v2_header() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("history.txt");
        let entries = vec![
            "first line".to_owned(),
            "line a\nline b".to_owned(),
            r#"printf("hi\n"); C:\Users\test\new"#.to_owned(),
            "trailing\\".to_owned(),
        ];
        save_history_lines(&path, &entries).unwrap();
        let loaded = load_history_lines(&path);
        assert_eq!(loaded, entries);
    }

    #[cfg(unix)]
    #[test]
    fn history_replaces_existing_file_privately() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let path = dir.path().join("history.txt");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let old = dir.path().join("old");
        std::fs::hard_link(&path, &old).unwrap();
        save_history_lines(&path, &["private".to_owned()]).unwrap();
        assert_eq!(std::fs::read_to_string(old).unwrap(), "old");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(load_history_lines(&path), ["private"]);
        assert_eq!(
            history_parent_dir(Path::new("bare_history.txt")),
            Path::new(".")
        );
        assert_eq!(
            history_parent_dir(Path::new("sub/bare_history.txt")),
            Path::new("sub")
        );
    }

    #[test]
    fn registry_and_catalog_map_cleanly_for_tui_popups() {
        let reg = SlashCommandRegistry::build(Vec::new());
        let items = collect_slash_items(&reg);
        assert!(items.iter().any(|c| c.name == "model"));
        assert!(items.iter().any(|c| c.name == "rewind"));

        let catalog = ModelCatalog::builtin();
        let models = collect_model_options(&catalog);
        assert!(models.iter().any(|m| m.model_id == "claude-sonnet-5-6"));
    }
}
