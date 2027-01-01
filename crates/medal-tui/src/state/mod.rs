//! 纯函数式 TUI 状态归约器：统一消费按键、粘贴、[`medal_protocol::AgentEvent`] 与 [`TuiEvent`] 并输出确定性 [`TuiAction`]。

mod agent_reducer;
mod events;
mod keys;
mod overlays;
mod turn;

#[cfg(test)]
mod tests;

use std::collections::VecDeque;

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use medal_core::ThinkingMode;
use medal_protocol::{ModelPricing, WireProtocol};
use medal_protocol::{PolicyMode, SessionId, TodoItem, TokenUsage};

use crate::composer::ComposerState;
use crate::fullscreen::{FullscreenMouseOutcome, FullscreenState};
use crate::markdown::MarkdownRenderOptions;
use crate::overlay_inspector::ToolInspectorOverlayState;
use crate::popup::{
    ActiveOverlay, AutocompletePopup, FileIndex, ModelOption, SessionOption, SlashCommandItem,
};
use crate::status_bar::StatusBarConfig;
use crate::theme::{ThemeConfig, ThemePalette};
use crate::transcript::{
    BannerInfo, ExpandConfig, TranscriptEntry, TranscriptLog, render_entry_compact_with_opts,
};

pub use events::{TuiAction, TuiEvent};
pub use turn::{ActiveToolState, StreamingToolCallState, TurnPhase, TurnRuntimeState};

use overlays::handle_overlay_paste;

const DOUBLE_CTRL_C_TICKS: u64 = 19; // ~1.5s (19 * 80ms)
const DOUBLE_ESC_TICKS: u64 = 8; // ~640ms
const MAX_HYDRATE_SCROLLBACK_ENTRIES: usize = 30;
const MAX_TOOL_PROGRESS_LINES: usize = 200;
const MAX_STREAMING_TOOL_ARGS_BYTES: usize = 64 * 1024;

/// 当前交互画面模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScreenMode {
    /// 主屏幕 Inline 原生滚动视口模式。
    #[default]
    Inline,
    /// `/fullscreen` 交互式全屏工作区模式（Alternate Screen + 可滚动对话区 + 底部停靠输入与状态栏）。
    Fullscreen,
}

/// 初始化 TUI 所需的静态环境配置。
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct TuiConfig {
    /// 版本号。
    pub version: String,
    /// 工作区展示名称（通常为目录基名）。
    pub workspace_name: String,
    /// 工作区完整路径文本。
    pub workspace_path: String,
    /// 是否启用了 OS 沙箱。
    pub sandbox_enabled: bool,
    /// 是否为 `--sandbox read-only` 强制只读模式。
    pub read_only: bool,
    /// 是否允许 ANSI 彩色输出。
    pub use_color: bool,
    /// 是否启动即进入 `/fullscreen` 交互式全屏工作区。
    pub initial_fullscreen: bool,
    /// 全屏模式下是否启用鼠标滚轮滚动。
    pub mouse_scroll: bool,
    /// 是否在代码块左侧展示行号。
    pub markdown_line_numbers: bool,
    /// 底部自定义状态栏配置。
    pub status_bar: StatusBarConfig,
    /// 已加载记忆文件数。
    pub memory_count: usize,
    /// 内建斜杠命令数。
    pub builtin_command_count: usize,
    /// 自定义 Markdown 命令数。
    pub custom_command_count: usize,
    /// 已发现 Agent Skill 数量。
    pub skill_count: usize,
}

