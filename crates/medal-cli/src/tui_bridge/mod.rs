//! 富终端 TUI 组合根桥接层：连接 [`medal_tui`] 纯状态机与 [`SessionController`] 运行时。

mod actions;
pub(crate) mod approver;
mod session_ops;
mod slash;

#[cfg(test)]
mod tests;

use std::io::{self, BufWriter, Stdout};
use std::time::{Duration, Instant};

use crossterm::event::{
    Event as CrosstermEvent, EventStream, KeyEventKind, MouseButton, MouseEventKind,
};
use futures::StreamExt;
use medal_core::ThinkingConfig;
use medal_protocol::{AgentEvent, PolicyMode};
use medal_provider::{ModelCatalog, ModelPricing};
use medal_tui::{
    CrosstermSurface, InlineTerminal, ScreenMode, TerminalGuard, TuiAction, TuiEvent, TuiState,
    desired_viewport_height, hydrate_from_entries, render_fullscreen_workspace,
    render_inline_viewport, spawn_workspace_indexer,
};
use tokio::sync::mpsc;

use crate::auth::AuthStore;
use crate::commands::builtin::current_git_branch_async;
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
use actions::{dispatch_actions, spawn_os_clipboard_worker};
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
    pub(super) old_yolo_restore: Option<(Option<bool>, Option<PolicyMode>)>,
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
                if let Some(yolo_state) = self.old_yolo_restore.take() {
                    ctrl.restore_yolo_restore_state(yolo_state);
                }
            }

            if self.switched_model
                && let Some(old_cfg) = self.old_cfg.take()
            {
                self.switched_model = false;
                ctrl.install_model_interactive(old_cfg, &mut sink).await?;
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
    pub(crate) approver_lookup_id: u64,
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
    startup_notices: &[String],
) -> Result<TuiState, CliError> {
    let snap = ctrl.wired.handle.status().await?;
    let mut state = TuiState::new(
        build_tui_config(ctrl),
        build_session_info(ctrl, &snap).await,
        collect_slash_items(&ctrl.registry),
        collect_model_options_with_auth(ctrl),
        init_w,
    );
    state.show_live_thinking = ctrl.cfg.show_live_thinking;
    state.set_theme_config(&ctrl.cfg.tui_theme);
    state.set_expand_config(ctrl.cfg.tui_expand.clone());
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
    for notice in startup_notices {
        state.apply_tui_event(
            TuiEvent::Notice {
                text: notice.clone(),
                is_error: false,
            },
            init_w,
        );
    }
    Ok(state)
}

impl BridgeCtx {
    /// 先销毁活跃 `EventStream` 再挂起终端运行外部子进程（`$EDITOR` / `!shell`），
    /// 返回后再重建 `EventStream`，彻底消除后台 stdin 读取线程竞态。
    pub(super) async fn suspend_for_external<F, Fut, T>(&mut self, f: F) -> Result<T, CliError>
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
    startup_notices: Vec<String>,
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
    let state = build_initial_tui_state(&ctrl, init_w, &history_path, &startup_notices).await?;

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
        approver_lookup_id: 0,
        catalog_syncing: false,
        sandbox_installing: false,
        gateway_refresh_pending: false,
        discovery_inflight: std::collections::HashMap::new(),
        clipboard_tx: Some(clipboard_tx),
    });
    tui_ops::spawn_saved_provider_discoveries(&mut ctx);

    let loop_res: Result<(), CliError> = Box::pin(async {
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
        Box::pin(run_event_loop(&mut ctx, &mut file_rx, &mut bg_rx)).await
    })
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
pub(super) enum MouseBurstKind {
    Moved,
    Scroll,
    LeftDrag,
    Other,
}

