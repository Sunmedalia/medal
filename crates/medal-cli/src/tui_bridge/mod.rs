//! 富终端 TUI 组合根桥接层：连接 [`medal_tui`] 纯状态机与 [`SessionController`] 运行时。

mod actions;
mod session_ops;
mod slash;

#[cfg(test)]
mod tests;

use std::io::{self, BufWriter, Stdout};
use std::time::{Duration, Instant};

use crossterm::event::{Event as CrosstermEvent, EventStream, KeyEventKind, MouseEventKind};
use futures::{FutureExt, StreamExt};
use medal_core::ThinkingConfig;
use medal_protocol::{AgentEvent, PolicyMode};
use medal_provider::{ModelCatalog, ModelPricing};
use medal_tui::{
    CrosstermSurface, InlineTerminal, LiveTurnView, ScreenMode, TerminalGuard, TuiAction, TuiEvent,
    TuiState, desired_viewport_height, hydrate_from_entries, render_fullscreen_workspace,
    render_inline_viewport, spawn_workspace_indexer,
};
use tokio::sync::mpsc;

use crate::auth::AuthStore;
use crate::commands::builtin::current_git_branch;
use crate::config::{FileConfig, ResolvedConfig};
use crate::controller::SessionController;
use crate::doctor::StartupIssue;
use crate::error::CliError;
use crate::render::CommandSink;
use crate::tui_ops::{
    self, BackgroundResult, collect_model_options_with_auth, collect_provider_ids,
};
use crate::wiring::WiredSession;

pub(crate) use actions::apply_screen_actions;
use actions::dispatch_actions;
pub(crate) use session_ops::{
    build_session_info, flush_sink_to_state, open_session_picker, save_history_lines,
};
use session_ops::{
    build_tui_config, emit_initial_setup_card, load_history_lines, sync_ctrl_from_agent_event,
    sync_transcript_from_branch,
};
pub(crate) use slash::collect_slash_items;

const STDOUT_BUF_CAPACITY: usize = 64 * 1024;
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const MAX_AGENT_EVENT_BATCH: usize = 128;
const MAX_MOUSE_COALESCE: usize = 64;