/// 运行期会动态变化的会话状态快照。
#[derive(Debug, Clone)]
pub struct TuiSessionInfo {
    pub approver: Option<String>,
    /// 当前会话 ID。
    pub session_id: SessionId,
    /// 当前模型 ID。
    pub model_id: String,
    /// 当前提供商标识。
    pub provider_id: String,
    /// 当前凭据或网关是否已就绪。
    pub provider_ready: bool,
    /// 当前凭据脱敏状态描述（如 `auth.json (sk-ant…)` 或 `missing`）。
    pub api_key_status: String,
    /// 线协议类型。
    pub protocol: WireProtocol,
    /// 思考模式。
    pub thinking: ThinkingMode,
    /// 推理深度文本（如有）。
    pub effort: Option<String>,
    /// 策略模式。
    pub policy_mode: PolicyMode,
    /// 上下文窗口占比 (`0..=100`)。
    pub context_utilization_percent: u8,
    /// 估算当前上下文已占用 Token 数。
    pub context_estimated_tokens: u64,
    /// 当前模型上下文窗口总容量。
    pub context_window: u64,
    /// 累计会话 Token 统计。
    pub cumulative_usage: TokenUsage,
    /// 按当前模型单价估算的累计美元费用。
    pub estimated_cost_usd: Option<f64>,
    /// 可选定价元数据。
    pub pricing: Option<ModelPricing>,
    /// 当前 Git 分支名。
    pub git_branch: Option<String>,
}

/// `medal-tui` 核心纯函数状态机。
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct TuiState {
    /// 静态环境配置。
    pub config: TuiConfig,
    /// 实时会话信息。
    pub session: TuiSessionInfo,
    /// 自适应语义配色主题。
    pub theme: ThemePalette,
    /// 可用斜杠命令列表。
    pub commands: Vec<SlashCommandItem>,
    /// 可用模型目录列表。
    pub models: Vec<ModelOption>,
    /// 可用提供商 ID 列表（供 `/login` 与 `/logout` 补全）。
    pub providers: Vec<String>,
    /// 已知会话列表缓存（供 `/resume` 补全）。
    pub sessions: Vec<SessionOption>,
    /// 工作区 `@file` 模糊索引。
    pub files: FileIndex,
    /// 完整会话结构化日志。
    pub transcript: TranscriptLog,
    /// 会话日志结构性世代号（每次清空、重置、同步替换或回滚截断时递增，防止陈旧异步溢写加载污染新条目）。
    pub transcript_generation: u64,
    /// 多行输入编辑器。
    pub composer: ComposerState,
    /// 输入区上方自动补全浮窗。
    pub autocomplete: AutocompletePopup,
    /// 底部模态覆盖层（审批、选择器、帮助）。
    pub overlay: Option<ActiveOverlay>,
    /// `/fullscreen` 交互式全屏工作区状态。
    pub fullscreen: FullscreenState,
    /// 当前画面模式（Inline 或 `/fullscreen` 全屏工作区）。
    pub screen_mode: ScreenMode,
    /// 自定义底部状态栏配置。
    pub status_bar: StatusBarConfig,
    /// 渐进式工具命令/输出展开行数配置。
    pub expand_config: ExpandConfig,
    /// 是否在代码块左侧展示行号。
    pub markdown_line_numbers: bool,
    /// 全屏模式下是否启用鼠标滚轮滚动。
    pub mouse_scroll_enabled: bool,
    /// 等待刷入原生 Scrollback 的渲染行队列。
    pending_scrollback: Vec<ratatui::text::Line<'static>>,
    /// 批处理期间延迟刷新流式 Markdown 的目标列宽（在批末或 `take_pending_scrollback` 时单次提交）。
    pending_md_flush_width: Option<u16>,
    #[cfg(test)]
    md_scrollback_flush_count: usize,
    /// 活跃 Turn 运行状态。
    pub turn: TurnRuntimeState,
    thinking_newlines: usize,
    /// 已提交至运行时但尚未收到 `TurnStarted` 的并发占位标记。
    pub turn_pending: bool,
    /// 是否正在执行手动上下文压缩。
    pub compacting: bool,
    /// 压缩开始时刻 Tick。
    pub compacting_started_tick: u64,
    /// 后台非阻塞操作提示（如 `Syncing models.dev catalog...`）。
    pub bg_activity: Option<String>,
    /// 当前活跃后台 Shell 任务数（供状态栏展示）。
    pub bg_job_count: usize,
    /// 可选后台 Shell 摘要文本（优先于 `bg_job_count` 在状态栏展示）。
    pub bg_jobs_summary: Option<String>,
    /// 当前活跃分支上的结构化任务清单（由 `todo_write` 维护，驱动实时任务条）。
    pub todos: Vec<TodoItem>,
    /// 本轮已发出的运行中 Steer 次数。
    pub steer_sent_count: usize,
    /// `Alt+Enter` 排队的 Follow-up 提示词队列。
    pub follow_up_queue: VecDeque<String>,
    /// 是否实时预览思考过程（`Ctrl+T` 切换）。
    pub show_live_thinking: bool,
    /// 全局 80ms 动画时钟计数。
    pub tick_count: u64,
    /// 累计逻辑墙钟毫秒数（用于精确不漂移的实时耗时显示）。
    pub elapsed_ms: u64,
    clock_rem_ms: u64,
    ctrl_c_arm_until_tick: Option<u64>,
    esc_arm_until_tick: Option<u64>,
    copy_toast: Option<(String, u64)>,
}

