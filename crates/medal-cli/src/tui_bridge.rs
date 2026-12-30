//! 富终端 TUI 组合根桥接层：连接 [`medal_tui`] 纯状态机与 [`SessionController`] 运行时。

use std::io::{self, BufWriter, Stdout, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event as CrosstermEvent, EventStream, KeyEventKind, MouseButton, MouseEventKind,
};
use futures::StreamExt;
use medal_core::{SessionSnapshot, SessionStore, ThinkingConfig, ThinkingMode};
use medal_protocol::{AgentEvent, ApprovalDecision, EntryId, PolicyMode, SessionId};
use medal_provider::{ModelCatalog, ModelPricing};
use medal_store::JsonlSessionStore;
use medal_tui::{
    BannerInfo, CrosstermSurface, InlineTerminal, QuickSelectItem, QuickSelectOverlayState,
    ScreenMode, SessionOption, SlashCommandItem, SlashCompleterKind, StatusBarConfig,
    StatusBarPreset, TerminalGuard, TuiAction, TuiConfig, TuiEvent, TuiSessionInfo, TuiState,
    desired_viewport_height, hydrate_from_entries, render_fullscreen_workspace,
    render_inline_viewport, spawn_workspace_indexer,
};
use tokio::sync::mpsc;

const STDOUT_BUF_CAPACITY: usize = 64 * 1024;
const FRAME_INTERVAL: Duration = Duration::from_millis(16);
const MAX_AGENT_EVENT_BATCH: usize = 128;
const MAX_MOUSE_COALESCE: usize = 64;

pub(crate) type TuiTerminal = InlineTerminal<CrosstermSurface<BufWriter<Stdout>>>;

use crate::auth::AuthStore;
use crate::commands::builtin::current_git_branch_async;
use crate::commands::{ArgCompleterKind, CommandAction, SlashCommandRegistry};
use crate::config::{FileConfig, ResolvedConfig, parse_policy_mode, parse_thinking_spec};
use crate::controller::SessionController;
use crate::doctor::StartupIssue;
use crate::error::CliError;
use crate::input::{expand_at_mentions, run_local_shell, run_local_shell_captured};
use crate::render::{CommandSink, format_policy_mode};
use crate::tui_ops::{
    self, BackgroundResult, collect_model_options_with_auth, collect_provider_ids,
    format_api_key_status,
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
    pub(crate) terminal: TuiTerminal,
    pub(crate) event_stream: Option<EventStream>,
    pub(crate) state: TuiState,
    restore_guard: TurnRestoreGuard,
    history_path: std::path::PathBuf,
    pub(crate) bg_tx: mpsc::Sender<BackgroundResult>,
    pub(crate) probe_id: u64,
    pub(crate) catalog_syncing: bool,
    pub(crate) sandbox_installing: bool,
    pub(crate) gateway_refresh_pending: bool,
    pub(crate) discovery_inflight:
        std::collections::HashMap<String, ((u64, u64), String, medal_provider::WireProtocol)>,
    pub(crate) clipboard_tx: Option<mpsc::Sender<String>>,
}

async fn build_initial_tui_state(
    ctrl: &SessionController,
    init_w: u16,
    history_path: &std::path::Path,
) -> Result<TuiState, CliError> {
    let snap = ctrl.wired.handle.snapshot().await?;
    let mut state = TuiState::new(
        build_tui_config(ctrl),
        build_session_info(ctrl, &snap).await,
        collect_slash_items(&ctrl.registry),
        collect_model_options_with_auth(ctrl),
        init_w,
    );
    state.show_live_thinking = ctrl.cfg.show_live_thinking;
    state.set_theme_config(&ctrl.cfg.tui_theme);
    state.apply_tui_event(
        TuiEvent::ProviderListUpdated(collect_provider_ids(ctrl)),
        init_w,
    );
    if !snap.todos.is_empty() {
        state.apply_tui_event(TuiEvent::TodosUpdated(snap.todos.clone()), init_w);
    }
    emit_initial_setup_card(ctrl, &mut state, init_w);
    if !ctrl.cfg.ephemeral {
        state.composer.set_history(load_history_lines(history_path));
    }
    if ctrl.wired.head_entry_id.is_some() {
        let entries = ctrl.wired.handle.active_branch().await?;
        let hydrated = hydrate_from_entries(&entries, ctrl.cfg.catalog_entry.pricing);
        state.apply_tui_event(TuiEvent::HydrateHistory(hydrated), init_w);
    }
    Ok(state)
}

impl BridgeCtx {
    /// 先销毁活跃 `EventStream` 再挂起终端运行外部子进程（`$EDITOR` / `!shell`），
    /// 返回后再重建 `EventStream`，彻底消除后台 stdin 读取线程竞态。
    async fn suspend_for_external<F, Fut, T>(&mut self, f: F) -> Result<T, CliError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let had_stream = self.event_stream.take().is_some();
        let res = self
            .terminal
            .suspend_for_external(f)
            .await
            .map_err(map_tui_err);
        if had_stream {
            self.event_stream = Some(EventStream::new());
        }
        res
    }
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
    let init_w = current_terminal_width(&terminal);
    let history_path = ctrl.cfg.medal_home.join("history.txt");
    let state = build_initial_tui_state(&ctrl, init_w, &history_path).await?;

    let (file_tx, mut file_rx) = mpsc::channel(4);
    spawn_workspace_indexer(ctrl.cfg.workspace_root.clone(), file_tx);
    let (bg_tx, mut bg_rx) = mpsc::channel(8);
    let (clipboard_tx, clipboard_handle) = spawn_os_clipboard_worker();

    let mut ctx = Box::new(BridgeCtx {
        ctrl,
        terminal,
        event_stream: None,
        state,
        restore_guard: TurnRestoreGuard::default(),
        history_path,
        bg_tx,
        probe_id: 0,
        catalog_syncing: false,
        sandbox_installing: false,
        gateway_refresh_pending: false,
        discovery_inflight: std::collections::HashMap::new(),
        clipboard_tx: Some(clipboard_tx),
    });
    tui_ops::spawn_saved_provider_discoveries(&mut ctx);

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
    drop(ctx.clipboard_tx.take());
    let _ = tokio::time::timeout(Duration::from_millis(500), clipboard_handle).await;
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

