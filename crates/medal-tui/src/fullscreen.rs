//! 交互式全屏工作区（`/fullscreen`）：按条目增量缓存可滚动对话区、原地点击展开、拖拽/双三击选区复制与统一底部停靠区。

use std::collections::{BTreeMap, BTreeSet};

use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
use medal_protocol::ToolCallId;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use unicode_segmentation::UnicodeSegmentation;

use crate::markdown::{IncrementalMarkdownCache, MarkdownRenderOptions};
use crate::state::{ScreenMode, TuiState};
use crate::status_bar::{StatusBarView, desired_status_bar_height, render_status_bar};
use crate::theme::ThemePalette;
use crate::transcript::{
    EntryClickAction, ExpandConfig, InlineHitZone, ToolExpandLevel, TranscriptEntry, TranscriptLog,
    render_entry_progressive,
};
use crate::widgets::{
    has_active_todos, has_status_strip, push_streaming_thinking_lines,
    push_streaming_tool_call_lines, push_streaming_tools_lines_with_owners, render_active_area,
    render_queue_strip, render_status_strip, render_todo_strip,
};
use crate::wrap::{
    VisualLineMeta, display_width, grapheme_display_width, rewrap_visual_line_with_hit_zones,
    rewrap_visual_line_with_meta, truncate_line_to_width, truncate_str_to_width,
    wrap_line_with_meta,
};

const DOUBLE_CLICK_MS: u64 = 450;

mod layout;
mod prompt_rail;
mod scroll;
mod selection;
#[cfg(test)]
mod tests;
pub use layout::render_fullscreen_workspace;
#[cfg(test)]
use layout::render_transcript_pane_indexed;
pub(crate) use layout::status_bar_view_from_state;
use prompt_rail::{PromptRailState, RailScrubState, ScrollbarDragState, ScrollbarGeometry};
use selection::apply_selection_highlight;
pub use selection::{TextPoint, TextSelection};
/// `/fullscreen` 历史对话区处理鼠标交互后的状态归约结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FullscreenMouseOutcome {
    /// 无需重绘，也无外部副作用。
    None,
    /// 仅需重绘视图（滚动、折叠/展开或清除/扩展选区高亮）。
    Redraw,
    /// 点击了正在流式生成的思考标题行，需要切换 `show_live_thinking`。
    ToggleLiveThinking,
    /// 完成了文本选中并提取出待写入剪贴板的干净文本。
    Copied(String),
    /// 点击了内联 `[Copy cmd]` / `[Copy output]` 胶囊，携带待复制文本与明确提示文案。
    CopiedWithLabel {
        /// 待写入剪贴板的原始文本。
        text: String,
        /// 面向用户的回执提示语。
        label: String,
    },
    /// 点击了 `[Inspect]` / `[Open Drawer]` 胶囊，需打开 Stage 2 `ToolInspector` 聚焦指定条目。
    OpenInspector(usize),
    /// 显示简短的状态轻提示（如空会话双击滚动条时提示暂无用户输入）。
    Toast(String),
}

/// `/fullscreen` 下键盘 `Alt+E` 展开/收起可见条目的归约结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullscreenExpandOutcome {
    /// 当前无可用可展开条目。
    None,
    /// 切换了一个历史条目或活跃工具进度的展开状态。
    ToggledEntry,
    /// 当前焦点位于实时 Thinking 预览，需要翻转 `show_live_thinking`。
    ToggleLiveThinking,
}

#[derive(Debug, Clone)]
struct CachedFsEntry {
    entry_idx: usize,
    expandable: bool,
    expand_level: ToolExpandLevel,
    start_line: usize,
    end_line: usize,
    lines: Vec<Line<'static>>,
    meta: Vec<VisualLineMeta>,
    hit_zones: Vec<InlineHitZone>,
}

#[derive(Debug, Clone)]
struct TranscriptLineCache {
    transcript_revision: u64,
    entry_count: usize,
    width: u16,
    show_live_thinking: bool,
    markdown_line_numbers: bool,
    theme_key: u64,
    expand_config: ExpandConfig,
    entries: Vec<CachedFsEntry>,
    total_lines: usize,
}

impl TranscriptLineCache {
    fn line_with_meta(&self, global_row: usize) -> Option<(&Line<'static>, VisualLineMeta)> {
        if global_row >= self.total_lines || self.entries.is_empty() {
            return None;
        }
        let pos = self.entries.partition_point(|e| e.end_line <= global_row);
        let item = self.entries.get(pos)?;
        let rel = global_row.checked_sub(item.start_line)?;
        let line = item.lines.get(rel)?;
        let meta = item.meta.get(rel).copied().unwrap_or_default();
        Some((line, meta))
    }

    fn entry_at_row(&self, global_row: usize) -> Option<&CachedFsEntry> {
        if global_row >= self.total_lines || self.entries.is_empty() {
            return None;
        }
        let pos = self.entries.partition_point(|e| e.end_line <= global_row);
        self.entries.get(pos)
    }