impl TuiState {
    /// 构造初始 TUI 状态并按终端实际宽度生成欢迎横幅。
    pub fn new(
        config: TuiConfig,
        session: TuiSessionInfo,
        commands: Vec<SlashCommandItem>,
        models: Vec<ModelOption>,
        initial_width: u16,
    ) -> Self {
        let theme = ThemePalette::adaptive(config.use_color);
        let screen_mode = if config.initial_fullscreen {
            ScreenMode::Fullscreen
        } else {
            ScreenMode::Inline
        };
        let status_bar = config.status_bar.clone();
        let markdown_line_numbers = config.markdown_line_numbers;
        let mouse_scroll_enabled = config.mouse_scroll;
        let mut state = Self {
            config: config.clone(),
            session: session.clone(),
            theme,
            commands,
            models,
            providers: Vec::new(),
            sessions: Vec::new(),
            files: FileIndex::default(),
            transcript: TranscriptLog::new(),
            transcript_generation: 0,
            composer: ComposerState::new(),
            autocomplete: AutocompletePopup::default(),
            overlay: None,
            fullscreen: FullscreenState::default(),
            screen_mode,
            status_bar,
            expand_config: ExpandConfig::default(),
            markdown_line_numbers,
            mouse_scroll_enabled,
            pending_scrollback: Vec::new(),
            pending_md_flush_width: None,
            #[cfg(test)]
            md_scrollback_flush_count: 0,
            turn: TurnRuntimeState::default(),
            thinking_newlines: 0,
            turn_pending: false,
            compacting: false,
            compacting_started_tick: 0,
            bg_activity: None,
            bg_job_count: 0,
            bg_jobs_summary: None,
            todos: Vec::new(),
            steer_sent_count: 0,
            follow_up_queue: VecDeque::new(),
            show_live_thinking: false,
            tick_count: 0,
            elapsed_ms: 0,
            clock_rem_ms: 0,
            ctrl_c_arm_until_tick: None,
            esc_arm_until_tick: None,
            copy_toast: None,
        };
        let banner = BannerInfo {
            version: config.version,
            model_id: session.model_id,
            provider_id: session.provider_id,
            api_key_status: session.api_key_status,
            provider_ready: session.provider_ready,
            protocol: session.protocol,
            thinking: session.thinking,
            effort: session.effort,
            policy_mode: session.policy_mode,
            sandbox_enabled: config.sandbox_enabled,
            workspace: config.workspace_path,
            git_branch: session.git_branch,
            session_id: session.session_id,
            memory_count: config.memory_count,
            builtin_command_count: config.builtin_command_count,
            custom_command_count: config.custom_command_count,
            skill_count: config.skill_count,
        };
        state.push_transcript_and_scrollback(TranscriptEntry::Banner(banner), initial_width);
        state
    }