pub(super) fn classify_mouse_burst(evt: &CrosstermEvent) -> MouseBurstKind {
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

async fn handle_mouse_move_burst(
    first: CrosstermEvent,
    ctx: &mut BridgeCtx,
) -> Result<(bool, bool, bool), CliError> {
    let mut latest_move = first;
    let mut trailing: Option<CrosstermEvent> = None;
    for _ in 0..MAX_MOUSE_COALESCE {
        let Some(extra) = pull_ready_crossterm_event()? else {
            break;
        };
        if classify_mouse_burst(&extra) == MouseBurstKind::Moved {
            latest_move = extra;
        } else {
            trailing = Some(extra);
            break;
        }
    }
    let (mut quit, mut drew) = handle_crossterm_event(latest_move, ctx).await?;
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
        if ctx.state.wants_mouse_move() {
            return handle_mouse_move_burst(first, ctx).await;
        }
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

async fn sync_fork_state_to_tui(ctx: &mut BridgeCtx, width: u16) -> Result<(), CliError> {
    match ctx.ctrl.sync_after_fork_with_warnings().await {
        Ok((_, warnings)) => {
            ctx.state.config.sandbox_enabled = ctx.ctrl.cfg.sandbox_enabled;
            ctx.state.apply_tui_event(
                TuiEvent::PricingUpdated(ctx.ctrl.cfg.catalog_entry.pricing),
                width,
            );
            for warn in warnings {
                ctx.state.apply_tui_event(
                    TuiEvent::Notice {
                        text: warn,
                        is_error: true,
                    },
                    width,
                );
            }
        }
        Err(err) => {
            ctx.state.apply_tui_event(
                TuiEvent::Notice {
                    text: format!("failed to sync session state after fork: {err}"),
                    is_error: true,
                },
                width,
            );
        }
    }
    sync_transcript_from_branch(ctx).await
}

/// 以 Actor 快照为权威值同步控制器模式与思考配置，防止较早入队的控制事件覆盖后续内联确认的新设置。
fn sync_ctrl_from_snapshot(ctrl: &mut SessionController, snap: &medal_core::SessionStatus) {
    ctrl.policy_mode = snap.policy_mode;
    ctrl.cfg.policy_mode = snap.policy_mode;
    if snap.policy_mode != PolicyMode::Plan {
        ctrl.previous_non_plan_mode = Some(snap.policy_mode);
    }
    ctrl.cfg.thinking = snap.thinking.clone();
}

async fn refresh_snapshot_after_batch(
    ctx: &mut BridgeCtx,
    width: u16,
    has_live_setting_event: bool,
) {
    if !(ctx.state.is_busy() || ctx.state.compacting)
        && let Ok(snap) = ctx.ctrl.wired.handle.status().await
    {
        sync_ctrl_from_snapshot(&mut ctx.ctrl, &snap);
        ctx.state
            .apply_tui_event(TuiEvent::TodosUpdated(snap.todos.clone()), width);
        let info = build_session_info(&ctx.ctrl, &snap).await;
        ctx.state
            .apply_tui_event(TuiEvent::SessionUpdated(info), width);
        return;
    }
    if has_live_setting_event && let Ok(snap) = ctx.ctrl.wired.handle.status().await {
        sync_ctrl_from_snapshot(&mut ctx.ctrl, &snap);
    }
    let branch = current_git_branch_async(ctx.ctrl.cfg.workspace_root.clone()).await;
    ctx.state
        .apply_tui_event(TuiEvent::GitBranchUpdated(branch), width);
}

/// 只合并同一帧内相邻、同轮、同类的可追加文本，所有其他事件都是边界。
fn push_batch_event(batch: &mut Vec<AgentEvent>, event: AgentEvent) {
    match (batch.last_mut(), &event) {
        (
            Some(AgentEvent::ModelTextDelta { turn_id, delta }),
            AgentEvent::ModelTextDelta {
                turn_id: next,
                delta: part,
            },
        )
        | (
            Some(AgentEvent::ModelThinkingDelta { turn_id, delta }),
            AgentEvent::ModelThinkingDelta {
                turn_id: next,
                delta: part,
            },
        ) if turn_id == next => delta.push_str(part),
        _ => batch.push(event),
    }
}

async fn handle_agent_batch(
    first: AgentEvent,
    ctx: &mut BridgeCtx,
) -> Result<(bool, bool), CliError> {
    let width = current_terminal_width(&ctx.terminal);
    let mut batch = Vec::with_capacity(16);
    batch.push(first);
    let mut received = 1;
    // 非阻塞合批排空已就绪的流式事件，把单帧重绘控制在 60fps 预算内
    for _ in 1..MAX_AGENT_EVENT_BATCH {
        let Ok(next_evt) = ctx.ctrl.wired.events.try_recv() else {
            break;
        };
        received += 1;
        push_batch_event(&mut batch, next_evt);
    }
    tracing::trace!(
        received,
        reduced = batch.len(),
        event_backlog = ctx.ctrl.wired.events.len(),
        "TUI event batch"
    );

    let mut immediate = false;
    let mut should_refresh_snap = false;
    let mut has_live_setting_event = false;
    let mut is_forked = false;
    let mut is_fatal_turn_end = false;
    let mut should_sync_bg_jobs = false;

    for evt in &batch {
        if !is_streamable_agent_event(evt) {
            immediate = true;
        }
        if matches!(
            evt,
            AgentEvent::PolicyModeChanged { .. } | AgentEvent::ThinkingChanged { .. }
        ) {
            has_live_setting_event = true;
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
        sync_fork_state_to_tui(ctx, width).await?;
    }

    // 在下一条排队消息开始之前应用本轮期间收到的模型元数据。
    if ctx.gateway_refresh_pending && !ctx.state.is_busy() && !ctx.state.compacting {
        tui_ops::refresh_catalog_ui(ctx).await;
    }

    if should_refresh_snap {
        refresh_snapshot_after_batch(ctx, width, has_live_setting_event).await;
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

pub(crate) use session_ops::map_tui_err;