    fn rebuild_offsets(&mut self) {
        let mut cursor = 0usize;
        for item in &mut self.entries {
            item.start_line = cursor;
            cursor = cursor.saturating_add(item.lines.len());
            item.end_line = cursor;
        }
        self.total_lines = cursor;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScrollbarClickRecord {
    elapsed_ms: u64,
    row: u16,
    pre_scroll: usize,
    pre_follow_tail: bool,
    clicked_track: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PointerPressState {
    anchor: TextPoint,
    dragged: bool,
    had_selection: bool,
}

/// `/fullscreen` 交互式全屏工作区的滚动、原地展开、文本选择与增量行缓存状态。
#[derive(Debug, Clone)]
pub struct FullscreenState {
    /// 当前对话区顶部滚动偏移（Visual Line 下标）。
    pub scroll: usize,
    /// 是否自动贴底跟随最新输出。
    pub follow_tail: bool,
    /// 上一次渲染的总视觉行数。
    pub last_total_lines: usize,
    /// 上一次对话区可视高度。
    pub last_pane_height: usize,
    /// 在 `/fullscreen` 对话区中按条目索引记录的渐进展开层级（缺省为 `Collapsed`）。
    pub expanded_entries: BTreeMap<usize, ToolExpandLevel>,
    /// 当前文档锚定文本选区（用于高亮显示与剪贴板复制）。
    pub selection: Option<TextSelection>,
    /// 切换到全屏时刻已经刷入 Inline Scrollback 的条目数（退出回 Inline 时增量补刷）。
    pub(crate) inline_synced_entries: usize,
    /// 当前处于原地命令+进度预览态的单个运行中工具 ID 集合。
    pub expanded_live_tools: BTreeSet<ToolCallId>,
    last_pane_rect: Rect,
    scroll_hint_rect: Rect,
    scrollbar_geom: Option<ScrollbarGeometry>,
    scrollbar_drag: Option<ScrollbarDragState>,
    last_scrollbar_click: Option<ScrollbarClickRecord>,
    prompt_rail: PromptRailState,
    line_cache: Option<TranscriptLineCache>,
    streaming_cache: IncrementalMarkdownCache,
    last_thinking_lines: Vec<Line<'static>>,
    last_thinking_meta: Vec<VisualLineMeta>,
    last_tools_lines: Vec<Line<'static>>,
    last_tools_meta: Vec<VisualLineMeta>,
    last_tools_row_owners: Vec<(Option<ToolCallId>, bool)>,
    press: Option<PointerPressState>,
    last_click: Option<(u64, u16, u16, u8)>,
}

impl Default for FullscreenState {
    fn default() -> Self {
        Self {
            scroll: 0,
            follow_tail: true,
            last_total_lines: 0,
            last_pane_height: 0,
            expanded_entries: BTreeMap::new(),
            selection: None,
            inline_synced_entries: 0,
            expanded_live_tools: BTreeSet::new(),
            last_pane_rect: Rect::ZERO,
            scroll_hint_rect: Rect::ZERO,
            scrollbar_geom: None,
            scrollbar_drag: None,
            last_scrollbar_click: None,
            prompt_rail: PromptRailState::default(),
            line_cache: None,
            streaming_cache: IncrementalMarkdownCache::default(),
            last_thinking_lines: Vec::new(),
            last_thinking_meta: Vec::new(),
            last_tools_lines: Vec::new(),
            last_tools_meta: Vec::new(),
            last_tools_row_owners: Vec::new(),
            press: None,
            last_click: None,
        }
    }
}

impl FullscreenState {
    /// 当前侧边输入横条导览栏是否处于展开状态。
    pub const fn is_prompt_rail_open(&self) -> bool {
        self.prompt_rail.open
    }

    /// 是否需要接收终端 `MouseEventKind::Moved` 悬停移动事件。
    pub const fn wants_mouse_move(&self) -> bool {
        self.prompt_rail.open
    }

    /// 收起侧边输入横条导览栏；若原本处于展开态则返回 `true`。
    pub fn close_prompt_rail(&mut self) -> bool {
        self.prompt_rail.close()
    }

    /// 清空已缓存的历史视觉行与选区（例如会话切换或 `/rewind` 后调用）。
    pub fn invalidate_cache(&mut self) {
        self.expanded_entries.clear();
        self.expanded_live_tools.clear();
        self.prompt_rail.close();
        self.invalidate_rendered_lines();
    }

    /// 仅清空已缓存视觉行与选区，保留用户的条目展开状态（供切换行号等渲染偏好时调用）。
    pub fn invalidate_rendered_lines(&mut self) {
        self.scroll_hint_rect = Rect::ZERO;
        self.scrollbar_geom = None;
        self.scrollbar_drag = None;
        self.last_scrollbar_click = None;
        self.prompt_rail.reset_transient();
        self.line_cache = None;
        self.streaming_cache.clear();
        self.last_thinking_lines.clear();
        self.last_thinking_meta.clear();
        self.last_tools_lines.clear();
        self.last_tools_meta.clear();
        self.last_tools_row_owners.clear();
        self.selection = None;
        self.press = None;
        self.last_click = None;
    }

    pub(crate) fn invalidate_streaming_cache(&mut self) {
        self.streaming_cache.clear();
        self.last_thinking_lines.clear();
        self.last_thinking_meta.clear();
        self.last_tools_lines.clear();
        self.last_tools_meta.clear();
        self.last_tools_row_owners.clear();
        let history_len = self.line_cache.as_ref().map_or(0, |c| c.total_lines);
        if let Some(sel) = self.selection {
            let (_, end) = sel.normalized();
            if end.row >= history_len {
                self.selection = None;
                self.press = None;
            }
        }
    }

    /// 处理 `/fullscreen` 历史对话区内的鼠标事件（滚轮、拖拽选区自动滚动、双/三击选词选行、原地渐进点击展开）。
    pub fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        transcript: &TranscriptLog,
        theme: &ThemePalette,
        elapsed_ms: u64,
    ) -> FullscreenMouseOutcome {
        self.handle_mouse_with_config(
            mouse,
            transcript,
            theme,
            &ExpandConfig::default(),
            elapsed_ms,
        )
    }

    /// 按指定 [`ExpandConfig`] 处理 `/fullscreen` 历史对话区内的鼠标事件。
    pub fn handle_mouse_with_config(
        &mut self,
        mouse: MouseEvent,
        transcript: &TranscriptLog,
        theme: &ThemePalette,
        expand_cfg: &ExpandConfig,
        elapsed_ms: u64,
    ) -> FullscreenMouseOutcome {
        match mouse.kind {
            MouseEventKind::Moved => self.handle_mouse_move(mouse),
            MouseEventKind::ScrollUp => self.handle_wheel_scroll(mouse, true),
            MouseEventKind::ScrollDown => self.handle_wheel_scroll(mouse, false),
            MouseEventKind::Down(MouseButton::Left) => self.handle_left_down(mouse, elapsed_ms),
            MouseEventKind::Drag(MouseButton::Left) => self.handle_left_drag(mouse),
            MouseEventKind::Up(MouseButton::Left) => {
                self.handle_left_up(mouse, transcript, theme, expand_cfg, elapsed_ms)
            }
            _ => FullscreenMouseOutcome::None,
        }
    }

    fn handle_mouse_move(&mut self, mouse: MouseEvent) -> FullscreenMouseOutcome {
        if !self.prompt_rail.open {
            return FullscreenMouseOutcome::None;
        }
        let pos = (mouse.column, mouse.row).into();
        if self.prompt_rail.rail_rect.contains(pos) {
            let next = self.prompt_rail.slot_at_row(mouse.row);
            if next != self.prompt_rail.hovered_idx {
                self.prompt_rail.hovered_idx = next;
                return FullscreenMouseOutcome::Redraw;
            }
            return FullscreenMouseOutcome::None;
        }
        if self
            .prompt_rail
            .preview_hover_contains(mouse.column, mouse.row)
        {
            return FullscreenMouseOutcome::None;
        }
        if self.prompt_rail.hovered_idx.take().is_some() {
            FullscreenMouseOutcome::Redraw
        } else {
            FullscreenMouseOutcome::None
        }
    }

    fn handle_wheel_scroll(&mut self, mouse: MouseEvent, up: bool) -> FullscreenMouseOutcome {
        self.last_click = None;
        self.last_scrollbar_click = None;
        if self.prompt_rail.open
            && self
                .prompt_rail
                .rail_rect
                .contains((mouse.column, mouse.row).into())
        {
            if self.prompt_rail.scroll_rail(up, 2) {
                self.prompt_rail.sync_hover_after_rail_scroll(mouse.row, up);
                return FullscreenMouseOutcome::Redraw;
            }
            return FullscreenMouseOutcome::None;
        }
        if up {
            self.scroll_up(3);
        } else {
            self.scroll_down(3);
        }
        let pane = self.last_pane_rect;
        if let Some(sel) = &mut self.selection
            && sel.dragging
            && pane.width > 0
            && pane.height > 0
            && self.last_total_lines > 0
        {
            sel.head = TextPoint {
                row: self
                    .scroll
                    .saturating_add(
                        usize::from(mouse.row.saturating_sub(pane.y))
                            .min(usize::from(pane.height.saturating_sub(1))),
                    )
                    .min(self.last_total_lines.saturating_sub(1)),
                col: mouse
                    .column
                    .saturating_sub(pane.x)
                    .min(pane.width.saturating_sub(1)),
            };
        }
        FullscreenMouseOutcome::Redraw
    }

    fn handle_left_down(&mut self, mouse: MouseEvent, elapsed_ms: u64) -> FullscreenMouseOutcome {
        // 仅在此处按下时跳转，拖选历史后在提示上松开仍按原逻辑复制。
        if !self.follow_tail
            && self
                .scroll_hint_rect
                .contains((mouse.column, mouse.row).into())
        {
            self.clear_selection();
            self.last_click = None;
            self.last_scrollbar_click = None;
            self.jump_bottom();
            return FullscreenMouseOutcome::Redraw;
        }
        if self.prompt_rail.open {
            return self.handle_prompt_rail_left_down(mouse, elapsed_ms);
        }
        if let Some(geom) = self.scrollbar_geom
            && geom.contains(mouse.column, mouse.row)
        {
            return self.handle_scrollbar_left_down(geom, mouse.row);
        }
        self.last_scrollbar_click = None;
        let pane = self.last_pane_rect;
        let in_pane = pane.width > 0
            && pane.height > 0
            && mouse.column >= pane.x
            && mouse.column < pane.x.saturating_add(pane.width)
            && mouse.row >= pane.y
            && mouse.row < pane.y.saturating_add(pane.height);
        if !in_pane || self.last_total_lines == 0 {
            return if self.clear_selection() {
                FullscreenMouseOutcome::Redraw
            } else {
                FullscreenMouseOutcome::None
            };
        }
        let pt = self.point_for_clamped_pointer(mouse.column, mouse.row);
        let had_selection = self.selection.take().is_some();
        self.press = Some(PointerPressState {
            anchor: pt,
            dragged: false,
            had_selection,
        });
        if had_selection {
            FullscreenMouseOutcome::Redraw
        } else {
            FullscreenMouseOutcome::None
        }
    }

    fn handle_scrollbar_left_down(
        &mut self,
        geom: ScrollbarGeometry,
        row: u16,
    ) -> FullscreenMouseOutcome {
        self.clear_selection();
        self.last_click = None;
        let pre_click_scroll = self.scroll;
        let pre_click_follow_tail = self.follow_tail;
        let rel_row = geom.rel_row_clamped(row);
        let (grab_offset, clicked_track) = if geom.is_scrollable() {
            if geom.hits_thumb(rel_row) {
                (rel_row.saturating_sub(geom.thumb_top), false)
            } else {
                let target = geom.scroll_for_track_click(rel_row);
                self.scroll_to(target);
                (geom.thumb_h / 2, true)
            }
        } else {
            (0, false)
        };
        self.scrollbar_drag = Some(ScrollbarDragState {
            grab_offset,
            dragged: false,
            clicked_track,
            pre_click_scroll,
            pre_click_follow_tail,
            press_row: row,
        });
        FullscreenMouseOutcome::Redraw
    }

    fn handle_prompt_rail_left_down(
        &mut self,
        mouse: MouseEvent,
        elapsed_ms: u64,
    ) -> FullscreenMouseOutcome {
        let pos = (mouse.column, mouse.row).into();
        if self.prompt_rail.rail_rect.contains(pos) {
            self.clear_selection();
            self.last_click = None;
            if self.prompt_rail.has_overflow_arrows {
                if mouse.row == self.prompt_rail.rail_rect.y {
                    self.prompt_rail.last_rail_click = None;
                    if self.prompt_rail.scroll_rail(true, 3) {
                        self.prompt_rail
                            .sync_hover_after_rail_scroll(mouse.row, true);
                    }
                    return FullscreenMouseOutcome::Redraw;
                }
                if mouse.row == self.prompt_rail.rail_rect.bottom().saturating_sub(1) {
                    self.prompt_rail.last_rail_click = None;
                    if self.prompt_rail.scroll_rail(false, 3) {
                        self.prompt_rail
                            .sync_hover_after_rail_scroll(mouse.row, false);
                    }
                    return FullscreenMouseOutcome::Redraw;
                }
            }
            if let Some((prev_ms, prev_row)) = self.prompt_rail.last_rail_click
                && elapsed_ms.saturating_sub(prev_ms) <= DOUBLE_CLICK_MS
                && prev_row.abs_diff(mouse.row) <= 1
            {
                self.prompt_rail.close();
                return FullscreenMouseOutcome::Redraw;
            }
            self.prompt_rail.scrub = RailScrubState::Pressed;
            self.prompt_rail.hovered_idx = self.prompt_rail.slot_at_row_clamped(mouse.row);
            return FullscreenMouseOutcome::Redraw;
        }
        if self.prompt_rail.preview_rect.contains(pos) {
            self.prompt_rail.last_rail_click = None;
            if let Some(idx) = self.prompt_rail.hovered_idx
                && let Some(entry) = self.prompt_rail.entries.get(idx).copied()
            {
                self.scroll_to(entry.start_line);
                return FullscreenMouseOutcome::Redraw;
            }
            return FullscreenMouseOutcome::None;
        }
        self.prompt_rail.close();
        FullscreenMouseOutcome::Redraw
    }

    fn open_prompt_rail(&mut self, transcript: &TranscriptLog) -> FullscreenMouseOutcome {
        self.prompt_rail.sync_entries(
            self.line_cache.as_ref(),
            transcript,
            self.scroll,
            self.last_pane_height,
        );
        if self.prompt_rail.entries.is_empty() {
            return FullscreenMouseOutcome::Toast("No user prompts yet".to_owned());
        }
        self.prompt_rail.open = true;
        self.prompt_rail.scrub = RailScrubState::Idle;
        self.prompt_rail.last_rail_click = None;
        let initial = self
            .prompt_rail
            .active_idx
            .unwrap_or_else(|| self.prompt_rail.entries.len().saturating_sub(1));
        self.prompt_rail.hovered_idx = Some(initial);
        let approx_cap = self.last_pane_height.saturating_sub(2).max(1);
        self.prompt_rail.ensure_index_visible(initial, approx_cap);
        FullscreenMouseOutcome::Redraw
    }

    fn handle_prompt_rail_drag(&mut self, mouse: MouseEvent) -> FullscreenMouseOutcome {
        if self.prompt_rail.has_overflow_arrows {
            if mouse.row <= self.prompt_rail.rail_rect.y && self.prompt_rail.scroll_rail(true, 1) {
                self.prompt_rail.hovered_idx = Some(self.prompt_rail.rail_scroll);
                self.prompt_rail.scrub = RailScrubState::Dragged;
                return FullscreenMouseOutcome::Redraw;
            }
            if mouse.row >= self.prompt_rail.rail_rect.bottom().saturating_sub(1)
                && self.prompt_rail.scroll_rail(false, 1)
            {
                let cap = self.prompt_rail.visible_capacity().max(1);
                let bot = self
                    .prompt_rail
                    .rail_scroll
                    .saturating_add(cap.saturating_sub(1))
                    .min(self.prompt_rail.entries.len().saturating_sub(1));
                self.prompt_rail.hovered_idx = Some(bot);
                self.prompt_rail.scrub = RailScrubState::Dragged;
                return FullscreenMouseOutcome::Redraw;
            }
        }
        let next = self.prompt_rail.slot_at_row_clamped(mouse.row);
        if next != self.prompt_rail.hovered_idx {
            self.prompt_rail.hovered_idx = next;
            self.prompt_rail.scrub = RailScrubState::Dragged;
            return FullscreenMouseOutcome::Redraw;
        }
        FullscreenMouseOutcome::None
    }

    fn handle_left_drag(&mut self, mouse: MouseEvent) -> FullscreenMouseOutcome {
        if self.prompt_rail.open && self.prompt_rail.is_scrubbing() {
            return self.handle_prompt_rail_drag(mouse);
        }
        if let Some(mut drag) = self.scrollbar_drag {
            let Some(geom) = self.scrollbar_geom else {
                return FullscreenMouseOutcome::None;
            };
            if !geom.is_scrollable() {
                return FullscreenMouseOutcome::None;
            }
            let rel_row = geom.rel_row_clamped(mouse.row);
            let target = geom.scroll_for_thumb_drag(rel_row, drag.grab_offset);
            if mouse.row != drag.press_row || target != self.scroll {
                drag.dragged = true;
            }
            self.scrollbar_drag = Some(drag);
            self.scroll_to(target);
            return FullscreenMouseOutcome::Redraw;
        }
        let Some(mut press) = self.press else {
            return FullscreenMouseOutcome::None;
        };
        let pane = self.last_pane_rect;
        if pane.width == 0 || pane.height == 0 || self.last_total_lines == 0 {
            return FullscreenMouseOutcome::None;
        }
        let head = if mouse.row < pane.y {
            self.scroll_up(1);
            TextPoint {
                row: self.scroll.min(self.last_total_lines.saturating_sub(1)),
                col: 0,
            }
        } else if mouse.row >= pane.y.saturating_add(pane.height) {
            self.scroll_down(1);
            let bottom_row = self
                .scroll
                .saturating_add(usize::from(pane.height.saturating_sub(1)))
                .min(self.last_total_lines.saturating_sub(1));
            TextPoint {
                row: bottom_row,
                col: pane.width.saturating_sub(1),
            }
        } else {
            self.point_for_clamped_pointer(mouse.column, mouse.row)
        };
        if !press.dragged && head == press.anchor {
            return FullscreenMouseOutcome::None;
        }
        self.follow_tail = false;
        press.dragged = true;
        self.press = Some(press);
        self.selection = Some(TextSelection {
            anchor: press.anchor,
            head,
            dragging: true,
        });
        FullscreenMouseOutcome::Redraw
    }

    #[allow(clippy::too_many_lines)]
    fn handle_left_up(
        &mut self,
        mouse: MouseEvent,
        transcript: &TranscriptLog,
        theme: &ThemePalette,
        expand_cfg: &ExpandConfig,
        elapsed_ms: u64,
    ) -> FullscreenMouseOutcome {
        if self.prompt_rail.open && self.prompt_rail.is_scrubbing() {
            let was_scrubbed = self.prompt_rail.scrub == RailScrubState::Dragged;
            self.prompt_rail.scrub = RailScrubState::Idle;
            self.prompt_rail.last_rail_click = (!was_scrubbed).then_some((elapsed_ms, mouse.row));
            if let Some(idx) = self.prompt_rail.hovered_idx
                && let Some(entry) = self.prompt_rail.entries.get(idx).copied()
            {
                self.scroll_to(entry.start_line);
            }
            return FullscreenMouseOutcome::Redraw;
        }
        if let Some(drag) = self.scrollbar_drag.take() {
            if drag.dragged {
                self.last_scrollbar_click = None;
                return FullscreenMouseOutcome::Redraw;
            }
            if let Some(prev) = self.last_scrollbar_click
                && elapsed_ms.saturating_sub(prev.elapsed_ms) <= DOUBLE_CLICK_MS
                && prev.row.abs_diff(mouse.row) <= 1
            {
                self.last_scrollbar_click = None;
                if prev.clicked_track || drag.clicked_track {
                    self.scroll = prev.pre_scroll;
                    self.follow_tail = prev.pre_follow_tail;
                }
                return self.open_prompt_rail(transcript);
            }
            self.last_scrollbar_click = Some(ScrollbarClickRecord {
                elapsed_ms,
                row: mouse.row,
                pre_scroll: drag.pre_click_scroll,
                pre_follow_tail: drag.pre_click_follow_tail,
                clicked_track: drag.clicked_track,
            });
            return FullscreenMouseOutcome::Redraw;
        }
        let Some(press) = self.press.take() else {
            return FullscreenMouseOutcome::None;
        };
        if press.dragged {
            self.last_click = None;
            if let Some(sel) = &mut self.selection {
                sel.dragging = false;
            }
            if let Some(text) = self.extract_selected_text(theme) {
                return FullscreenMouseOutcome::Copied(text);
            }
            self.selection = None;
            return FullscreenMouseOutcome::Redraw;
        }
        let pt = press.anchor;
        let had_prev_sel = press.had_selection;

        let click_count = if let Some((prev_ms, prev_col, prev_row, prev_count)) = self.last_click
            && elapsed_ms.saturating_sub(prev_ms) <= DOUBLE_CLICK_MS
            && prev_row == mouse.row
            && prev_col.abs_diff(mouse.column) <= if prev_count >= 2 { 2 } else { 1 }
        {
            (prev_count % 3) + 1
        } else {
            1
        };
        self.last_click = Some((elapsed_ms, mouse.column, mouse.row, click_count));

        if click_count >= 2 {
            return self.try_multi_click_select(pt, click_count, theme);
        }

        // 已有选区时单击仅负责取消选中，避免误折叠下方的工具/思考卡片
        if had_prev_sel {
            return FullscreenMouseOutcome::None;
        }

        let history_len = self.line_cache.as_ref().map_or(0, |c| c.total_lines);
        let thinking_end = history_len.saturating_add(self.last_thinking_lines.len());
        if pt.row >= history_len && pt.row < thinking_end {
            self.last_click = None;
            self.selection = None;
            self.follow_tail = false;
            return FullscreenMouseOutcome::ToggleLiveThinking;
        }
        let md_len = self
            .streaming_cache
            .committed_lines()
            .len()
            .saturating_add(self.streaming_cache.tail_lines().len());
        let tools_start = thinking_end.saturating_add(md_len);
        let tools_end = tools_start.saturating_add(self.last_tools_lines.len());
        if pt.row >= tools_start && pt.row < tools_end {
            let local_row = pt.row - tools_start;
            if let Some((Some(call_id), is_header)) =
                self.last_tools_row_owners.get(local_row).cloned()
            {
                let already_expanded = self.expanded_live_tools.contains(&call_id);
                if already_expanded && !is_header {
                    // 已展开运行中工具点击正文行不误收起，便于安全选中文本
                    return FullscreenMouseOutcome::None;
                }
                self.last_click = None;
                self.selection = None;
                self.follow_tail = false;
                if !self.expanded_live_tools.remove(&call_id) {
                    self.expanded_live_tools.insert(call_id);
                }
                return FullscreenMouseOutcome::Redraw;
            }
            return FullscreenMouseOutcome::None;
        }

        let hit = self.line_cache.as_ref().and_then(|c| {
            let e = c.entry_at_row(pt.row)?;
            let local_line = pt.row.saturating_sub(e.start_line);
            let pill_action = e
                .hit_zones
                .iter()
                .find(|hz| {
                    hz.line_offset == local_line && pt.col >= hz.col_start && pt.col < hz.col_end
                })
                .map(|hz| hz.action);
            Some((e.entry_idx, e.expandable, local_line, pill_action))
        });

        let Some((entry_idx, expandable, local_line, pill_action)) = hit else {
            return FullscreenMouseOutcome::None;
        };
        let Some(entry) = transcript.entries().get(entry_idx) else {
            return FullscreenMouseOutcome::None;
        };
        let cfg = expand_cfg.sanitized();

        // 1. 优先响应命中的内联胶囊（Pill）
        if let Some(action) = pill_action {
            self.last_click = None;
            self.selection = None;
            return match action {
                EntryClickAction::OpenDrawer => FullscreenMouseOutcome::OpenInspector(entry_idx),
                EntryClickAction::PeekMoreOutput => {
                    self.follow_tail = false;
                    let max_limit = entry.max_peek_output_limit(&cfg);
                    let next_limit = match self.expanded_entries.get(&entry_idx).copied() {
                        Some(ToolExpandLevel::Peek { output_limit }) => output_limit
                            .saturating_add(cfg.peek_output_step)
                            .min(max_limit),
                        _ => entry.initial_peek_output_limit(&cfg),
                    };
                    self.expanded_entries.insert(
                        entry_idx,
                        ToolExpandLevel::Peek {
                            output_limit: next_limit,
                        },
                    );
                    FullscreenMouseOutcome::Redraw
                }
                EntryClickAction::CopyCommand => {
                    if let Some(cmd) = entry.raw_command_text() {
                        let chars = cmd.chars().count();
                        FullscreenMouseOutcome::CopiedWithLabel {
                            text: cmd,
                            label: format!("Copied command ({chars} chars)"),
                        }
                    } else {
                        FullscreenMouseOutcome::None
                    }
                }
                EntryClickAction::CopyOutput => {
                    if let Some(out) = entry.output_copy_text() {
                        let lines = out.lines().count().max(1);
                        let label = if out.contains('\n') {
                            format!("Copied output ({lines} lines)")
                        } else {
                            format!("Copied output ({} chars)", out.chars().count())
                        };
                        FullscreenMouseOutcome::CopiedWithLabel { text: out, label }
                    } else {
                        FullscreenMouseOutcome::None
                    }
                }
                EntryClickAction::ToggleCollapse => {
                    self.follow_tail = false;
                    self.toggle_entry_level(entry_idx, entry, &cfg);
                    FullscreenMouseOutcome::Redraw
                }
            };
        }

        // 2. 点击胶囊之外的区域：安全点击策略
        //    - Collapsed：点击卡片任意位置 -> 进入 Peek
        //    - Peek：点击标题行（local_line == 0）-> 折叠回 Collapsed；点击正文行 -> 不折叠（便于安全阅读/选词）
        if expandable && entry.is_expandable() {
            let cur_level = self
                .expanded_entries
                .get(&entry_idx)
                .copied()
                .unwrap_or(ToolExpandLevel::Collapsed);
            let show_live = self
                .line_cache
                .as_ref()
                .is_some_and(|c| c.show_live_thinking);
            let visually_expanded = if matches!(entry, TranscriptEntry::Thinking { .. }) {
                show_live ^ matches!(cur_level, ToolExpandLevel::Peek { .. })
            } else {
                matches!(cur_level, ToolExpandLevel::Peek { .. })
            };

            if visually_expanded && local_line > 0 {
                return FullscreenMouseOutcome::None;
            }
            self.last_click = None;
            self.selection = None;
            self.follow_tail = false;
            self.toggle_entry_level(entry_idx, entry, &cfg);
            return FullscreenMouseOutcome::Redraw;
        }
        FullscreenMouseOutcome::None
    }

    fn toggle_entry_level(
        &mut self,
        entry_idx: usize,
        entry: &TranscriptEntry,
        cfg: &ExpandConfig,
    ) {
        if self.expanded_entries.remove(&entry_idx).is_none() {
            self.expanded_entries.insert(
                entry_idx,
                ToolExpandLevel::Peek {
                    output_limit: entry.initial_peek_output_limit(cfg),
                },
            );
        }
    }

    /// 键盘 `Alt+E` 切换当前视口内最接近底部的可展开条目（使用默认 [`ExpandConfig`]）。
    pub fn toggle_visible_expandable(
        &mut self,
        transcript: &TranscriptLog,
    ) -> FullscreenExpandOutcome {
        self.toggle_visible_expandable_with_config(transcript, &ExpandConfig::default())
    }

    /// 按指定 [`ExpandConfig`] 执行 `Alt+E` 切换当前视口内最接近底部的可展开条目或单个活跃工具。
    pub fn toggle_visible_expandable_with_config(
        &mut self,
        transcript: &TranscriptLog,
        expand_cfg: &ExpandConfig,
    ) -> FullscreenExpandOutcome {
        let cfg = expand_cfg.sanitized();
        let view_start = self.scroll;
        let view_end = view_start.saturating_add(self.last_pane_height.max(1));
        if let Some(cache) = &self.line_cache
            && let Some(entry_idx) = cache
                .entries
                .iter()
                .rev()
                .find(|e| {
                    e.expandable
                        && e.end_line > view_start
                        && e.start_line < view_end
                        && transcript
                            .entries()
                            .get(e.entry_idx)
                            .is_some_and(TranscriptEntry::is_expandable)
                })
                .map(|e| e.entry_idx)
            && let Some(entry) = transcript.entries().get(entry_idx)
        {
            self.clear_selection();
            self.last_click = None;
            self.follow_tail = false;
            self.toggle_entry_level(entry_idx, entry, &cfg);
            return FullscreenExpandOutcome::ToggledEntry;
        }

        let history_len = self.line_cache.as_ref().map_or(0, |c| c.total_lines);
        let thinking_end = history_len.saturating_add(self.last_thinking_lines.len());
        let md_len = self
            .streaming_cache
            .committed_lines()
            .len()
            .saturating_add(self.streaming_cache.tail_lines().len());
        let tools_start = thinking_end.saturating_add(md_len);
        let tools_end = tools_start.saturating_add(self.last_tools_lines.len());
        if !self.last_tools_lines.is_empty()
            && tools_end > view_start
            && tools_start < view_end
            && let Some(cid) = self
                .last_tools_row_owners
                .iter()
                .rev()
                .find_map(|(owner, _)| owner.clone())
        {
            self.clear_selection();
            self.last_click = None;
            self.follow_tail = false;
            if !self.expanded_live_tools.remove(&cid) {
                self.expanded_live_tools.insert(cid);
            }
            return FullscreenExpandOutcome::ToggledEntry;
        }
        if !self.last_thinking_lines.is_empty()
            && thinking_end > view_start
            && history_len < view_end
        {
            self.clear_selection();
            self.last_click = None;
            self.follow_tail = false;
            return FullscreenExpandOutcome::ToggleLiveThinking;
        }

        if let Some((entry_idx, entry)) = transcript
            .entries()
            .iter()
            .enumerate()
            .rev()
            .find(|(_, e)| e.is_expandable())
        {
            self.clear_selection();
            self.last_click = None;
            self.follow_tail = false;
            self.toggle_entry_level(entry_idx, entry, &cfg);
            return FullscreenExpandOutcome::ToggledEntry;
        }
        FullscreenExpandOutcome::None
    }

    fn sync_finalized_cache(
        &mut self,
        transcript: &TranscriptLog,
        body_w: u16,
        show_live_thinking: bool,
        markdown_line_numbers: bool,
        expand_config: &ExpandConfig,
        theme: &ThemePalette,
    ) {
        let state_entries = transcript.entries();
        let rev = transcript.revision();
        let theme_key = theme.cache_key();
        let compatible = self.line_cache.as_ref().is_some_and(|c| {
            c.transcript_revision == rev
                && c.width == body_w
                && c.show_live_thinking == show_live_thinking
                && c.markdown_line_numbers == markdown_line_numbers
                && c.theme_key == theme_key
                && c.expand_config == *expand_config
                && c.entry_count <= state_entries.len()
        });
        let md_opts = MarkdownRenderOptions {
            show_line_numbers: markdown_line_numbers,
        };
        if !compatible {
            let structural_change = self.line_cache.as_ref().is_some_and(|c| {
                c.transcript_revision != rev
                    || c.width != body_w
                    || c.show_live_thinking != show_live_thinking
                    || c.markdown_line_numbers != markdown_line_numbers
                    || c.expand_config != *expand_config
                    || state_entries.len() < c.entry_count
            });
            if structural_change {
                self.clear_selection();
            }
            let mut entries = Vec::with_capacity(state_entries.len());
            let mut cursor = 0usize;
            for (idx, entry) in state_entries.iter().enumerate() {
                let level = self
                    .expanded_entries
                    .get(&idx)
                    .copied()
                    .unwrap_or(ToolExpandLevel::Collapsed);
                let item = build_fs_entry(
                    idx,
                    entry,
                    body_w,
                    theme,
                    show_live_thinking,
                    level,
                    expand_config,
                    md_opts,
                    cursor,
                );
                cursor = item.end_line;
                entries.push(item);
            }
            self.line_cache = Some(TranscriptLineCache {
                transcript_revision: rev,
                entry_count: state_entries.len(),
                width: body_w,
                show_live_thinking,
                markdown_line_numbers,
                theme_key,
                expand_config: expand_config.clone(),
                entries,
                total_lines: cursor,
            });
            return;
        }

        let expanded = &self.expanded_entries;
        let clear_sel = if let Some(cache) = &mut self.line_cache {
            sync_cached_entries_incremental(
                cache,
                state_entries,
                expanded,
                body_w,
                theme,
                show_live_thinking,
                expand_config,
                md_opts,
                self.selection,
            )
        } else {
            false
        };
        if clear_sel {
            self.clear_selection();
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal incremental cache synchronization helper"
)]
fn sync_cached_entries_incremental(
    cache: &mut TranscriptLineCache,
    state_entries: &[TranscriptEntry],
    expanded: &BTreeMap<usize, ToolExpandLevel>,
    body_w: u16,
    theme: &ThemePalette,
    show_live_thinking: bool,
    expand_config: &ExpandConfig,
    md_opts: MarkdownRenderOptions,
    selection: Option<TextSelection>,
) -> bool {
    let old_total = cache.total_lines;
    let mut dirty_offsets = false;
    for item in &mut cache.entries {
        let want_level = expanded
            .get(&item.entry_idx)
            .copied()
            .unwrap_or(ToolExpandLevel::Collapsed);
        if item.expandable
            && item.expand_level != want_level
            && let Some(entry) = state_entries.get(item.entry_idx)
        {
            let rebuilt = build_fs_entry(
                item.entry_idx,
                entry,
                body_w,
                theme,
                show_live_thinking,
                want_level,
                expand_config,
                md_opts,
                0,
            );
            item.expand_level = want_level;
            item.lines = rebuilt.lines;
            item.meta = rebuilt.meta;
            item.hit_zones = rebuilt.hit_zones;
            dirty_offsets = true;
        }
    }
    let appended = cache.entry_count < state_entries.len();
    if appended {
        let mut cursor = cache.total_lines;
        for (idx, entry) in state_entries.iter().enumerate().skip(cache.entry_count) {
            let level = expanded
                .get(&idx)
                .copied()
                .unwrap_or(ToolExpandLevel::Collapsed);
            let item = build_fs_entry(
                idx,
                entry,
                body_w,
                theme,
                show_live_thinking,
                level,
                expand_config,
                md_opts,
                cursor,
            );
            cursor = item.end_line;
            cache.entries.push(item);
        }
        cache.entry_count = state_entries.len();
        cache.total_lines = cursor;
    }
    if dirty_offsets {
        cache.rebuild_offsets();
        return true;
    }
    appended && selection.is_some_and(|s| s.normalized().1.row >= old_total)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal fullscreen entry cache builder"
)]
fn build_fs_entry(
    entry_idx: usize,
    entry: &TranscriptEntry,
    body_w: u16,
    theme: &ThemePalette,
    show_live_thinking: bool,
    expand_level: ToolExpandLevel,
    expand_config: &ExpandConfig,
    md_opts: MarkdownRenderOptions,
    start_line: usize,
) -> CachedFsEntry {
    // Thinking 条目点击作为相对 show_live_thinking 的反相切换，保证在 show_live_thinking=true 时也能点收起
    let effective_show_thinking = if matches!(entry, TranscriptEntry::Thinking { .. }) {
        show_live_thinking ^ matches!(expand_level, ToolExpandLevel::Peek { .. })
    } else {
        show_live_thinking
    };
    let rendered = render_entry_progressive(
        entry,
        body_w,
        theme,
        effective_show_thinking,
        expand_level,
        true,
        expand_config,
        md_opts,
    );
    let mut lines = Vec::new();
    let mut meta = Vec::new();
    let mut hit_zones = Vec::new();
    for (logical_idx, (raw, m)) in rendered.lines.into_iter().enumerate() {
        let base_visual_row = lines.len();
        let line_hz: Vec<InlineHitZone> = rendered
            .hit_zones
            .iter()
            .copied()
            .filter(|hz| hz.line_offset == logical_idx)
            .collect();
        let (wrapped, mapped_hz) =
            rewrap_visual_line_with_hit_zones(raw, m, body_w, base_visual_row, &line_hz);
        for (wline, wm) in wrapped {
            lines.push(wline);
            meta.push(wm);
        }
        hit_zones.extend(mapped_hz);
    }
    let end_line = start_line.saturating_add(lines.len());
    CachedFsEntry {
        entry_idx,
        expandable: entry.is_expandable(),
        expand_level,
        start_line,
        end_line,
        lines,
        meta,
        hit_zones,
    }
}

#[cfg(test)]
fn render_transcript_pane(
    (history, tail): (&[Line<'static>], &[Line<'static>]),
    scroll: usize,
    body_w: u16,
    pane_rect: Rect,
    has_scrollbar: bool,
    theme: &ThemePalette,
    buf: &mut Buffer,
) {
    let total = history.len().saturating_add(tail.len());
    render_transcript_pane_indexed(
        total,
        |idx| {
            if idx < history.len() {
                history.get(idx)
            } else {
                tail.get(idx - history.len())
            }
        },
        scroll,
        body_w,
        pane_rect,
        has_scrollbar,
        false,
        None,
        theme,
        buf,
    );
}