    /// 是否有活跃 Turn 正在运行或已提交等待启动。
    pub const fn is_busy(&self) -> bool {
        self.turn.turn_id.is_some() || self.turn_pending
    }

    /// 返回当前 Markdown 渲染开关配置。
    pub const fn md_opts(&self) -> MarkdownRenderOptions {
        MarkdownRenderOptions {
            show_line_numbers: self.markdown_line_numbers,
        }
    }

    pub(crate) const fn emits_inline_scrollback(&self) -> bool {
        matches!(self.screen_mode, ScreenMode::Inline)
    }

    /// 是否处于 `/fullscreen` 交互式全屏工作区模式。
    pub const fn is_fullscreen(&self) -> bool {
        matches!(self.screen_mode, ScreenMode::Fullscreen)
    }

    /// 是否处于全屏 Alternate Screen 模式。
    pub const fn is_alt_screen(&self) -> bool {
        matches!(self.screen_mode, ScreenMode::Fullscreen)
    }

    /// 从 Inline 切换进入 `/fullscreen` 交互式全屏工作区。
    pub fn enter_fullscreen(&mut self) -> Vec<TuiAction> {
        if self.is_fullscreen() {
            return Vec::new();
        }
        self.pending_md_flush_width = None;
        if self.pending_scrollback.is_empty() {
            self.fullscreen.inline_synced_entries = self.transcript.entries().len();
        } else {
            self.fullscreen.inline_synced_entries = self
                .fullscreen
                .inline_synced_entries
                .min(self.transcript.entries().len());
            self.pending_scrollback.clear();
            self.turn.step_pending_scrollback_watermark = 0;
        }
        self.screen_mode = ScreenMode::Fullscreen;
        self.fullscreen.follow_tail = true;
        vec![TuiAction::EnterFullscreen {
            mouse_capture: self.mouse_scroll_enabled,
        }]
    }

    /// 从 `/fullscreen` 退回 Inline 滚动模式，并增量补刷未写入终端 Scrollback 的历史条目。
    pub fn leave_fullscreen(&mut self, width: u16) -> Vec<TuiAction> {
        if !self.is_fullscreen() {
            return Vec::new();
        }
        let md_opts = self.md_opts();
        let entries = self.transcript.entries();
        let synced = self.fullscreen.inline_synced_entries.min(entries.len());
        let unsynced = &entries[synced..];
        let skip = unsynced
            .len()
            .saturating_sub(MAX_HYDRATE_SCROLLBACK_ENTRIES);
        if skip > 0 {
            self.pending_scrollback
                .extend(render_entry_compact_with_opts(
                    &TranscriptEntry::Notice {
                        text: format!("exited fullscreen ({skip} earlier entries omitted)"),
                        is_error: false,
                    },
                    width,
                    &self.theme,
                    false,
                    md_opts,
                ));
        }
        for entry in unsynced.iter().skip(skip) {
            self.pending_scrollback
                .extend(render_entry_compact_with_opts(
                    entry,
                    width,
                    &self.theme,
                    self.show_live_thinking,
                    md_opts,
                ));
        }
        self.pending_md_flush_width = None;
        if !self.turn.markdown.full_markdown().is_empty() {
            let committed =
                self.turn
                    .markdown
                    .take_committed_lines_with_opts(width, &self.theme, md_opts);
            self.pending_scrollback.extend(committed);
        }
        self.fullscreen.clear_selection();
        self.fullscreen.close_prompt_rail();
        self.fullscreen.inline_synced_entries = entries.len();
        self.screen_mode = ScreenMode::Inline;
        vec![TuiAction::LeaveFullscreen]
    }

    /// 设置活跃后台 Shell 任务数量与可选状态栏摘要。
    pub fn set_bg_jobs(&mut self, count: usize, summary: Option<String>) {
        self.bg_job_count = count;
        self.bg_jobs_summary = summary;
    }

    /// 按 [`ThemeConfig`] 动态切换配色调色板并失效所有渲染缓存。
    pub fn set_theme_config(&mut self, cfg: &ThemeConfig) {
        self.theme = ThemePalette::from_config(cfg, self.config.use_color);
        self.fullscreen.invalidate_cache();
    }