fn spawn_os_clipboard_worker() -> (mpsc::Sender<String>, tokio::task::JoinHandle<()>) {
    let (clipboard_tx, mut clipboard_rx) = mpsc::channel::<String>(16);
    let handle = tokio::spawn(async move {
        while let Some(mut text) = clipboard_rx.recv().await {
            while let Ok(newer) = clipboard_rx.try_recv() {
                text = newer;
            }
            copy_to_os_clipboard(&text).await;
        }
    });
    (clipboard_tx, handle)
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MouseBurstKind {
    Moved,
    Scroll,
    LeftDrag,
    Other,
}

fn classify_mouse_burst(evt: &CrosstermEvent) -> MouseBurstKind {
    let CrosstermEvent::Mouse(m) = evt else {
        return MouseBurstKind::Other;
    };
    match m.kind {
        MouseEventKind::Moved => MouseBurstKind::Moved,
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => MouseBurstKind::Scroll,
        MouseEventKind::Drag(MouseButton::Left) => MouseBurstKind::LeftDrag,
        _ => MouseBurstKind::Other,
    }
}

fn pull_ready_crossterm_event() -> Result<Option<CrosstermEvent>, CliError> {
    // 仅在事件已就绪时同步排空堆积事件，避免调用 EventStream::next().now_or_never()
    // 残留后台未完成的 stdin 读取线程。
    match crossterm::event::poll(Duration::ZERO) {
        Ok(true) => crossterm::event::read().map(Some).map_err(CliError::Io),
        Ok(false) => Ok(None),
        Err(err) => Err(CliError::Io(err)),
    }
}

async fn handle_scroll_burst(
    first: CrosstermEvent,
    ctx: &mut BridgeCtx,
) -> Result<(bool, bool, bool), CliError> {
    let (quit, mut drew) = handle_crossterm_event(first, ctx).await?;
    if quit {
        return Ok((true, drew, false));
    }
    let mut immediate = false;
    for _ in 0..MAX_MOUSE_COALESCE {
        let Some(extra) = pull_ready_crossterm_event()? else {
            break;
        };
        let kind = classify_mouse_burst(&extra);
        if kind == MouseBurstKind::Moved {
            continue;
        }
        if kind == MouseBurstKind::Scroll {
            let (q, d) = handle_crossterm_event(extra, ctx).await?;
            drew |= d;
            if q {
                return Ok((true, drew, immediate));
            }
            continue;
        }
        let (q, d) = handle_crossterm_event(extra, ctx).await?;
        drew |= d;
        immediate |= d;
        return Ok((q, drew, immediate));
    }
    Ok((false, drew, immediate))
}

async fn handle_left_drag_burst(
    first: CrosstermEvent,
    ctx: &mut BridgeCtx,
) -> Result<(bool, bool, bool), CliError> {
    let mut latest_drag = first;
    let mut trailing: Option<CrosstermEvent> = None;
    for _ in 0..MAX_MOUSE_COALESCE {
        let Some(extra) = pull_ready_crossterm_event()? else {
            break;
        };
        match classify_mouse_burst(&extra) {
            MouseBurstKind::Moved => {}
            MouseBurstKind::LeftDrag => latest_drag = extra,
            MouseBurstKind::Scroll | MouseBurstKind::Other => {
                trailing = Some(extra);
                break;
            }
        }
    }
    let (mut quit, mut drew) = handle_crossterm_event(latest_drag, ctx).await?;
    let mut immediate = false;
    if !quit && let Some(next_evt) = trailing {
        let (q, d) = handle_crossterm_event(next_evt, ctx).await?;
        quit |= q;
        drew |= d;
        immediate |= d;
    }
    Ok((quit, drew, immediate))
}

async fn handle_crossterm_burst(
    mut first: CrosstermEvent,
    ctx: &mut BridgeCtx,
) -> Result<(bool, bool, bool), CliError> {
    if classify_mouse_burst(&first) == MouseBurstKind::Moved {
        let mut found = None;
        for _ in 0..MAX_MOUSE_COALESCE {
            match pull_ready_crossterm_event()? {
                Some(evt) if classify_mouse_burst(&evt) == MouseBurstKind::Moved => {}
                Some(evt) => {
                    found = Some(evt);
                    break;
                }
                None => break,
            }
        }
        let Some(next) = found else {
            return Ok((false, false, false));
        };
        first = next;
    }
    match classify_mouse_burst(&first) {
        MouseBurstKind::Moved => Ok((false, false, false)),
        MouseBurstKind::Scroll => handle_scroll_burst(first, ctx).await,
        MouseBurstKind::LeftDrag => handle_left_drag_burst(first, ctx).await,
        MouseBurstKind::Other => {
            let (quit, drew) = handle_crossterm_event(first, ctx).await?;
            Ok((quit, drew, drew))
        }
    }
}

async fn handle_agent_batch(
    first: AgentEvent,
    ctx: &mut BridgeCtx,
) -> Result<(bool, bool), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let mut batch = Vec::with_capacity(16);
    batch.push(first);
    // 非阻塞合批排空已就绪的流式事件，把单帧重绘控制在 60fps 预算内
    for _ in 1..MAX_AGENT_EVENT_BATCH {
        let Ok(next_evt) = ctx.ctrl.wired.events.try_recv() else {
            break;
        };
        batch.push(next_evt);
    }

    let mut immediate = false;
    let mut should_refresh_snap = false;
    let mut is_forked = false;
    let mut is_fatal_turn_end = false;
    let mut should_sync_bg_jobs = false;

    for evt in &batch {
        if !is_streamable_agent_event(evt) {
            immediate = true;
        }
        if matches!(
            evt,
            AgentEvent::TurnCompleted { .. }
                | AgentEvent::ContextCompacted { .. }
                | AgentEvent::ContextPruned { .. }
                | AgentEvent::SessionForked { .. }
                | AgentEvent::PolicyModeChanged { .. }
                | AgentEvent::ThinkingChanged { .. }
                | AgentEvent::ModelChanged { .. }
        ) {
            should_refresh_snap = true;
        }
        if matches!(evt, AgentEvent::SessionForked { .. }) {
            is_forked = true;
        }
        if matches!(
            evt,
            AgentEvent::TurnCompleted { .. }
                | AgentEvent::Error {
                    recoverable: false,
                    ..
                }
        ) {
            is_fatal_turn_end = true;
        }
        if matches!(
            evt,
            AgentEvent::ToolFinished { .. }
                | AgentEvent::TurnCompleted { .. }
                | AgentEvent::Error {
                    recoverable: false,
                    ..
                }
        ) {
            should_sync_bg_jobs = true;
        }
        sync_ctrl_from_agent_event(&mut ctx.ctrl, evt);
    }

    // 使用批处理接口，确保本批所有增量仅在批末单次刷新流式 Markdown。
    let actions = ctx.state.apply_agent_batch(batch, width);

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
            let info = build_session_info(&ctx.ctrl, &snap).await;
            ctx.state
                .apply_tui_event(TuiEvent::SessionUpdated(info), width);
        } else {
            let branch = current_git_branch_async(ctx.ctrl.cfg.workspace_root.clone()).await;
            ctx.state
                .apply_tui_event(TuiEvent::GitBranchUpdated(branch), width);
        }
    }

    if should_sync_bg_jobs {
        sync_background_jobs_status(ctx).await;
    }

    let quit = dispatch_actions(actions, ctx).await?;
    Ok((quit, immediate || quit))
}