pub(crate) type TuiTerminal = InlineTerminal<CrosstermSurface<BufWriter<Stdout>>>;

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
pub(super) struct TurnRestoreGuard {
    pub(super) active: bool,
    pub(super) old_mode: Option<PolicyMode>,
    pub(super) old_non_plan: Option<PolicyMode>,
    pub(super) old_thinking: Option<ThinkingConfig>,
    pub(super) old_cfg: Option<ResolvedConfig>,
    pub(super) switched_model: bool,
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
    pub(crate) terminal: TuiTerminal,
    pub(crate) state: TuiState,
    restore_guard: TurnRestoreGuard,
    history_path: std::path::PathBuf,
    pub(crate) bg_tx: mpsc::Sender<BackgroundResult>,
    pub(crate) probe_id: u64,
    pub(crate) catalog_syncing: bool,
    pub(crate) sandbox_installing: bool,
    pub(crate) gateway_refresh_pending: bool,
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
    let stdout = BufWriter::with_capacity(STDOUT_BUF_CAPACITY, io::stdout());
    let terminal = InlineTerminal::new(CrosstermSurface::new(stdout)).map_err(map_tui_err)?;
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
    if !snap.todos.is_empty() {
        state.apply_tui_event(TuiEvent::TodosUpdated(snap.todos.clone()), init_w);
    }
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
        probe_id: 0,
        catalog_syncing: false,
        sandbox_installing: false,
        gateway_refresh_pending: false,
    });

    let loop_res: Result<(), CliError> = async {
        if let Some(first) = initial_prompt
            && !first.trim().is_empty()
        {
            dispatch_actions(vec![TuiAction::SubmitPrompt(first)], &mut ctx).await?;
        }

        if ctx.state.is_fullscreen() {
            ctx.terminal.enter_alt_screen().map_err(map_tui_err)?;
            if ctx.state.mouse_scroll_enabled {
                ctx.terminal.set_mouse_capture(true).map_err(map_tui_err)?;
            }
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
    ctx.ctrl.wired.shutdown().await;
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

#[derive(Debug)]
struct FramePacer {
    dirty: bool,
    last_render: Instant,
    last_clock: Instant,
}

impl FramePacer {
    fn new(now: Instant) -> Self {
        Self {
            dirty: false,
            last_render: now,
            last_clock: now,
        }
    }

    fn sync_clock(&mut self, state: &mut TuiState, now: Instant) -> bool {
        let delta_ms = u64::try_from(now.saturating_duration_since(self.last_clock).as_millis())
            .unwrap_or(u64::MAX);
        if delta_ms == 0 {
            return false;
        }
        // 仅按已消费的整毫秒推进基准时间，保留亚毫秒余数，避免高频流式事件造成墙钟漂移与跳帧
        self.last_clock = self
            .last_clock
            .checked_add(Duration::from_millis(delta_ms))
            .unwrap_or(now);
        state.advance_clock(delta_ms)
    }

    fn should_render_now(&self, immediate: bool, now: Instant) -> bool {
        immediate || now.saturating_duration_since(self.last_render) >= FRAME_INTERVAL
    }

    fn mark_rendered(&mut self, now: Instant) {
        self.dirty = false;
        self.last_render = now;
    }

    fn next_deadline(&self) -> tokio::time::Instant {
        tokio::time::Instant::from_std(self.last_render + FRAME_INTERVAL)
    }
}

const fn is_streamable_agent_event(event: &AgentEvent) -> bool {
    matches!(
        event,
        AgentEvent::ModelTextDelta { .. }
            | AgentEvent::ModelThinkingDelta { .. }
            | AgentEvent::ModelToolCallDelta { .. }
            | AgentEvent::ToolProgress { .. }
    )
}

async fn handle_crossterm_burst(
    first: CrosstermEvent,
    event_stream: &mut EventStream,
    ctx: &mut BridgeCtx,
) -> Result<(bool, bool), CliError> {
    let is_wheel = matches!(
        first,
        CrosstermEvent::Mouse(m)
            if matches!(m.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)
    );
    let (should_quit, mut drew) = handle_crossterm_event(first, ctx).await?;
    if should_quit || !is_wheel {
        return Ok((should_quit, drew));
    }
    // 合并同一时刻堆积的滚轮惯性事件，彻底消除触控板快速滚动卡顿
    for _ in 0..MAX_MOUSE_COALESCE {
        let extra = match event_stream.next().now_or_never() {
            Some(Some(Ok(evt))) => evt,
            Some(Some(Err(err))) => return Err(CliError::Io(err)),
            Some(None) => return Ok((true, drew)),
            None => break,
        };
        let still_wheel = matches!(
            extra,
            CrosstermEvent::Mouse(m)
                if matches!(m.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)
        );
        let (quit2, drew2) = handle_crossterm_event(extra, ctx).await?;
        drew |= drew2;
        if quit2 {
            return Ok((true, drew));
        }
        if !still_wheel {
            break;
        }
    }
    Ok((false, drew))
}

async fn handle_agent_batch(
    first: AgentEvent,
    ctx: &mut BridgeCtx,
) -> Result<(bool, bool), CliError> {
    let mut immediate = !is_streamable_agent_event(&first);
    if handle_agent_event(first, ctx).await? {
        return Ok((true, true));
    }
    // 非阻塞合批排空已就绪的流式事件，把单帧重绘控制在 60fps 预算内
    for _ in 1..MAX_AGENT_EVENT_BATCH {
        let Ok(next_evt) = ctx.ctrl.wired.events.try_recv() else {
            break;
        };
        if !is_streamable_agent_event(&next_evt) {
            immediate = true;
        }
        if handle_agent_event(next_evt, ctx).await? {
            return Ok((true, true));
        }
    }
    Ok((false, immediate))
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

    let mut pacer = FramePacer::new(Instant::now());
    let mut frame_timer = Box::pin(tokio::time::sleep(FRAME_INTERVAL));

    loop {
        let animate = ctx.state.needs_animation_tick();
        let has_pending_frame = pacer.dirty;
        let mut needs_redraw = false;
        let mut immediate_redraw = false;
        let mut clock_stepped = false;

        tokio::select! {
            biased;
            maybe_ct = event_stream.next() => {
                clock_stepped |= pacer.sync_clock(&mut ctx.state, Instant::now());
                match maybe_ct {
                    Some(Ok(ct_evt)) => {
                        let (quit, drew) = handle_crossterm_burst(ct_evt, &mut event_stream, ctx).await?;
                        if quit {
                            break;
                        }
                        needs_redraw |= drew;
                        immediate_redraw |= drew;
                    }
                    Some(Err(err)) => return Err(CliError::Io(err)),
                    None => break,
                }
            }
            maybe_agent = ctx.ctrl.wired.events.recv() => {
                clock_stepped |= pacer.sync_clock(&mut ctx.state, Instant::now());
                let Some(first_evt) = maybe_agent else {
                    break;
                };
                let (quit, immediate) = handle_agent_batch(first_evt, ctx).await?;
                if quit {
                    break;
                }
                needs_redraw = true;
                immediate_redraw |= immediate;
            }
            maybe_files = file_rx.recv(), if file_rx_open => {
                clock_stepped |= pacer.sync_clock(&mut ctx.state, Instant::now());
                if let Some(files) = maybe_files {
                    let w = current_terminal_width(&ctx.terminal);
                    ctx.state.apply_tui_event(TuiEvent::FileIndexReady(files), w);
                    needs_redraw = true;
                    immediate_redraw = true;
                } else {
                    file_rx_open = false;
                }
            }
            maybe_bg = bg_rx.recv(), if bg_rx_open => {
                clock_stepped |= pacer.sync_clock(&mut ctx.state, Instant::now());
                if let Some(res) = maybe_bg {
                    tui_ops::handle_background_result(res, ctx).await;
                    needs_redraw = true;
                    immediate_redraw = true;
                } else {
                    bg_rx_open = false;
                }
            }
            () = &mut frame_timer, if has_pending_frame => {
                clock_stepped |= pacer.sync_clock(&mut ctx.state, Instant::now());
                needs_redraw = true;
                immediate_redraw = true;
            }
            _ = ticker.tick(), if animate => {
                clock_stepped |= pacer.sync_clock(&mut ctx.state, Instant::now());
                if pacer.dirty {
                    needs_redraw = true;
                    immediate_redraw = true;
                }
            }
        }

        if clock_stepped && (animate || ctx.state.needs_animation_tick()) {
            needs_redraw = true;
            immediate_redraw = true;
        }

        if needs_redraw || pacer.dirty {
            let now = Instant::now();
            if pacer.should_render_now(immediate_redraw, now) {
                render_current_frame(&mut ctx.terminal, &mut ctx.state)?;
                pacer.mark_rendered(Instant::now());
            } else if !pacer.dirty {
                pacer.dirty = true;
                frame_timer.as_mut().reset(pacer.next_deadline());
            }
        }
    }

    Ok(())
}

async fn handle_crossterm_event(
    event: CrosstermEvent,
    ctx: &mut BridgeCtx,
) -> Result<(bool, bool), CliError> {
    let size = if matches!(event, CrosstermEvent::Resize(_, _)) {
        ctx.terminal.refresh_size().map_err(map_tui_err)?
    } else {
        ctx.terminal.screen_size()
    };
    match event {
        CrosstermEvent::Key(key) if key.kind != KeyEventKind::Release => {
            let actions = ctx.state.handle_key(key, size.width, size.height);
            let quit = dispatch_actions(actions, ctx).await?;
            Ok((quit, true))
        }
        CrosstermEvent::Mouse(mouse) => {
            let (changed, actions) =
                ctx.state
                    .handle_mouse_with_actions(mouse, size.width, size.height);
            let quit = dispatch_actions(actions, ctx).await?;
            Ok((quit, changed))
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
            | AgentEvent::ContextPruned { .. }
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

    // 在下一条排队消息开始之前应用本轮期间收到的模型元数据。
    if ctx.gateway_refresh_pending && !ctx.state.is_busy() && !ctx.state.compacting {
        tui_ops::refresh_catalog_ui(ctx).await;
    }

    if should_refresh_snap {
        if !(ctx.state.is_busy() || ctx.state.compacting)
            && let Ok(snap) = ctx.ctrl.wired.handle.snapshot().await
        {
            ctx.state
                .apply_tui_event(TuiEvent::TodosUpdated(snap.todos.clone()), width);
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

pub(crate) fn current_terminal_width(terminal: &TuiTerminal) -> u16 {
    terminal.screen_size().width.max(1)
}

fn render_current_frame(terminal: &mut TuiTerminal, state: &mut TuiState) -> Result<(), CliError> {
    match state.screen_mode {
        ScreenMode::Fullscreen => {
            terminal
                .draw_fullscreen(|area, buf| render_fullscreen_workspace(state, area, buf))
                .map_err(map_tui_err)?;
            return Ok(());
        }
        ScreenMode::FullscreenTranscript => {
            let is_busy = state.is_busy();
            let elapsed_ms = state.elapsed_ms;
            let tick_count = state.tick_count;
            let md_opts = state.md_opts();
            let live = LiveTurnView {
                is_busy,
                elapsed_ms,
                tick_count,
                turn: &state.turn,
            };
            let theme = &state.theme;
            let transcript = &state.transcript;
            let viewer = &mut state.viewer;
            terminal
                .draw_fullscreen(|area, buf| {
                    viewer.render_live(area, buf, transcript, Some(live), theme, md_opts)
                })
                .map_err(map_tui_err)?;
            return Ok(());
        }
        ScreenMode::Inline => {}
    }

    let scrollback = state.take_pending_scrollback();
    let size = terminal.screen_size();
    let desired_h = desired_viewport_height(state, size.width, size.height);
    terminal
        .sync_inline_frame(&scrollback, desired_h, |area, buf| {
            render_inline_viewport(state, area, size.height, buf)
        })
        .map_err(map_tui_err)?;
    Ok(())
}

pub(crate) use session_ops::map_tui_err;