    /// 动态更新渐进式工具展开配置并刷新全屏视觉行缓存（保留用户已展开项）。
    pub fn set_expand_config(&mut self, cfg: ExpandConfig) {
        self.expand_config = cfg;
        self.fullscreen.invalidate_rendered_lines();
    }

    /// 打开 Stage 2 `ToolInspector` 抽屉并聚焦指定 `TranscriptLog` 条目索引。
    pub fn open_tool_inspector(&mut self, entry_idx: usize) {
        if self.transcript.entries().get(entry_idx).is_some() {
            let mut insp = ToolInspectorOverlayState::new(entry_idx, &self.transcript);
            insp.transcript_generation = self.transcript_generation;
            self.open_overlay(ActiveOverlay::ToolInspector(insp));
        }
    }

    /// 打开 Stage 2 `ToolInspector` 抽屉并聚焦最新一条可展开条目（`Ctrl+O` 触发，Inline 与 Fullscreen 通用）。
    pub fn open_latest_tool_inspector(&mut self) -> bool {
        let Some(entry_idx) = self
            .transcript
            .entries()
            .iter()
            .enumerate()
            .rev()
            .find(|(_, e)| e.is_expandable())
            .map(|(idx, _)| idx)
        else {
            return false;
        };
        self.open_tool_inspector(entry_idx);
        true
    }

    /// 标记新提示词已发出等待运行时启动 Turn，并锚定本轮起始墙钟防止闪现陈旧耗时。
    pub fn mark_turn_pending(&mut self) {
        self.turn_pending = true;
        self.turn.started_ms = self.elapsed_ms;
    }

    /// 当前状态是否需要接收 `MouseEventKind::Moved` 悬停事件（仅在展开侧边输入导览栏时为 `true`）。
    pub fn wants_mouse_move(&self) -> bool {
        self.is_fullscreen()
            && self.overlay.is_none()
            && self.mouse_scroll_enabled
            && self.fullscreen.wants_mouse_move()
    }

    /// 处理鼠标事件（滚轮与点击展开），触发重绘时返回 `true`。
    pub fn handle_mouse(&mut self, mouse: MouseEvent, width: u16, height: u16) -> bool {
        self.handle_mouse_with_actions(mouse, width, height).0
    }

    /// 处理鼠标事件并返回 `(是否需要重绘, 触发的 TuiAction 列表)`。
    pub fn handle_mouse_with_actions(
        &mut self,
        mouse: MouseEvent,
        width: u16,
        _height: u16,
    ) -> (bool, Vec<TuiAction>) {
        // 1. 模态浮窗：仅在 /fullscreen 且开启鼠标捕获时响应滚轮，审批/详情抽屉额外支持点击交互
        if self.overlay.is_some() {
            if self.is_fullscreen() && self.mouse_scroll_enabled {
                if matches!(self.overlay, Some(ActiveOverlay::Approval(_))) {
                    return self.handle_approval_mouse(mouse, width);
                }
                if matches!(self.overlay, Some(ActiveOverlay::ToolInspector(_))) {
                    return self.handle_inspector_mouse(mouse);
                }
                return self.handle_overlay_mouse_scroll(mouse);
            }
            return (false, Vec::new());
        }

        if !self.is_fullscreen() || self.overlay.is_some() || !self.mouse_scroll_enabled {
            return (false, Vec::new());
        }

        match self.fullscreen.handle_mouse_with_config(
            mouse,
            &self.transcript,
            &self.theme,
            &self.expand_config,
            self.elapsed_ms,
        ) {
            FullscreenMouseOutcome::None => (false, Vec::new()),
            FullscreenMouseOutcome::Redraw => (true, Vec::new()),
            FullscreenMouseOutcome::ToggleLiveThinking => {
                self.show_live_thinking = !self.show_live_thinking;
                (true, Vec::new())
            }
            FullscreenMouseOutcome::Copied(text) => (true, self.trigger_copy(text)),
            FullscreenMouseOutcome::CopiedWithLabel { text, label } => {
                (true, self.trigger_copy_with_label(text, label))
            }
            FullscreenMouseOutcome::OpenInspector(entry_idx) => {
                self.open_tool_inspector(entry_idx);
                (true, Vec::new())
            }
            FullscreenMouseOutcome::Toast(msg) => {
                self.copy_toast = Some((msg, self.tick_count.saturating_add(25)));
                (true, Vec::new())
            }
        }
    }