enum LoopWake {
    Crossterm(Option<io::Result<CrosstermEvent>>),
    Agent(Option<AgentEvent>),
    Files(Option<Vec<String>>),
    Bg(Option<BackgroundResult>),
    FrameTimer,
    Tick,
    BgJobsTick,
}

#[allow(clippy::too_many_lines)]
async fn run_event_loop(
    ctx: &mut BridgeCtx,
    file_rx: &mut mpsc::Receiver<Vec<String>>,
    bg_rx: &mut mpsc::Receiver<BackgroundResult>,
) -> Result<(), CliError> {
    ctx.event_stream = Some(EventStream::new());
    let mut ticker = tokio::time::interval(Duration::from_millis(80));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut bg_jobs_ticker = tokio::time::interval(Duration::from_secs(1));
    bg_jobs_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut file_rx_open = true;
    let mut bg_rx_open = true;

    let mut pacer = FramePacer::new(Instant::now());
    let mut frame_timer = Box::pin(tokio::time::sleep(FRAME_INTERVAL));

    loop {
        let animate = ctx.state.needs_animation_tick();
        let has_pending_frame = pacer.dirty;
        let poll_bg_jobs = ctx.state.bg_job_count > 0;
        let mut needs_redraw = false;
        let mut immediate_redraw = false;
        let mut clock_stepped = false;

        let wake = {
            let es = &mut ctx.event_stream;
            let agent_rx = &mut ctx.ctrl.wired.events;
            tokio::select! {
                biased;
                maybe_ct = async {
                    match es.as_mut() {
                        Some(stream) => stream.next().await,
                        None => std::future::pending().await,
                    }
                } => LoopWake::Crossterm(maybe_ct),
                maybe_agent = agent_rx.recv() => LoopWake::Agent(maybe_agent),
                maybe_files = file_rx.recv(), if file_rx_open => LoopWake::Files(maybe_files),
                maybe_bg = bg_rx.recv(), if bg_rx_open => LoopWake::Bg(maybe_bg),
                () = &mut frame_timer, if has_pending_frame => LoopWake::FrameTimer,
                _ = ticker.tick(), if animate => LoopWake::Tick,
                _ = bg_jobs_ticker.tick(), if poll_bg_jobs => LoopWake::BgJobsTick,
            }
        };

        match wake {
            LoopWake::Crossterm(maybe_ct) => {
                clock_stepped |= pacer.sync_clock(&mut ctx.state, Instant::now());
                match maybe_ct {
                    Some(Ok(ct_evt)) => {
                        let (quit, drew, immediate) = handle_crossterm_burst(ct_evt, ctx).await?;
                        if quit {
                            break;
                        }
                        needs_redraw |= drew;
                        immediate_redraw |= immediate;
                    }
                    Some(Err(err)) => {
                        ctx.event_stream = None;
                        return Err(CliError::Io(err));
                    }
                    None => break,
                }
            }
            LoopWake::Agent(maybe_agent) => {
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
            LoopWake::Files(maybe_files) => {
                clock_stepped |= pacer.sync_clock(&mut ctx.state, Instant::now());
                if let Some(files) = maybe_files {
                    let w = current_terminal_width(&ctx.terminal);
                    ctx.state
                        .apply_tui_event(TuiEvent::FileIndexReady(files), w);
                    needs_redraw = true;
                    immediate_redraw = true;
                } else {
                    file_rx_open = false;
                }
            }
            LoopWake::Bg(maybe_bg) => {
                clock_stepped |= pacer.sync_clock(&mut ctx.state, Instant::now());
                if let Some(res) = maybe_bg {
                    tui_ops::handle_background_result(res, ctx).await;
                    needs_redraw = true;
                    immediate_redraw = true;
                } else {
                    bg_rx_open = false;
                }
            }
            LoopWake::FrameTimer => {
                clock_stepped |= pacer.sync_clock(&mut ctx.state, Instant::now());
                needs_redraw = true;
                immediate_redraw = true;
            }
            LoopWake::Tick => {
                clock_stepped |= pacer.sync_clock(&mut ctx.state, Instant::now());
                if pacer.dirty {
                    needs_redraw = true;
                    immediate_redraw = true;
                }
            }
            LoopWake::BgJobsTick => {
                if sync_background_jobs_status(ctx).await {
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

    ctx.event_stream = None;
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

pub(crate) async fn sync_background_jobs_status(ctx: &mut BridgeCtx) -> bool {
    let mgr = ctx.ctrl.wired.bg_shell_manager();
    let count = mgr.running_count().await;
    let active = mgr.active_summary().await;
    let effective_count = count.max(active.len());
    // 传入 `summary: None`，让状态栏稳定渲染为紧凑的 `⚙ N bg` 徽章（count == 0 时自动隐藏）。
    let changed = ctx.state.bg_job_count != effective_count || ctx.state.bg_jobs_summary.is_some();
    if changed {
        let width = current_terminal_width(&ctx.terminal);
        ctx.state.apply_tui_event(
            TuiEvent::BackgroundJobsUpdated {
                count: effective_count,
                summary: None,
            },
            width,
        );
    }
    changed
}

pub(crate) fn apply_screen_actions(
    actions: Vec<TuiAction>,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    for action in actions {
        match action {
            TuiAction::LeaveFullscreen => {
                ctx.terminal.leave_alt_screen().map_err(map_tui_err)?;
            }
            TuiAction::EnterFullscreen { mouse_capture } => {
                ctx.terminal.enter_alt_screen().map_err(map_tui_err)?;
                ctx.terminal
                    .set_mouse_capture(mouse_capture)
                    .map_err(map_tui_err)?;
            }
            TuiAction::SetMouseCapture(enabled) => {
                ctx.terminal
                    .set_mouse_capture(enabled)
                    .map_err(map_tui_err)?;
            }
            _ => {}
        }
    }
    Ok(())
}

async fn dispatch_actions(actions: Vec<TuiAction>, ctx: &mut BridgeCtx) -> Result<bool, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    for action in actions {
        match action {
            TuiAction::Quit => return Ok(true),
            TuiAction::EnterFullscreen { .. }
            | TuiAction::LeaveFullscreen
            | TuiAction::SetMouseCapture(_) => apply_screen_actions(vec![action], ctx)?,
            TuiAction::CopyToClipboard(text) => {
                let _ = ctx.terminal.copy_to_clipboard(&text);
                let ssh_conn = std::env::var("SSH_CONNECTION").ok();
                let ssh_tty = std::env::var("SSH_TTY").ok();
                let ssh_client = std::env::var("SSH_CLIENT").ok();
                if !text.is_empty()
                    && should_attempt_os_clipboard(
                        ssh_conn.as_deref(),
                        ssh_tty.as_deref(),
                        ssh_client.as_deref(),
                    )
                    && let Some(tx) = &ctx.clipboard_tx
                {
                    let _ = tx.try_send(text);
                }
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
            TuiAction::AnswerUserQuestion { call_id, response } => {
                ctx.ctrl
                    .wired
                    .handle
                    .answer_user_question(call_id, response)
                    .await?;
            }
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
        TuiAction::OpenStatusBar => {
            let width = current_terminal_width(&ctx.terminal);
            ctx.state
                .apply_tui_event(TuiEvent::OpenStatusBarOverlay, width);
        }
        TuiAction::SaveStatusBarConfig(cfg) => {
            let _ = tui_ops::handle_save_status_bar_config(ctx, *cfg);
        }
        TuiAction::OpenDoctor => {
            tui_ops::open_doctor_overlay(ctx).await;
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
        TuiAction::OpenExternalEditor { initial_text } => {
            handle_open_external_editor(&initial_text, ctx).await?;
        }
        _ => {}
    }
    Ok(())
}

fn parse_editor_command(raw: &str) -> Option<(String, Vec<String>)> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut in_word = false;

    for ch in raw.chars() {
        if escape {
            current.push(ch);
            escape = false;
            in_word = true;
            continue;
        }
        if ch == '\\' && quote != Some('\'') {
            escape = true;
            in_word = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                current.push(ch);
            }
            in_word = true;
            continue;
        }
        if ch == '\'' || ch == '"' {
            quote = Some(ch);
            in_word = true;
            continue;
        }
        if ch.is_whitespace() {
            if in_word {
                words.push(std::mem::take(&mut current));
                in_word = false;
            }
        } else {
            current.push(ch);
            in_word = true;
        }
    }
    if in_word {
        words.push(current);
    }
    let mut iter = words.into_iter();
    let program = iter.next()?;
    Some((program, iter.collect()))
}

async fn handle_open_external_editor(
    initial_text: &str,
    ctx: &mut BridgeCtx,
) -> Result<(), CliError> {
    let editor_raw = std::env::var("VISUAL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("EDITOR")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "vi".to_owned());
    let Some((program, editor_args)) = parse_editor_command(&editor_raw) else {
        emit_slash_notice(ctx, "invalid $VISUAL/$EDITOR command", true);
        return Ok(());
    };

    let mut tmp = tempfile::Builder::new()
        .prefix("medal-prompt-")
        .suffix(".md")
        .tempfile()?;
    tmp.write_all(initial_text.as_bytes())?;
    tmp.as_file().sync_all()?;
    let tmp_path = tmp.path().to_path_buf();
    let ws = ctx.ctrl.cfg.workspace_root.clone();

    let status_res = ctx
        .suspend_for_external(|| {
            let path = tmp_path.clone();
            async move {
                tokio::process::Command::new(&program)
                    .args(&editor_args)
                    .arg(&path)
                    .current_dir(&ws)
                    .status()
                    .await
            }
        })
        .await?;

    match status_res {
        Ok(status) if status.success() => match std::fs::read_to_string(&tmp_path) {
            Ok(edited) => {
                let normalized = edited.replace("\r\n", "\n");
                let cleaned = normalized.strip_suffix('\n').unwrap_or(&normalized);
                ctx.state.composer.set_text(cleaned);
                ctx.state.refresh_autocomplete();
                let msg = if cleaned.trim().is_empty() {
                    "Cleared composer from external editor"
                } else {
                    "Loaded draft from external editor"
                };
                emit_slash_notice(ctx, msg, false);
            }
            Err(err) => {
                emit_slash_notice(
                    ctx,
                    format!("failed to read edited draft from external editor: {err}"),
                    true,
                );
            }
        },
        Ok(status) => {
            let code = status
                .code()
                .map_or_else(|| "signal".to_owned(), |c| c.to_string());
            emit_slash_notice(
                ctx,
                format!("external editor exited with status {code}; composer unchanged"),
                true,
            );
        }
        Err(err) => {
            emit_slash_notice(
                ctx,
                format!("failed to launch external editor '{editor_raw}': {err}"),
                true,
            );
        }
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
    let in_fullscreen = ctx.state.is_fullscreen();
    let (exit_code, notice, captured_body) = if in_fullscreen {
        match run_local_shell_captured(&cmd_owned, &ws).await {
            Ok((code, body)) => (Some(code), None, (!body.trim().is_empty()).then_some(body)),
            Err(CliError::Interrupted) => (None, Some("local shell interrupted".to_owned()), None),
            Err(err) => (None, Some(err.to_string()), None),
        }
    } else {
        let exec_res = ctx
            .suspend_for_external(|| async move { run_local_shell(&cmd_owned, &ws).await })
            .await?;
        match exec_res {
            Ok(code) => (Some(code), None, None),
            Err(CliError::Interrupted) => (None, Some("local shell interrupted".to_owned()), None),
            Err(err) => (None, Some(err.to_string()), None),
        }
    };

    let w = current_terminal_width(&ctx.terminal);
    ctx.state.apply_tui_event(
        TuiEvent::LocalShellFinished {
            command: command.to_owned(),
            exit_code,
            notice,
        },
        w,
    );
    if let Some(body) = captured_body {
        ctx.state.apply_tui_event(
            TuiEvent::CommandReport {
                title: format!("!{}", command.trim()),
                body,
                is_diff: false,
            },
            w,
        );
    }
    let branch = current_git_branch_async(ctx.ctrl.cfg.workspace_root.clone()).await;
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

enum SlashIntercept {
    NotHandled,
    Handled,
    Exit,
}

fn emit_slash_notice(ctx: &mut BridgeCtx, text: impl Into<String>, is_error: bool) {
    let width = current_terminal_width(&ctx.terminal);
    ctx.state.apply_tui_event(
        TuiEvent::Notice {
            text: text.into(),
            is_error,
        },
        width,
    );
}

async fn try_handle_tui_overlay_slash(
    name: &str,
    trimmed: &str,
    ctx: &mut BridgeCtx,
) -> Result<SlashIntercept, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let canon = ctx
        .ctrl
        .registry
        .lookup(name)
        .map_or_else(|| name.to_owned(), |m| m.name.clone());

    match canon.as_str() {
        "exit" => return Ok(SlashIntercept::Exit),
        "fullscreen" => {
            handle_fullscreen_slash(trimmed, ctx)?;
            return Ok(SlashIntercept::Handled);
        }
        "statusbar" => {
            handle_statusbar_slash(trimmed, ctx);
            return Ok(SlashIntercept::Handled);
        }
        "mode" => {
            handle_mode_slash(trimmed, ctx).await?;
            return Ok(SlashIntercept::Handled);
        }
        "effort" => {
            handle_effort_slash(trimmed, ctx).await?;
            return Ok(SlashIntercept::Handled);
        }
        "plan"
            if trimmed.is_empty()
                || matches!(
                    trimmed.to_ascii_lowercase().as_str(),
                    "off" | "exit" | "done"
                ) =>
        {
            handle_plan_toggle_slash(trimmed, ctx).await?;
            return Ok(SlashIntercept::Handled);
        }
        "rename" if !trimmed.is_empty() => {
            ctx.ctrl
                .wired
                .handle
                .rename_session(trimmed.to_owned())
                .await?;
            return Ok(SlashIntercept::Handled);
        }
        "permissions" if matches!(trimmed.to_ascii_lowercase().as_str(), "reset" | "clear") => {
            ctx.ctrl.wired.handle.clear_session_approvals().await?;
            return Ok(SlashIntercept::Handled);
        }
        "login" => {
            let focus = (!trimmed.is_empty()).then(|| trimmed.to_owned());
            tui_ops::open_auth_overlay(ctx, focus);
            return Ok(SlashIntercept::Handled);
        }
        "settings" => {
            tui_ops::open_settings_overlay(ctx);
            return Ok(SlashIntercept::Handled);
        }
        "config" if trimmed.eq_ignore_ascii_case("edit") => {
            tui_ops::open_settings_overlay(ctx);
            return Ok(SlashIntercept::Handled);
        }
        "doctor" if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("fix") => {
            handle_doctor_slash(trimmed, ctx).await;
            return Ok(SlashIntercept::Handled);
        }
        "models" if trimmed.eq_ignore_ascii_case("sync") => {
            tui_ops::handle_sync_models_catalog(ctx);
            return Ok(SlashIntercept::Handled);
        }
        "model" if trimmed.is_empty() => {
            if ctx.state.is_busy() || ctx.state.compacting {
                emit_slash_notice(
                    ctx,
                    "cannot switch model while a turn is running — wait or press Esc",
                    true,
                );
            } else {
                ctx.state.apply_tui_event(TuiEvent::OpenModelPicker, width);
            }
            return Ok(SlashIntercept::Handled);
        }
        "help" if trimmed.is_empty() => {
            ctx.state.apply_tui_event(TuiEvent::OpenHelp, width);
            return Ok(SlashIntercept::Handled);
        }
        "logout" | "compact" | "sessions" | "resume" | "rewind"
            if handle_idle_only_overlay_slash(name, canon.as_str(), trimmed, ctx).await? =>
        {
            return Ok(SlashIntercept::Handled);
        }
        _ => {}
    }
    Ok(SlashIntercept::NotHandled)
}

async fn handle_doctor_slash(trimmed: &str, ctx: &mut BridgeCtx) {
    if !trimmed.is_empty() && (ctx.state.is_busy() || ctx.state.compacting) {
        emit_slash_notice(
            ctx,
            "wait for the current task to finish before running /doctor fix",
            true,
        );
        return;
    }
    tui_ops::open_doctor_overlay(ctx).await;
    if trimmed.eq_ignore_ascii_case("fix") {
        tui_ops::handle_doctor_repair_all(ctx).await;
    }
}

async fn handle_idle_only_overlay_slash(
    name: &str,
    canon: &str,
    trimmed: &str,
    ctx: &mut BridgeCtx,
) -> Result<bool, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let busy = ctx.state.is_busy() || ctx.state.compacting;
    let is_empty = trimmed.is_empty();
    let handles_it = matches!(canon, "logout" | "compact")
        || (matches!(canon, "sessions" | "resume" | "rewind") && is_empty);
    if !handles_it {
        return Ok(false);
    }
    if busy {
        emit_slash_notice(
            ctx,
            format!("cannot run /{name} while a turn is running — wait or press Esc"),
            true,
        );
        return Ok(true);
    }
    match canon {
        "logout" => {
            if is_empty {
                tui_ops::open_auth_overlay(ctx, None);
            } else {
                tui_ops::handle_remove_provider_auth(ctx, trimmed).await;
            }
        }
        "compact" => {
            let focus = (!is_empty).then(|| trimmed.to_owned());
            ctx.ctrl.wired.handle.compact(focus).await?;
            ctx.state
                .apply_tui_event(TuiEvent::CompactionStarted, width);
        }
        "rewind" => {
            let snap = ctx.ctrl.wired.handle.snapshot().await?;
            ctx.state
                .apply_tui_event(TuiEvent::OpenRewindPicker(snap.rewind_points), width);
        }
        _ => open_session_picker(ctx).await?,
    }
    Ok(true)
}

fn handle_fullscreen_slash(trimmed: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let target = match trimmed.to_ascii_lowercase().as_str() {
        "" | "toggle" => !ctx.state.is_fullscreen(),
        "on" | "true" | "1" => true,
        "off" | "false" | "0" => false,
        other => {
            emit_slash_notice(
                ctx,
                format!("unknown /fullscreen option '{other}'; expected on, off, or toggle"),
                true,
            );
            return Ok(());
        }
    };
    if target == ctx.state.is_fullscreen() {
        emit_slash_notice(
            ctx,
            if target {
                "already in fullscreen workspace (/fs off to return inline)"
            } else {
                "already in inline scrollback mode"
            },
            false,
        );
        return Ok(());
    }
    let acts = if target {
        ctx.state.enter_fullscreen()
    } else {
        ctx.state.leave_fullscreen(width)
    };
    apply_screen_actions(acts, ctx)?;
    emit_slash_notice(
        ctx,
        if target {
            "entered fullscreen workspace (/fs off to return inline)"
        } else {
            "returned to inline scrollback mode"
        },
        false,
    );
    Ok(())
}

fn handle_statusbar_slash(trimmed: &str, ctx: &mut BridgeCtx) {
    let width = current_terminal_width(&ctx.terminal);
    match trimmed.to_ascii_lowercase().as_str() {
        "" | "edit" => {
            ctx.state
                .apply_tui_event(TuiEvent::OpenStatusBarOverlay, width);
        }
        "reset" => {
            let cfg = StatusBarConfig::default();
            if tui_ops::handle_save_status_bar_config(ctx, cfg) {
                emit_slash_notice(ctx, "reset status bar to Balanced defaults", false);
            }
        }
        other => {
            if let Some(preset) = StatusBarPreset::parse(other) {
                let cfg = StatusBarConfig::from_preset(preset);
                if tui_ops::handle_save_status_bar_config(ctx, cfg) {
                    emit_slash_notice(
                        ctx,
                        format!("applied {} status bar preset", preset.label()),
                        false,
                    );
                }
            } else {
                emit_slash_notice(
                    ctx,
                    format!(
                        "unknown /statusbar option '{other}'; expected edit, balanced, rich, minimal, compact, or reset"
                    ),
                    true,
                );
            }
        }
    }
}

async fn handle_mode_slash(trimmed: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if trimmed.is_empty() {
        let ro = ctx.ctrl.cfg.read_only;
        let items = [
            (
                PolicyMode::Standard,
                "standard",
                "Ask before workspace writes & shell",
            ),
            (
                PolicyMode::Plan,
                "plan",
                "Strict read-only planning & research",
            ),
            (
                PolicyMode::AutoEdit,
                "auto-edit",
                "Auto-approve workspace edits; ask shell",
            ),
            (
                PolicyMode::BypassApprovals,
                "bypass-approvals",
                "Skip Ask prompts (keep Deny rules)",
            ),
            (
                PolicyMode::DangerouslyBypassAll,
                "dangerously-bypass-all",
                "Skip soft Deny rules (keep HardDeny)",
            ),
        ]
        .into_iter()
        .map(|(mode, value, desc)| QuickSelectItem {
            value: value.to_owned(),
            label: value.to_owned(),
            description: desc.to_owned(),
            is_active: ctx.ctrl.policy_mode == mode,
            locked: ro && mode != PolicyMode::Plan,
        })
        .collect();
        ctx.state.apply_tui_event(
            TuiEvent::OpenQuickSelect(QuickSelectOverlayState::new(
                "Policy Mode (/mode)",
                "mode",
                items,
            )),
            width,
        );
        return Ok(());
    }

    match parse_policy_mode(trimmed) {
        Ok(target) => {
            if target == ctx.ctrl.policy_mode {
                emit_slash_notice(
                    ctx,
                    format!("policy mode already {}", format_policy_mode(target)),
                    false,
                );
            } else {
                ctx.restore_guard.old_mode = None;
                request_policy_mode_async(target, ctx).await?;
            }
        }
        Err(err) => emit_slash_notice(ctx, err.to_string(), true),
    }
    Ok(())
}

async fn handle_effort_slash(trimmed: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    if trimmed.is_empty() {
        let active_str = match ctx.ctrl.cfg.thinking.mode {
            ThinkingMode::Disabled => "off",
            ThinkingMode::Adaptive { .. } => ctx
                .ctrl
                .cfg
                .thinking
                .effort
                .map_or("medium", |e| e.as_str()),
            ThinkingMode::Budget { .. } => "high",
        };
        let items = [
            ("low", "Low thinking budget"),
            ("medium", "Balanced thinking budget"),
            ("high", "Deep reasoning budget"),
            ("xhigh", "Extra-high reasoning depth"),
            ("max", "Maximum reasoning depth"),
            ("off", "Disable extended thinking"),
        ]
        .into_iter()
        .map(|(val, desc)| QuickSelectItem {
            value: val.to_owned(),
            label: val.to_owned(),
            description: desc.to_owned(),
            is_active: active_str == val,
            locked: false,
        })
        .collect();
        ctx.state.apply_tui_event(
            TuiEvent::OpenQuickSelect(QuickSelectOverlayState::new(
                "Thinking Effort (/effort)",
                "effort",
                items,
            )),
            width,
        );
        return Ok(());
    }

    match parse_thinking_spec(trimmed) {
        Ok(thinking) => {
            ctx.restore_guard.old_thinking = None;
            ctx.ctrl.wired.handle.set_thinking(thinking.clone()).await?;
            ctx.ctrl.cfg.thinking = thinking.clone();
            ctx.state.session.thinking = thinking.mode;
            ctx.state.session.effort = thinking.effort.map(|e| e.as_str().to_owned());
        }
        Err(err) => emit_slash_notice(ctx, err.to_string(), true),
    }
    Ok(())
}

async fn handle_plan_toggle_slash(trimmed: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    ctx.restore_guard.old_mode = None;
    if trimmed.is_empty() {
        if ctx.ctrl.policy_mode == PolicyMode::Plan {
            let restore = ctx
                .ctrl
                .previous_non_plan_mode
                .unwrap_or(PolicyMode::Standard);
            request_policy_mode_async(restore, ctx).await?;
        } else {
            ctx.ctrl.previous_non_plan_mode = Some(ctx.ctrl.policy_mode);
            request_policy_mode_async(PolicyMode::Plan, ctx).await?;
        }
        return Ok(());
    }

    if ctx.ctrl.policy_mode == PolicyMode::Plan {
        let restore = ctx
            .ctrl
            .previous_non_plan_mode
            .unwrap_or(PolicyMode::Standard);
        request_policy_mode_async(restore, ctx).await?;
    } else {
        emit_slash_notice(ctx, "not currently in plan mode", false);
    }
    Ok(())
}

fn is_read_only_busy_safe_slash(canon: &str, trimmed: &str) -> bool {
    let sub = trimmed.split_whitespace().next().unwrap_or("");
    match canon {
        "status" | "context" | "cost" | "tools" | "todos" | "diff" | "help" => true,
        "rename" => trimmed.is_empty(),
        "doctor" => sub.eq_ignore_ascii_case("report"),
        "config" => {
            sub.is_empty() || sub.eq_ignore_ascii_case("show") || sub.eq_ignore_ascii_case("path")
        }
        "permissions" | "memory" | "bg" => sub.is_empty() || sub.eq_ignore_ascii_case("list"),
        "models" => !sub.eq_ignore_ascii_case("sync"),
        _ => false,
    }
}

async fn handle_slash_command(
    name: &str,
    args: &str,
    ctx: &mut BridgeCtx,
) -> Result<bool, CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let trimmed = args.trim();
    match try_handle_tui_overlay_slash(name, trimmed, ctx).await? {
        SlashIntercept::Exit => return Ok(true),
        SlashIntercept::Handled => return Ok(false),
        SlashIntercept::NotHandled => {}
    }

    let canon = ctx
        .ctrl
        .registry
        .lookup(name)
        .map_or_else(|| name.to_owned(), |m| m.name.clone());
    if (ctx.state.is_busy() || ctx.state.compacting)
        && !is_read_only_busy_safe_slash(&canon, trimmed)
    {
        emit_slash_notice(
            ctx,
            format!("cannot run /{name} while a turn is running — wait or press Esc"),
            true,
        );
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
        } else if matches!(name, "bg" | "jobs") {
            let _ = sync_background_jobs_status(ctx).await;
        }
        if !(ctx.state.is_busy() || ctx.state.compacting)
            && let Ok(snap) = ctx.ctrl.wired.handle.snapshot().await
        {
            let info = build_session_info(&ctx.ctrl, &snap).await;
            ctx.state
                .apply_tui_event(TuiEvent::SessionUpdated(info), width);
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

    ctx.state.mark_turn_pending();
    if let Err(err) = ctx.ctrl.wired.handle.prompt(prompt).await {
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

async fn switch_model_live(spec: &str, ctx: &mut BridgeCtx) -> Result<(), CliError> {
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

async fn switch_session_live(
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
    let _ = flush_sink_to_state(&mut sink, &mut ctx.state, &mut ctx.ctrl, width);
    sync_after_session_reset(ctx).await
}

async fn fork_to_entry_live(entry_id: EntryId, ctx: &mut BridgeCtx) -> Result<(), CliError> {
    if ctx.state.is_busy() || ctx.state.compacting {
        emit_slash_notice(
            ctx,
            "cannot rewind while a turn is running — wait or press Esc",
            true,
        );
        return Ok(());
    }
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
    let _ = sync_background_jobs_status(ctx).await;
    Ok(())
}

fn sync_ctrl_from_agent_event(ctrl: &mut SessionController, event: &AgentEvent) {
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
    let actions = state.apply_agent_batch(agent_evts, width);
    for te in tui_evts {
        state.apply_tui_event(te, width);
    }
    actions
}

pub(crate) fn current_terminal_width(terminal: &TuiTerminal) -> u16 {
    terminal.screen_size().width.max(1)
}

fn render_current_frame(terminal: &mut TuiTerminal, state: &mut TuiState) -> Result<(), CliError> {
    if state.screen_mode == ScreenMode::Fullscreen {
        terminal
            .draw_fullscreen(|area, buf| render_fullscreen_workspace(state, area, buf))
            .map_err(map_tui_err)?;
        return Ok(());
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
        initial_fullscreen: ctrl.cfg.tui.fullscreen,
        mouse_scroll: ctrl.cfg.tui.mouse_scroll,
        markdown_line_numbers: ctrl.cfg.tui.markdown_line_numbers,
        status_bar: ctrl.cfg.tui.status_bar.clone(),
        memory_count: ctrl.cfg.memory_files.len(),
        builtin_command_count: ctrl.registry.builtin_command_count(),
        custom_command_count: ctrl.registry.custom_command_count(),
    }
}

pub(crate) async fn build_session_info(
    ctrl: &SessionController,
    snap: &SessionSnapshot,
) -> TuiSessionInfo {
    let pricing = ctrl.cfg.catalog_entry.pricing;
    let estimated_cost_usd = pricing.map(|p| p.estimate_cost_usd(snap.cumulative_usage));
    let api_key_status = format_api_key_status(&ctrl.cfg);
    let git_branch = current_git_branch_async(ctrl.cfg.workspace_root.clone()).await;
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
        context_estimated_tokens: snap.context.total_estimated_tokens,
        context_window: snap.context.context_window,
        cumulative_usage: snap.cumulative_usage,
        estimated_cost_usd,
        pricing,
        git_branch,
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
        ArgCompleterKind::FullscreenArg => SlashCompleterKind::FullscreenArg,
        ArgCompleterKind::StatusBarArg => SlashCompleterKind::StatusBarArg,
    }
}

fn emit_initial_setup_card(ctrl: &SessionController, state: &mut TuiState, width: u16) {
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

pub(crate) fn map_tui_err(err: medal_tui::TuiError) -> CliError {
    match err {
        medal_tui::TuiError::Io(io_err) => CliError::Io(io_err),
        medal_tui::TuiError::Terminal(msg) => CliError::Config(msg),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClipboardEncoding {
    Utf8,
    Utf16LeWithBom,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClipboardCmd {
    bin: String,
    args: Vec<String>,
    encoding: ClipboardEncoding,
}

fn non_empty_env(val: Option<&str>) -> bool {
    val.is_some_and(|s| !s.trim().is_empty())
}

fn should_attempt_os_clipboard(
    ssh_conn: Option<&str>,
    ssh_tty: Option<&str>,
    ssh_client: Option<&str>,
) -> bool {
    !non_empty_env(ssh_conn) && !non_empty_env(ssh_tty) && !non_empty_env(ssh_client)
}

fn clipboard_candidates_for_env(
    os: &str,
    wayland_display: Option<&str>,
    x11_display: Option<&str>,
    is_wsl: bool,
) -> Vec<ClipboardCmd> {
    let utf8 = |bin: &str, args: &[&str]| ClipboardCmd {
        bin: bin.to_owned(),
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        encoding: ClipboardEncoding::Utf8,
    };
    match os {
        "macos" => vec![utf8("pbcopy", &[])],
        "windows" => vec![ClipboardCmd {
            bin: "clip.exe".to_owned(),
            args: Vec::new(),
            encoding: ClipboardEncoding::Utf16LeWithBom,
        }],
        _ => {
            let mut out = Vec::new();
            if non_empty_env(wayland_display) {
                out.push(utf8("wl-copy", &[]));
            }
            if non_empty_env(x11_display) {
                out.push(utf8("xclip", &["-selection", "clipboard"]));
                out.push(utf8("xsel", &["--clipboard", "--input"]));
            }
            if is_wsl {
                out.push(ClipboardCmd {
                    bin: "clip.exe".to_owned(),
                    args: Vec::new(),
                    encoding: ClipboardEncoding::Utf16LeWithBom,
                });
            }
            out
        }
    }
}

fn encode_clipboard_payload(text: &str, encoding: &ClipboardEncoding) -> Vec<u8> {
    match encoding {
        ClipboardEncoding::Utf8 => text.as_bytes().to_vec(),
        ClipboardEncoding::Utf16LeWithBom => {
            let mut bytes = vec![0xFF, 0xFE];
            for unit in text.encode_utf16() {
                bytes.extend_from_slice(&unit.to_le_bytes());
            }
            bytes
        }
    }
}

async fn run_clipboard_candidates(candidates: &[ClipboardCmd], text: &str) -> bool {
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    for cmd in candidates {
        let Ok(mut child) = Command::new(&cmd.bin)
            .args(&cmd.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
        else {
            continue;
        };
        let payload = encode_clipboard_payload(text, &cmd.encoding);
        let write_ok = if let Some(mut stdin) = child.stdin.take() {
            let wrote =
                tokio::time::timeout(Duration::from_secs(2), stdin.write_all(&payload)).await;
            let flushed = tokio::time::timeout(Duration::from_secs(1), stdin.shutdown()).await;
            drop(stdin);
            matches!(wrote, Ok(Ok(()))) && matches!(flushed, Ok(Ok(())))
        } else {
            false
        };
        if !write_ok {
            let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
            continue;
        }
        if let Ok(Ok(status)) = tokio::time::timeout(Duration::from_secs(2), child.wait()).await
            && status.success()
        {
            return true;
        }
    }
    false
}

async fn copy_to_os_clipboard(text: &str) {
    if text.is_empty() {
        return;
    }
    let wayland = std::env::var("WAYLAND_DISPLAY").ok();
    let display = std::env::var("DISPLAY").ok();
    let is_wsl = std::env::var("WSL_DISTRO_NAME").is_ok_and(|v| !v.trim().is_empty())
        || std::env::var("WSL_INTEROP").is_ok_and(|v| !v.trim().is_empty());
    let candidates = clipboard_candidates_for_env(
        std::env::consts::OS,
        wayland.as_deref(),
        display.as_deref(),
        is_wsl,
    );
    let _ = run_clipboard_candidates(&candidates, text).await;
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
            estimate_source: medal_core::TokenEstimateSource::Heuristic,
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

    #[test]
    fn frame_pacer_throttles_streaming_deltas_and_allows_immediate_frames() {
        let t0 = Instant::now();
        let mut pacer = FramePacer::new(t0);
        // 16ms 窗口内纯流式事件延后合批，交互/状态边界事件立即渲染
        assert!(!pacer.should_render_now(false, t0 + Duration::from_millis(4)));
        assert!(pacer.should_render_now(true, t0 + Duration::from_millis(4)));
        assert!(pacer.should_render_now(false, t0 + FRAME_INTERVAL));

        pacer.dirty = true;
        pacer.mark_rendered(t0 + FRAME_INTERVAL);
        assert!(!pacer.dirty);

        let tid = medal_protocol::TurnId::new();
        assert!(is_streamable_agent_event(&AgentEvent::ModelTextDelta {
            turn_id: tid,
            delta: "hi".to_owned(),
        }));
        assert!(!is_streamable_agent_event(&AgentEvent::TurnStarted {
            turn_id: tid,
        }));
    }

    #[test]
    fn parse_editor_command_splits_flags_and_quoted_paths() {
        assert_eq!(
            parse_editor_command("code --wait"),
            Some(("code".to_owned(), vec!["--wait".to_owned()]))
        );
        assert_eq!(
            parse_editor_command("\"/Applications/Sublime Text.app/subl\" -w"),
            Some((
                "/Applications/Sublime Text.app/subl".to_owned(),
                vec!["-w".to_owned()]
            ))
        );
        assert_eq!(parse_editor_command("   "), None);
    }

    #[tokio::test]
    async fn clipboard_candidates_fallback_and_mouse_burst_classify() {
        assert_eq!(
            clipboard_candidates_for_env("linux", Some(""), Some(" "), false),
            Vec::new()
        );
        let linux_all = clipboard_candidates_for_env("linux", Some("wayland-0"), Some(":0"), true);
        assert_eq!(
            linux_all.iter().map(|c| c.bin.as_str()).collect::<Vec<_>>(),
            vec!["wl-copy", "xclip", "xsel", "clip.exe"]
        );
        assert_eq!(
            encode_clipboard_payload("hi", &ClipboardEncoding::Utf16LeWithBom),
            vec![0xFF, 0xFE, b'h', 0, b'i', 0]
        );
        assert!(!should_attempt_os_clipboard(None, None, Some("1.2.3.4")));
        assert!(should_attempt_os_clipboard(None, Some(""), None));

        assert_eq!(
            classify_mouse_burst(&CrosstermEvent::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Moved,
                column: 0,
                row: 0,
                modifiers: crossterm::event::KeyModifiers::NONE,
            })),
            MouseBurstKind::Moved
        );
        assert_eq!(
            classify_mouse_burst(&CrosstermEvent::Mouse(crossterm::event::MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 1,
                row: 2,
                modifiers: crossterm::event::KeyModifiers::NONE,
            })),
            MouseBurstKind::LeftDrag
        );

        let fallback = vec![
            ClipboardCmd {
                bin: "false".to_owned(),
                args: Vec::new(),
                encoding: ClipboardEncoding::Utf8,
            },
            ClipboardCmd {
                bin: "cat".to_owned(),
                args: Vec::new(),
                encoding: ClipboardEncoding::Utf8,
            },
        ];
        assert!(run_clipboard_candidates(&fallback, "copied").await);
        assert!(!run_clipboard_candidates(&fallback[..1], "copied").await);
    }
}