    fn handle_inspector_mouse(&mut self, mouse: MouseEvent) -> (bool, Vec<TuiAction>) {
        let Some(ActiveOverlay::ToolInspector(mut insp)) = self.overlay.take() else {
            return (false, Vec::new());
        };
        insp.transcript_generation = self.transcript_generation;
        let (changed, keep, acts) = insp.handle_mouse(mouse, &self.transcript);
        if let Some((ref msg, false)) = insp.status_msg
            && acts
                .iter()
                .any(|a| matches!(a, TuiAction::CopyToClipboard(_)))
        {
            self.copy_toast = Some((msg.clone(), self.tick_count.saturating_add(25)));
        }
        if keep {
            self.overlay = Some(ActiveOverlay::ToolInspector(insp));
        }
        (changed || !keep, acts)
    }

    fn handle_approval_mouse(&mut self, mouse: MouseEvent, width: u16) -> (bool, Vec<TuiAction>) {
        let Some(ActiveOverlay::Approval(app)) = self.overlay.take() else {
            return (false, Vec::new());
        };
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                let changed = app.scroll_preview(-3);
                self.overlay = Some(ActiveOverlay::Approval(app));
                (changed, Vec::new())
            }
            MouseEventKind::ScrollDown => {
                let changed = app.scroll_preview(3);
                self.overlay = Some(ActiveOverlay::Approval(app));
                (changed, Vec::new())
            }
            MouseEventKind::Down(MouseButton::Left) if !app.editing_reason => {
                if let Some(choice_idx) = app.hit_test_option(mouse.column, mouse.row) {
                    let hotkeys_locked = self.tick_count < app.hotkeys_armed_after_tick;
                    if hotkeys_locked && choice_idx != 3 {
                        self.overlay = Some(ActiveOverlay::Approval(app));
                        return (false, Vec::new());
                    }
                    let acts = self.apply_approval_choice(app, choice_idx, width);
                    return (true, acts);
                }
                self.overlay = Some(ActiveOverlay::Approval(app));
                (false, Vec::new())
            }
            _ => {
                self.overlay = Some(ActiveOverlay::Approval(app));
                (false, Vec::new())
            }
        }
    }

    fn handle_overlay_mouse_scroll(&mut self, mouse: MouseEvent) -> (bool, Vec<TuiAction>) {
        let up = match mouse.kind {
            MouseEventKind::ScrollUp => true,
            MouseEventKind::ScrollDown => false,
            _ => return (false, Vec::new()),
        };
        let Some(overlay) = &mut self.overlay else {
            return (false, Vec::new());
        };
        let changed = match overlay {
            ActiveOverlay::ModelPicker(mp) => {
                if up {
                    mp.picker.select_prev();
                } else {
                    mp.picker.select_next();
                }
                !mp.picker.filtered.is_empty()
            }
            ActiveOverlay::SessionPicker(sp) => {
                if up {
                    sp.picker.select_prev();
                } else {
                    sp.picker.select_next();
                }
                !sp.picker.filtered.is_empty()
            }
            ActiveOverlay::ApproverPicker(p) => {
                if up {
                    p.select_prev();
                } else {
                    p.select_next();
                }
                !p.filtered.is_empty()
            }
            ActiveOverlay::RewindPicker(p) => {
                if up {
                    p.select_prev();
                } else {
                    p.select_next();
                }
                !p.filtered.is_empty()
            }
            ActiveOverlay::Auth(auth) => auth.handle_mouse_scroll(up),
            ActiveOverlay::Settings(settings) => settings.handle_mouse_scroll(up),
            ActiveOverlay::StatusBar(sb) => sb.handle_mouse_scroll(up),
            ActiveOverlay::Doctor(doctor) => doctor.handle_mouse_scroll(up),
            ActiveOverlay::QuickSelect(q) => q.handle_mouse_scroll(up),
            ActiveOverlay::UserQuestion(q) => q.handle_mouse_scroll(up),
            ActiveOverlay::Help { scroll } => {
                let prev = *scroll;
                if up {
                    *scroll = scroll.saturating_sub(3);
                } else {
                    *scroll = scroll.saturating_add(3);
                }
                *scroll != prev
            }
            ActiveOverlay::Approval(_) | ActiveOverlay::ToolInspector(_) => false,
        };
        (changed, Vec::new())
    }

    /// 是否需要后台 80ms 动画时钟（空闲时返回 `false`，保证零 CPU 占用）。
    pub const fn needs_animation_tick(&self) -> bool {
        self.is_busy()
            || self.compacting
            || self.bg_activity.is_some()
            || matches!(&self.overlay, Some(ActiveOverlay::Auth(a)) if a.is_probing())
            || self.ctrl_c_arm_until_tick.is_some()
            || self.esc_arm_until_tick.is_some()
            || self.copy_toast.is_some()
    }

    /// 返回当前尚未过期的剪贴板复制提示文本（供输入区顶部边框显示）。
    pub fn active_copy_notice(&self) -> Option<&str> {
        self.copy_toast
            .as_ref()
            .filter(|(_, until)| self.tick_count <= *until)
            .map(|(msg, _)| msg.as_str())
    }

    pub(crate) fn trigger_copy(&mut self, text: String) -> Vec<TuiAction> {
        let line_count = text.lines().count().max(1);
        let label = if text.contains('\n') {
            if line_count == 1 {
                "Copied 1 line".to_owned()
            } else {
                format!("Copied {line_count} lines")
            }
        } else {
            format!("Copied {} chars", text.chars().count())
        };
        self.copy_toast = Some((label, self.tick_count.saturating_add(25)));
        vec![TuiAction::CopyToClipboard(text)]
    }

    pub(crate) fn trigger_copy_with_label(
        &mut self,
        text: String,
        label: String,
    ) -> Vec<TuiAction> {
        self.copy_toast = Some((label, self.tick_count.saturating_add(25)));
        vec![TuiAction::CopyToClipboard(text)]
    }

    pub(super) fn open_overlay(&mut self, overlay: ActiveOverlay) {
        self.fullscreen.clear_selection();
        self.fullscreen.close_prompt_rail();
        self.overlay = Some(overlay);
    }

    /// 是否正处于双击 `Ctrl+C` 退出确认窗口内。
    pub fn ctrl_c_armed(&self) -> bool {
        self.ctrl_c_arm_until_tick
            .is_some_and(|until| self.tick_count <= until)
    }

    /// 是否正处于双击 `Esc` 回退确认窗口内。
    pub fn esc_armed(&self) -> bool {
        self.esc_arm_until_tick
            .is_some_and(|until| self.tick_count <= until)
    }

    /// 推进一帧确定性 80ms 动画时钟并清理过期双击提示状态。
    pub fn tick(&mut self) {
        self.elapsed_ms = self.elapsed_ms.saturating_add(80);
        self.advance_tick_frame();
    }

    /// 按真实墙钟差值（毫秒）推进时钟并按 80ms 周期 O(1) 步进动画帧；跨过至少一帧时返回 `true`。
    pub fn advance_clock(&mut self, delta_ms: u64) -> bool {
        if delta_ms == 0 {
            return false;
        }
        self.elapsed_ms = self.elapsed_ms.saturating_add(delta_ms);
        self.clock_rem_ms = self.clock_rem_ms.saturating_add(delta_ms);
        let steps = self.clock_rem_ms / 80;
        self.clock_rem_ms %= 80;
        if steps == 0 {
            return false;
        }
        self.tick_count = self.tick_count.saturating_add(steps);
        self.expire_armed_shortcuts();
        true
    }

    fn advance_tick_frame(&mut self) {
        self.tick_count = self.tick_count.saturating_add(1);
        self.expire_armed_shortcuts();
    }

    fn expire_armed_shortcuts(&mut self) {
        if self
            .ctrl_c_arm_until_tick
            .is_some_and(|until| self.tick_count > until)
        {
            self.ctrl_c_arm_until_tick = None;
        }
        if self
            .esc_arm_until_tick
            .is_some_and(|until| self.tick_count > until)
        {
            self.esc_arm_until_tick = None;
        }
        if self
            .copy_toast
            .as_ref()
            .is_some_and(|(_, until)| self.tick_count > *until)
        {
            self.copy_toast = None;
        }
    }

    /// 将批处理期间延迟累积的已定型 Markdown 行一次性刷入待写入 Scrollback 队列。
    pub fn flush_streaming_markdown_scrollback(&mut self, width: u16) {
        self.pending_md_flush_width = None;
        if !self.emits_inline_scrollback() || self.turn.markdown.full_markdown().is_empty() {
            return;
        }
        let opts = self.md_opts();
        let committed = self
            .turn
            .markdown
            .take_committed_lines_with_opts(width, &self.theme, opts);
        #[cfg(test)]
        {
            self.md_scrollback_flush_count = self.md_scrollback_flush_count.saturating_add(1);
        }
        self.pending_scrollback.extend(committed);
    }

    /// 取出全部待写入原生 Scrollback 的渲染行（自动执行一次延迟流式 Markdown 批末刷新）。
    pub fn take_pending_scrollback(&mut self) -> Vec<ratatui::text::Line<'static>> {
        if let Some(width) = self.pending_md_flush_width.take() {
            self.flush_streaming_markdown_scrollback(width);
        }
        if self.emits_inline_scrollback() {
            if self.turn.turn_id.is_some()
                && self.pending_scrollback.len() > self.turn.step_pending_scrollback_watermark
            {
                self.turn.step_scrollback_flushed = true;
            }
            self.turn.step_pending_scrollback_watermark = 0;
            self.fullscreen.inline_synced_entries = self.transcript.entries().len();
        }
        std::mem::take(&mut self.pending_scrollback)
    }

    /// 返回当前斜杠命令的内联灰字参数提示。
    pub fn inline_slash_hint(&self) -> Option<String> {
        let trimmed = self.composer.text().trim_start();
        let after = trimmed.strip_prefix('/')?;
        if after.contains('\n') {
            return None;
        }
        if !after.contains(char::is_whitespace) {
            let key = after.to_ascii_lowercase();
            let cmd = self
                .commands
                .iter()
                .find(|c| c.name == key || c.aliases.iter().any(|a| a == &key))?;
            return Some(match &cmd.arg_hint {
                Some(h) => format!(" {h} — {}", cmd.summary),
                None => format!(" — {}", cmd.summary),
            });
        }
        let (name, rest) = after.split_once(char::is_whitespace)?;
        if !rest.trim().is_empty() {
            return None;
        }
        let key = name.to_ascii_lowercase();
        let cmd = self
            .commands
            .iter()
            .find(|c| c.name == key || c.aliases.iter().any(|a| a == &key))?;
        cmd.arg_hint.clone()
    }

    /// 处理 Bracketed Paste 事件。
    pub fn handle_paste(&mut self, raw: &str) {
        if let Some(overlay) = &mut self.overlay {
            handle_overlay_paste(overlay, raw, &self.config.workspace_path, &self.transcript);
            return;
        }
        self.fullscreen.clear_selection();
        self.composer.handle_paste(raw);
        self.refresh_autocomplete();
    }
}
