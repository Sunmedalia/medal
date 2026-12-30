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
    has_active_todos, push_streaming_thinking_lines, push_streaming_tool_call_lines,
    push_streaming_tools_lines_with_owners, render_active_area, render_status_strip,
    render_todo_strip,
};
use crate::wrap::{
    VisualLineMeta, display_width, grapheme_display_width, rewrap_visual_line_with_hit_zones,
    rewrap_visual_line_with_meta, truncate_line_to_width, truncate_str_to_width,
    wrap_line_with_meta,
};

const DOUBLE_CLICK_MS: u64 = 450;

/// `/fullscreen` 对话区中以文档视觉行和显示列定位的文本坐标。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPoint {
    /// 全局视觉行号（从 `0` 开始）。
    pub row: usize,
    /// 相对正文区左侧的视觉列号（从 `0` 开始，不含右侧滚动条）。
    pub col: u16,
}

/// `/fullscreen` 对话区内的文档锚定文本选区。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    /// 选区固定锚点。
    pub anchor: TextPoint,
    /// 选区活动端。
    pub head: TextPoint,
    /// 是否正处于左键按住拖拽中。
    pub dragging: bool,
}

impl TextSelection {
    /// 返回按文档前后顺序归一化后的 `(起点, 终点)`。
    pub fn normalized(self) -> (TextPoint, TextPoint) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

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
    /// 向上滚动指定行数，同时暂停自动贴底。
    pub fn scroll_up(&mut self, lines: usize) {
        if self.follow_tail {
            let max_s = self.last_total_lines.saturating_sub(self.last_pane_height);
            self.scroll = max_s.saturating_sub(lines);
        } else {
            self.scroll = self.scroll.saturating_sub(lines);
        }
        self.follow_tail = false;
    }

    /// 向下滚动指定行数；抵达末尾时自动恢复贴底跟随。
    pub fn scroll_down(&mut self, lines: usize) {
        let max_s = self.last_total_lines.saturating_sub(self.last_pane_height);
        self.scroll = self.scroll.saturating_add(lines).min(max_s);
        if self.scroll >= max_s {
            self.follow_tail = true;
        }
    }

    /// 向上翻一页。
    pub fn page_up(&mut self) {
        let step = self.last_pane_height.saturating_sub(2).max(1);
        self.scroll_up(step);
    }

    /// 向下翻一页。
    pub fn page_down(&mut self) {
        let step = self.last_pane_height.saturating_sub(2).max(1);
        self.scroll_down(step);
    }

    /// 跳转至对话顶部。
    pub fn jump_top(&mut self) {
        self.follow_tail = false;
        self.scroll = 0;
    }

    /// 跳转至对话末尾并恢复实时贴底。
    pub fn jump_bottom(&mut self) {
        self.follow_tail = true;
        self.scroll = self.last_total_lines.saturating_sub(self.last_pane_height);
    }

    /// 清空已缓存的历史视觉行与选区（例如会话切换或 `/rewind` 后调用）。
    pub fn invalidate_cache(&mut self) {
        self.expanded_entries.clear();
        self.expanded_live_tools.clear();
        self.invalidate_rendered_lines();
    }

    /// 仅清空已缓存视觉行与选区，保留用户的条目展开状态（供切换行号等渲染偏好时调用）。
    pub fn invalidate_rendered_lines(&mut self) {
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

    /// 当前是否存在非空选区高亮。
    pub const fn has_selection(&self) -> bool {
        self.selection.is_some()
    }

    /// 清除当前文本选区高亮，若有清除则返回 `true`。
    pub fn clear_selection(&mut self) -> bool {
        self.press = None;
        self.selection.take().is_some()
    }

    fn line_with_meta(&self, global_row: usize) -> Option<(&Line<'static>, VisualLineMeta)> {
        let history_len = self.line_cache.as_ref().map_or(0, |c| c.total_lines);
        if global_row < history_len {
            return self
                .line_cache
                .as_ref()
                .and_then(|c| c.line_with_meta(global_row));
        }
        let r1 = global_row - history_len;
        if let Some(line) = self.last_thinking_lines.get(r1) {
            let meta = self.last_thinking_meta.get(r1).copied().unwrap_or_default();
            return Some((line, meta));
        }
        let r2 = r1 - self.last_thinking_lines.len();
        let md_committed = self.streaming_cache.committed_lines();
        if let Some(line) = md_committed.get(r2) {
            let meta = self
                .streaming_cache
                .committed_meta()
                .get(r2)
                .copied()
                .unwrap_or_default();
            return Some((line, meta));
        }
        let r3 = r2 - md_committed.len();
        let md_tail = self.streaming_cache.tail_lines();
        if let Some(line) = md_tail.get(r3) {
            let meta = self
                .streaming_cache
                .tail_meta()
                .get(r3)
                .copied()
                .unwrap_or_default();
            return Some((line, meta));
        }
        let r4 = r3 - md_tail.len();
        self.last_tools_lines.get(r4).map(|line| {
            let meta = self.last_tools_meta.get(r4).copied().unwrap_or_default();
            (line, meta)
        })
    }

    /// 按当前文档选区从视觉行缓存中提取干净文本（自动去除装饰槽并还原软折行）。
    pub fn extract_selected_text(&self, _theme: &ThemePalette) -> Option<String> {
        let sel = self.selection?;
        let (start, end) = sel.normalized();
        if start.row == end.row {
            let (line, meta) = self.line_with_meta(start.row)?;
            let slice = extract_line_slice(line, meta, start.col, Some(end.col), false);
            return (!slice.is_empty()).then_some(slice);
        }

        let mut out = String::new();
        let mut prev_soft = false;
        let mut any_row = false;
        for row in start.row..=end.row {
            let Some((line, meta)) = self.line_with_meta(row) else {
                break;
            };
            let col_start = if row == start.row { start.col } else { 0 };
            let col_end = if row == end.row { Some(end.col) } else { None };
            let part = extract_line_slice(line, meta, col_start, col_end, row > start.row);
            if any_row && !prev_soft {
                out.push('\n');
            }
            out.push_str(&part);
            prev_soft = meta.soft_wrap_next;
            any_row = true;
        }
        (!out.is_empty()).then_some(out)
    }

    fn point_for_clamped_pointer(&self, col: u16, row: u16) -> TextPoint {
        let pane = self.last_pane_rect;
        let rel_row = if row < pane.y {
            0
        } else {
            usize::from(row - pane.y).min(usize::from(pane.height.saturating_sub(1)))
        };
        let global_row = self
            .scroll
            .saturating_add(rel_row)
            .min(self.last_total_lines.saturating_sub(1));
        let rel_col = if col < pane.x {
            0
        } else {
            col.saturating_sub(pane.x).min(pane.width.saturating_sub(1))
        };
        TextPoint {
            row: global_row,
            col: rel_col,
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
            MouseEventKind::ScrollUp => self.handle_wheel_scroll(mouse, true),
            MouseEventKind::ScrollDown => self.handle_wheel_scroll(mouse, false),
            MouseEventKind::Down(MouseButton::Left) => self.handle_left_down(mouse),
            MouseEventKind::Drag(MouseButton::Left) => self.handle_left_drag(mouse),
            MouseEventKind::Up(MouseButton::Left) => {
                self.handle_left_up(mouse, transcript, theme, expand_cfg, elapsed_ms)
            }
            _ => FullscreenMouseOutcome::None,
        }
    }

    fn handle_wheel_scroll(&mut self, mouse: MouseEvent, up: bool) -> FullscreenMouseOutcome {
        self.last_click = None;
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

    fn handle_left_down(&mut self, mouse: MouseEvent) -> FullscreenMouseOutcome {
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

    fn handle_left_drag(&mut self, mouse: MouseEvent) -> FullscreenMouseOutcome {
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

    fn try_multi_click_select(
        &mut self,
        pt: TextPoint,
        click_count: u8,
        theme: &ThemePalette,
    ) -> FullscreenMouseOutcome {
        let Some((line, meta)) = self.line_with_meta(pt.row) else {
            return FullscreenMouseOutcome::None;
        };
        let bounds = if click_count == 2 {
            word_bounds_at(line, pt.col, meta)
        } else {
            line_bounds(line, meta)
        };
        let Some((lo, hi)) = bounds else {
            return FullscreenMouseOutcome::None;
        };
        self.selection = Some(TextSelection {
            anchor: TextPoint {
                row: pt.row,
                col: lo,
            },
            head: TextPoint {
                row: pt.row,
                col: hi,
            },
            dragging: false,
        });
        self.extract_selected_text(theme)
            .map_or(FullscreenMouseOutcome::None, FullscreenMouseOutcome::Copied)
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

/// 渲染 `/fullscreen` 完整交互式工作区并返回底部输入框/弹窗光标位置。
pub fn render_fullscreen_workspace(
    state: &mut TuiState,
    area: Rect,
    buf: &mut Buffer,
) -> Option<(u16, u16)> {
    if area.width < 12 || area.height < 6 {
        if area.width > 0 && area.height > 0 {
            let msg = truncate_str_to_width("terminal too small", usize::from(area.width));
            Line::from(Span::styled(msg, state.theme.dim))
                .render(Rect::new(area.x, area.y, area.width, 1), buf);
        }
        return None;
    }

    let sb_h = desired_status_bar_height(
        &state.status_bar,
        state.overlay.is_some(),
        state.ctrl_c_armed(),
        state.esc_armed(),
    );
    let status_h = u16::from(
        state.is_busy()
            || state.compacting
            || !state.follow_up_queue.is_empty()
            || state.bg_activity.is_some(),
    );
    let todo_h = u16::from(has_active_todos(state));

    let max_dock_h = if state.overlay.is_some() {
        area.height.max(1)
    } else {
        area.height.saturating_sub(2).max(2)
    };
    let max_active_h = max_dock_h
        .saturating_sub(sb_h)
        .saturating_sub(status_h)
        .saturating_sub(todo_h)
        .max(1);
    let (active_h, comp_max) = if let Some(overlay) = &state.overlay {
        (
            overlay
                .desired_height(area.width, max_active_h, &state.theme)
                .min(max_active_h),
            0,
        )
    } else {
        let cmax = (max_active_h / 2).clamp(3, 8).min(max_active_h);
        let comp_h = state
            .composer
            .desired_height(area.width, cmax)
            .min(max_active_h);
        let pop_max = max_active_h.saturating_sub(comp_h);
        let raw_pop = state.autocomplete.desired_height().min(pop_max);
        let pop_h = if raw_pop >= 3 { raw_pop } else { 0 };
        (comp_h.saturating_add(pop_h).min(max_active_h), cmax)
    };

    let dock_h = todo_h
        .saturating_add(status_h)
        .saturating_add(active_h)
        .saturating_add(sb_h);
    let pane_h = area.height.saturating_sub(dock_h);

    render_history_pane(state, area, pane_h, buf);

    let mut dock_y = area.y.saturating_add(pane_h);
    if todo_h > 0 {
        render_todo_strip(state, Rect::new(area.x, dock_y, area.width, 1), buf);
        dock_y = dock_y.saturating_add(1);
    }
    if status_h > 0 {
        render_status_strip(state, Rect::new(area.x, dock_y, area.width, 1), buf);
        dock_y = dock_y.saturating_add(1);
    }

    let cursor = if active_h > 0 {
        let active_rect = Rect::new(area.x, dock_y, area.width, active_h);
        dock_y = dock_y.saturating_add(active_h);
        render_active_area(state, active_rect, comp_max, buf)
    } else {
        None
    };

    if sb_h > 0 {
        let sb_rect = Rect::new(area.x, dock_y, area.width, sb_h);
        let view = status_bar_view_from_state(state);
        render_status_bar(&state.status_bar, &view, sb_rect, buf, &state.theme);
    }

    cursor
}

fn sync_live_streaming_caches(state: &mut TuiState, body_w: u16, md_opts: MarkdownRenderOptions) {
    let mut thinking_wrapped = Vec::new();
    let mut thinking_meta = Vec::new();
    {
        let mut raw = Vec::new();
        push_streaming_thinking_lines(state, &mut raw);
        for line in raw {
            let gutter_w = line
                .spans
                .first()
                .filter(|s| s.content.as_ref() == "  │ ")
                .map_or(0, |s| display_width(s.content.as_ref()));
            let seed_meta = VisualLineMeta {
                soft_wrap_next: false,
                gutter_spans: usize::from(gutter_w > 0),
                gutter_width: gutter_w,
            };
            for (wl, wm) in rewrap_visual_line_with_meta(line, seed_meta, body_w) {
                thinking_wrapped.push(wl);
                thinking_meta.push(wm);
            }
        }
    }

    let mut tools_wrapped = Vec::new();
    let mut tools_meta = Vec::new();
    let mut tools_owners = Vec::new();
    {
        let mut raw = Vec::new();
        let mut raw_owners = Vec::new();
        push_streaming_tool_call_lines(state, &mut raw);
        raw_owners.resize(raw.len(), (None, false));
        push_streaming_tools_lines_with_owners(state, &mut raw, &mut raw_owners);
        for (line, owner) in raw.into_iter().zip(raw_owners) {
            for (wl, wm) in wrap_line_with_meta(&line, body_w, None, None, false) {
                tools_wrapped.push(wl);
                tools_meta.push(wm);
                tools_owners.push(owner.clone());
            }
        }
    }

    state.fullscreen.last_thinking_lines = thinking_wrapped;
    state.fullscreen.last_thinking_meta = thinking_meta;
    state.fullscreen.last_tools_lines = tools_wrapped;
    state.fullscreen.last_tools_meta = tools_meta;
    state.fullscreen.last_tools_row_owners = tools_owners;
    state.fullscreen.streaming_cache.sync(
        state.turn.markdown.full_markdown(),
        body_w,
        &state.theme,
        md_opts,
    );
}

fn render_history_pane(state: &mut TuiState, area: Rect, pane_h: u16, buf: &mut Buffer) {
    let has_sb = area.width > 12;
    let body_w = if has_sb {
        area.width.saturating_sub(1)
    } else {
        area.width
    };

    let show_live = state.show_live_thinking;
    let line_nums = state.markdown_line_numbers;
    let md_opts = MarkdownRenderOptions {
        show_line_numbers: line_nums,
    };

    sync_live_streaming_caches(state, body_w, md_opts);
    state.fullscreen.sync_finalized_cache(
        &state.transcript,
        body_w,
        show_live,
        line_nums,
        &state.expand_config,
        &state.theme,
    );

    let pane_rows = usize::from(pane_h);
    let follow_tail = state.fullscreen.follow_tail;
    let requested = state.fullscreen.scroll;

    let history_len = state
        .fullscreen
        .line_cache
        .as_ref()
        .map_or(0, |c| c.total_lines);
    let md_committed = state.fullscreen.streaming_cache.committed_lines();
    let md_tail = state.fullscreen.streaming_cache.tail_lines();
    let total_rows = history_len
        .saturating_add(state.fullscreen.last_thinking_lines.len())
        .saturating_add(md_committed.len())
        .saturating_add(md_tail.len())
        .saturating_add(state.fullscreen.last_tools_lines.len());
    let max_scroll = total_rows.saturating_sub(pane_rows);
    let scroll = if follow_tail {
        max_scroll
    } else {
        requested.min(max_scroll)
    };
    let pane_rect = Rect::new(area.x, area.y, area.width, pane_h);
    state.fullscreen.last_pane_rect = Rect::new(area.x, area.y, body_w, pane_h);

    if pane_h > 0 {
        let selection = state.fullscreen.selection;
        render_transcript_pane_indexed(
            total_rows,
            |global_row| {
                state
                    .fullscreen
                    .line_with_meta(global_row)
                    .map(|(line, _)| line)
            },
            scroll,
            body_w,
            pane_rect,
            has_sb,
            selection,
            &state.theme,
            buf,
        );
    }
    state.fullscreen.last_total_lines = total_rows;
    state.fullscreen.last_pane_height = pane_rows;
    state.fullscreen.scroll = scroll;
    state.fullscreen.follow_tail = scroll == max_scroll;
}

pub(crate) fn status_bar_view_from_state(state: &TuiState) -> StatusBarView<'_> {
    StatusBarView {
        policy_mode: state.session.policy_mode,
        sandbox_enabled: state.config.sandbox_enabled,
        model_id: &state.session.model_id,
        provider_ready: state.session.provider_ready,
        thinking: state.session.thinking,
        effort: state.session.effort.as_deref(),
        context_utilization_percent: state.session.context_utilization_percent,
        context_estimated_tokens: state.session.context_estimated_tokens,
        context_window: state.session.context_window,
        cumulative_usage: state.session.cumulative_usage,
        estimated_cost_usd: state.session.estimated_cost_usd,
        workspace_name: &state.config.workspace_name,
        git_branch: state.session.git_branch.as_deref(),
        session_id: state.session.session_id,
        bg_job_count: state.bg_job_count,
        bg_jobs_summary: state.bg_jobs_summary.as_deref(),
        is_fullscreen: matches!(state.screen_mode, ScreenMode::Fullscreen),
        ctrl_c_armed: state.ctrl_c_armed(),
        esc_armed: state.esc_armed(),
    }
}

#[expect(clippy::too_many_arguments, reason = "internal pane renderer")]
fn render_transcript_pane_indexed<'a>(
    total_rows: usize,
    lookup: impl Fn(usize) -> Option<&'a Line<'static>>,
    scroll: usize,
    body_w: u16,
    pane_rect: Rect,
    has_scrollbar: bool,
    selection: Option<TextSelection>,
    theme: &ThemePalette,
    buf: &mut Buffer,
) {
    let pane_rows = usize::from(pane_rect.height);
    let max_scroll = total_rows.saturating_sub(pane_rows);
    let norm_sel = selection.map(TextSelection::normalized);
    for row in 0..pane_rows {
        let global_row = scroll.saturating_add(row);
        let Some(line) = lookup(global_row) else {
            break;
        };
        let y = pane_rect.y.saturating_add(u16::try_from(row).unwrap_or(0));
        truncate_line_to_width(line, body_w).render(Rect::new(pane_rect.x, y, body_w, 1), buf);
        if let Some((sel_start, sel_end)) = norm_sel
            && global_row >= sel_start.row
            && global_row <= sel_end.row
            && body_w > 0
        {
            apply_selection_highlight(
                line,
                global_row,
                sel_start,
                sel_end,
                pane_rect.x,
                y,
                body_w,
                buf,
            );
        }
    }

    if has_scrollbar && pane_rows > 0 && total_rows > pane_rows {
        let sb_x = pane_rect
            .x
            .saturating_add(pane_rect.width.saturating_sub(1));
        let thumb_h = (pane_rows.saturating_mul(pane_rows) / total_rows.max(1)).clamp(1, pane_rows);
        let track_avail = pane_rows.saturating_sub(thumb_h);
        let thumb_top = scroll
            .min(max_scroll)
            .saturating_mul(track_avail)
            .checked_div(max_scroll)
            .unwrap_or(0);
        for row in 0..pane_rows {
            let y = pane_rect.y.saturating_add(u16::try_from(row).unwrap_or(0));
            let is_thumb = row >= thumb_top && row < thumb_top + thumb_h;
            let (sym, st) = if is_thumb {
                ("┃", theme.accent)
            } else {
                ("│", theme.gauge_track)
            };
            if let Some(cell) = buf.cell_mut((sb_x, y)) {
                cell.set_symbol(sym).set_style(st);
            }
        }
    }
}

#[expect(clippy::too_many_arguments, reason = "internal selection highlighter")]
fn apply_selection_highlight(
    line: &Line<'_>,
    global_row: usize,
    sel_start: TextPoint,
    sel_end: TextPoint,
    pane_x: u16,
    y: u16,
    body_w: u16,
    buf: &mut Buffer,
) {
    let max_col = body_w.saturating_sub(1);
    let line_w = line
        .spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum::<usize>()
        .min(usize::from(body_w));
    let line_last_col = u16::try_from(line_w.saturating_sub(1)).unwrap_or(0);

    let (vis_lo, vis_hi) = if sel_start.row == sel_end.row {
        (sel_start.col.min(max_col), sel_end.col.min(max_col))
    } else if global_row == sel_start.row {
        let hi = line_last_col.max(sel_start.col).min(max_col);
        (sel_start.col.min(max_col), hi)
    } else if global_row < sel_end.row {
        (0, line_last_col.min(max_col))
    } else {
        (0, sel_end.col.min(max_col))
    };

    let mut lo = vis_lo.min(vis_hi);
    let mut hi = vis_lo.max(vis_hi).min(max_col);
    if lo > 0
        && buf
            .cell((pane_x.saturating_add(lo - 1), y))
            .is_some_and(|c| display_width(c.symbol()) > 1)
    {
        lo -= 1;
    }
    if hi < max_col
        && buf
            .cell((pane_x.saturating_add(hi), y))
            .is_some_and(|c| display_width(c.symbol()) > 1)
    {
        hi += 1;
    }
    for col in lo..=hi {
        if let Some(cell) = buf.cell_mut((pane_x.saturating_add(col), y)) {
            let st = cell.style().add_modifier(Modifier::REVERSED);
            cell.set_style(st);
        }
    }
}

fn extract_line_slice(
    line: &Line<'_>,
    meta: VisualLineMeta,
    col_start: u16,
    col_end_inclusive: Option<u16>,
    force_skip_gutter: bool,
) -> String {
    let c_lo = usize::from(col_start);
    let c_hi = col_end_inclusive.map(usize::from);
    if force_skip_gutter && meta.gutter_spans > 0 && c_hi.is_some_and(|e| e < meta.gutter_width) {
        return String::new();
    }
    let skip_gutter = meta.gutter_spans > 0
        && c_lo < meta.gutter_width
        && (force_skip_gutter || c_hi.is_none_or(|end| end >= meta.gutter_width));

    let start_span = if skip_gutter {
        meta.gutter_spans.min(line.spans.len())
    } else {
        0
    };
    let mut cur_col = if skip_gutter { meta.gutter_width } else { 0 };
    let total_w: usize = line
        .spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();

    let mut out = String::new();
    let mut prev_included = false;
    for span in line.spans.iter().skip(start_span) {
        for g in span.content.graphemes(true) {
            let w = grapheme_display_width(g);
            if w == 0 {
                if prev_included {
                    out.push_str(g);
                }
                continue;
            }
            let ch_start = cur_col;
            let ch_end = cur_col.saturating_add(w);
            cur_col = ch_end;
            let overlap = ch_end > c_lo && c_hi.is_none_or(|end| ch_start <= end);
            if overlap {
                out.push_str(g);
                prev_included = true;
            } else {
                prev_included = false;
            }
        }
    }

    if !meta.soft_wrap_next && c_hi.is_none_or(|end| end.saturating_add(1) >= total_w) {
        let trimmed_len = out.trim_end_matches(' ').len();
        out.truncate(trimmed_len);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WordCharClass {
    Space,
    WordOrPath,
    Punct,
}

fn classify_word_grapheme(g: &str) -> WordCharClass {
    if g.chars().all(char::is_whitespace) {
        WordCharClass::Space
    } else if g
        .chars()
        .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | '~' | '@' | ':'))
    {
        WordCharClass::WordOrPath
    } else {
        WordCharClass::Punct
    }
}

fn indexed_body_graphemes<'a>(
    line: &'a Line<'a>,
    meta: VisualLineMeta,
) -> Vec<(&'a str, usize, usize)> {
    let mut cur_col = meta.gutter_width;
    let mut out = Vec::new();
    for span in line.spans.iter().skip(meta.gutter_spans) {
        for g in span.content.graphemes(true) {
            let w = grapheme_display_width(g);
            if w == 0 {
                continue;
            }
            let start = cur_col;
            let end = cur_col.saturating_add(w);
            cur_col = end;
            out.push((g, start, end));
        }
    }
    out
}

fn word_bounds_at(line: &Line<'_>, col: u16, meta: VisualLineMeta) -> Option<(u16, u16)> {
    let graphemes = indexed_body_graphemes(line, meta);
    let c = usize::from(col);
    let hit = graphemes
        .iter()
        .position(|(_, start, end)| c >= *start && c < *end)?;
    let cls = classify_word_grapheme(graphemes[hit].0);
    if cls == WordCharClass::Space {
        return None;
    }

    let mut lo = hit;
    while lo > 0 && classify_word_grapheme(graphemes[lo - 1].0) == cls {
        lo -= 1;
    }
    let mut hi = hit;
    while hi + 1 < graphemes.len() && classify_word_grapheme(graphemes[hi + 1].0) == cls {
        hi += 1;
    }
    if cls == WordCharClass::WordOrPath {
        while lo < hi && graphemes[lo].0 == ":" && graphemes.get(lo + 1).is_some_and(|n| n.0 != ":")
        {
            lo += 1;
        }
        while hi > lo
            && matches!(graphemes[hi].0, "." | ":")
            && graphemes[hi - 1].0 != graphemes[hi].0
        {
            hi -= 1;
        }
    }
    Some((
        u16::try_from(graphemes[lo].1).ok()?,
        u16::try_from(graphemes[hi].2.saturating_sub(1)).ok()?,
    ))
}

fn line_bounds(line: &Line<'_>, meta: VisualLineMeta) -> Option<(u16, u16)> {
    let graphemes = indexed_body_graphemes(line, meta);
    let first = graphemes.first()?;
    let last_idx = graphemes
        .iter()
        .rposition(|(g, _, _)| !g.chars().all(char::is_whitespace))?;
    Some((
        u16::try_from(first.1).ok()?,
        u16::try_from(graphemes[last_idx].2.saturating_sub(1)).ok()?,
    ))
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
        None,
        theme,
        buf,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status_bar::StatusBarConfig;
    use crate::transcript::TranscriptEntry;
    use crate::{TuiAction, TuiConfig, TuiSessionInfo};
    use medal_core::ThinkingMode;
    use medal_protocol::{AgentEvent, PolicyMode, SessionId, TokenUsage, TurnId};
    use medal_provider::WireProtocol;

    fn fullscreen_test_state_with(use_color: bool, git_branch: Option<&str>) -> TuiState {
        let cfg = TuiConfig {
            version: "0.0.2".to_owned(),
            workspace_name: "medal".to_owned(),
            workspace_path: "/tmp/medal".to_owned(),
            sandbox_enabled: true,
            read_only: false,
            use_color,
            initial_fullscreen: true,
            mouse_scroll: true,
            markdown_line_numbers: true,
            status_bar: StatusBarConfig::default(),
            memory_count: 1,
            builtin_command_count: 30,
            custom_command_count: 0,
        };
        let sess = TuiSessionInfo {
            session_id: SessionId::new(),
            model_id: "claude-sonnet-5-6".to_owned(),
            provider_id: "anthropic".to_owned(),
            provider_ready: true,
            api_key_status: "env:ANTHROPIC_API_KEY".to_owned(),
            protocol: WireProtocol::AnthropicMessages,
            thinking: ThinkingMode::Adaptive {
                display: medal_core::ThinkingDisplay::Summarized,
            },
            effort: Some("high".to_owned()),
            policy_mode: PolicyMode::AutoEdit,
            context_utilization_percent: 42,
            context_estimated_tokens: 84_000,
            context_window: 200_000,
            cumulative_usage: TokenUsage::default(),
            estimated_cost_usd: None,
            pricing: None,
            git_branch: git_branch.map(str::to_owned),
        };
        TuiState::new(cfg, sess, Vec::new(), Vec::new(), 80)
    }

    fn fullscreen_test_state(use_color: bool) -> TuiState {
        fullscreen_test_state_with(use_color, Some("main"))
    }

    fn buf_text(buf: &Buffer, area: Rect) -> String {
        (area.y..area.y.saturating_add(area.height))
            .map(|y| {
                (area.x..area.x.saturating_add(area.width))
                    .filter_map(|x| buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn viewport_can_start_in_history_or_inside_the_streaming_tail() {
        let st = fullscreen_test_state(false);
        let history = [Line::from("old"), Line::from("last")];
        let tail = [Line::from("a"), Line::from("b"), Line::from("c")];
        let area = Rect::new(0, 0, 4, 2);
        for (scroll, expected) in [(1, "last\na   "), (3, "b   \nc   ")] {
            let mut buf = Buffer::empty(area);
            render_transcript_pane(
                (&history, &tail),
                scroll,
                4,
                area,
                false,
                &st.theme,
                &mut buf,
            );
            assert_eq!(buf_text(&buf, area), expected);
        }
    }

    #[test]
    fn fullscreen_workspace_renders_banner_scrollbar_live_tail_and_scrolls() {
        for color in [true, false] {
            let mut st = fullscreen_test_state(color);
            assert!(st.is_fullscreen());
            assert_eq!(st.take_pending_scrollback(), Vec::new());

            let area = Rect::new(0, 0, 80, 20);
            let mut idle_buf = Buffer::empty(area);
            render_fullscreen_workspace(&mut st, area, &mut idle_buf);
            let top_two = buf_text(&idle_buf, Rect::new(0, 0, 80, 2));
            assert!(top_two.contains("╲ ╱"), "{top_two}");
            assert!(top_two.contains("medal"), "{top_two}");
            assert!(top_two.contains('◉'), "{top_two}");
            assert!(top_two.contains("main"), "{top_two}");
            assert!(!top_two.contains("◆ medal"), "{top_two}");
            assert!(!top_two.contains("LIVE"), "{top_two}");
            assert!(!top_two.contains("/fs exit"), "{top_two}");
            assert!(!top_two.contains("claude-sonnet-5-6"), "{top_two}");

            for idx in 0..24 {
                st.transcript.push(TranscriptEntry::AssistantMarkdown {
                    markdown: format!("## Section {idx}\n\nParagraph content line {idx}"),
                });
            }
            st.apply_agent_event(
                AgentEvent::TurnStarted {
                    turn_id: TurnId::new(),
                },
                80,
            );
            st.apply_agent_event(
                AgentEvent::ModelTextDelta {
                    turn_id: TurnId::new(),
                    delta: "Streaming live answer...".to_owned(),
                },
                80,
            );

            let mut buf = Buffer::empty(area);
            let cursor = render_fullscreen_workspace(&mut st, area, &mut buf);
            assert!(cursor.is_some());
            assert!(st.fullscreen.follow_tail);
            assert!(st.fullscreen.last_total_lines > st.fullscreen.last_pane_height);

            let bottom_view = buf_text(&buf, area);
            assert!(bottom_view.contains("Streaming live answer..."));
            assert!(bottom_view.contains('┃'));
            assert!(!bottom_view.contains("LIVE"));
            assert!(!bottom_view.contains("/fs exit"));

            // Scroll up pauses auto-follow and reveals earlier sections
            let max_scroll = st
                .fullscreen
                .last_total_lines
                .saturating_sub(st.fullscreen.last_pane_height);
            st.fullscreen.scroll_up(15);
            assert!(!st.fullscreen.follow_tail);
            assert!(st.fullscreen.scroll < max_scroll);
            let mut scrolled_buf = Buffer::empty(area);
            render_fullscreen_workspace(&mut st, area, &mut scrolled_buf);
            let scrolled_view = buf_text(&scrolled_buf, area);
            assert!(scrolled_view.contains("Section"), "{scrolled_view}");
            assert!(!scrolled_view.contains("Streaming live answer..."));

            // Jump to top shows 2-line banner at row 0; jump to bottom restores follow_tail
            st.fullscreen.jump_top();
            assert_eq!(st.fullscreen.scroll, 0);
            let mut top_buf = Buffer::empty(area);
            render_fullscreen_workspace(&mut st, area, &mut top_buf);
            let jumped_top = buf_text(&top_buf, Rect::new(0, 0, 80, 2));
            assert!(jumped_top.contains("╲ ╱"), "{jumped_top}");
            assert!(jumped_top.contains('◉'), "{jumped_top}");

            st.fullscreen.jump_bottom();
            assert!(st.fullscreen.follow_tail);
        }
    }

    #[test]
    fn fullscreen_streams_multi_paragraph_and_fences_and_flushes_on_leave() {
        let mut st = fullscreen_test_state(false);
        let tid = TurnId::new();
        st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 80);
        st.apply_agent_event(
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta:
                    "First completed paragraph.\n\n```rust\nlet x = 42;\n```\n\nStreaming tail now"
                        .to_owned(),
            },
            80,
        );

        let area = Rect::new(0, 0, 80, 20);
        let mut buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf);
        let rendered = buf_text(&buf, area);
        assert!(
            rendered.contains("First completed paragraph."),
            "{rendered}"
        );
        assert!(rendered.contains("let x = 42;"), "{rendered}");
        assert!(rendered.contains("Streaming tail now"), "{rendered}");

        let leave = st.leave_fullscreen(80);
        assert_eq!(leave, vec![TuiAction::LeaveFullscreen]);
        let flushed: String = st
            .take_pending_scrollback()
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(flushed.contains("First completed paragraph."));
        assert!(flushed.contains("let x = 42;"));
    }

    #[test]
    fn fullscreen_renders_approval_overlay_on_compact_terminal() {
        use medal_protocol::{CapabilityKind, ToolCallId};
        use serde_json::json;

        let mut st = fullscreen_test_state(false);
        st.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: TurnId::new(),
                call_id: ToolCallId::new("c_small").unwrap(),
                tool_name: "shell_exec".to_owned(),
                input: json!({"command": "echo small"}),
                capability: CapabilityKind::ProcessExec,
                reason: "confirm".to_owned(),
            },
            80,
        );
        let area = Rect::new(0, 0, 80, 7);
        let mut buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf);
        let rendered = buf_text(&buf, area);
        assert!(rendered.contains("Approval Required"), "{rendered}");
        assert!(rendered.contains("Bash(echo small)"), "{rendered}");
        assert!(rendered.contains("[y]"), "{rendered}");
    }

    #[test]
    fn sync_transcript_clamps_inline_synced_entries_across_rewind() {
        let mut st = fullscreen_test_state(false);
        for i in 0..4 {
            st.transcript.push(TranscriptEntry::Notice {
                text: format!("entry-{i}"),
                is_error: false,
            });
        }
        assert_eq!(st.leave_fullscreen(80), vec![TuiAction::LeaveFullscreen]);
        let _ = st.take_pending_scrollback();
        assert_eq!(st.enter_fullscreen().len(), 1);
        assert!(st.fullscreen.inline_synced_entries >= 4);

        st.apply_tui_event(
            crate::TuiEvent::SyncTranscript(vec![TranscriptEntry::Notice {
                text: "rewound-root".to_owned(),
                is_error: false,
            }]),
            80,
        );
        st.transcript.push(TranscriptEntry::Notice {
            text: "post-rewind-branch".to_owned(),
            is_error: false,
        });
        assert_eq!(st.leave_fullscreen(80), vec![TuiAction::LeaveFullscreen]);
        let flushed: String = st
            .take_pending_scrollback()
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(flushed.contains("post-rewind-branch"));
    }

    #[test]
    fn fullscreen_omits_top_header_bar_and_keeps_compacted_model_in_status_bar() {
        let mut st =
            fullscreen_test_state_with(false, Some("feat/tui-fullscreen-statusbar-slash-ux"));
        st.session.model_id = "workbuddy-ai/deepseek-v4.1-flash".to_owned();
        let area = Rect::new(0, 0, 100, 12);
        let mut buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf);

        let top_two = buf_text(&buf, Rect::new(0, 0, 100, 2));
        assert!(top_two.contains("╲ ╱"), "{top_two}");
        assert!(top_two.contains("medal"), "{top_two}");
        assert!(top_two.contains('◉'), "{top_two}");
        assert!(
            top_two.contains("feat/tui-fullscreen-statusbar-slash-ux"),
            "{top_two}"
        );
        assert!(!top_two.contains("◆ medal"), "{top_two}");
        assert!(!top_two.contains("LIVE"), "{top_two}");
        assert!(!top_two.contains("/fs exit"), "{top_two}");
        assert!(!top_two.contains("deepseek-v4.1-flash"), "{top_two}");
        assert!(!top_two.contains("workbuddy-ai/"), "{top_two}");

        let bottom_row = buf_text(&buf, Rect::new(0, 11, 100, 1));
        assert!(bottom_row.contains("deepseek-v4.1-flash"), "{bottom_row}");
        assert!(!bottom_row.contains("workbuddy-ai/"), "{bottom_row}");
        assert!(!bottom_row.contains("/help"), "{bottom_row}");
    }

    fn send_click(st: &mut TuiState, col: u16, row: u16, w: u16, h: u16) -> (bool, Vec<TuiAction>) {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
        let (c1, _) = st.handle_mouse_with_actions(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            },
            w,
            h,
        );
        let (c2, acts) = st.handle_mouse_with_actions(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: col,
                row,
                modifiers: KeyModifiers::NONE,
            },
            w,
            h,
        );
        (c1 || c2, acts)
    }

    #[test]
    fn fullscreen_click_toggles_expandable_entry_and_ctrl_o_opens_drawer() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use serde_json::json;

        let mut st = fullscreen_test_state(false);
        st.transcript.push(TranscriptEntry::ToolExecution {
            call_id: "c_click".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: "Bash(echo hi)".to_owned(),
            input: Some(json!({"command": "echo hi --full-clicked-arg"})),
            output_preview: "line 1".to_owned(),
            full_output: Some("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8-expanded-tail".to_owned()),
            spill_path: None,
            original_output_bytes: None,
            loaded_spill_output: None,
            is_error: false,
            duration_ms: 150,
        });

        let area = Rect::new(0, 0, 80, 20);
        let mut buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf);
        assert!(!buf_text(&buf, area).contains("l8-expanded-tail"));

        let tool_row = (0..12u16)
            .find(|&y| buf_text(&buf, Rect::new(0, y, 80, 1)).contains("Bash(echo hi)"))
            .expect("tool row in fullscreen pane");
        assert!(send_click(&mut st, 6, tool_row, 80, 20).0);
        assert!(st.fullscreen.expanded_entries.contains_key(&1));

        let mut expanded_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut expanded_buf);
        let after = buf_text(&expanded_buf, area);
        assert!(after.contains("--full-clicked-arg"), "{after}");
        assert!(after.contains("l8-expanded-tail"), "{after}");

        // Ctrl+O 打开底部停靠 Stage 2 ToolInspector 抽屉，且保持在 /fullscreen
        assert_eq!(
            st.handle_key(
                KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
                80,
                20,
            ),
            [] as [crate::state::TuiAction; 0]
        );
        assert!(st.is_fullscreen());
        assert!(matches!(
            st.overlay,
            Some(crate::popup::ActiveOverlay::ToolInspector(_))
        ));
    }

    #[test]
    fn fullscreen_live_and_completed_thinking_click_toggles() {
        let mut st = fullscreen_test_state(false);
        st.show_live_thinking = true;
        st.fullscreen.follow_tail = true;
        st.transcript.push(TranscriptEntry::Thinking {
            text: "deep thought detail line".to_owned(),
            duration_ms: 800,
            line_count: 1,
        });

        let area = Rect::new(0, 0, 80, 20);
        let mut t_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut t_buf);
        assert!(buf_text(&t_buf, area).contains("deep thought detail line"));
        let think_row = (0..16u16)
            .find(|&y| buf_text(&t_buf, Rect::new(0, y, 80, 1)).contains("Thought for"))
            .expect("thinking row");
        assert!(send_click(&mut st, 6, think_row, 80, 20).0);
        assert!(!st.fullscreen.follow_tail);
        let mut t_collapsed = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut t_collapsed);
        assert!(!buf_text(&t_collapsed, area).contains("deep thought detail line"));

        // 流式进行中的 Thinking 也可直接点击展开/收起
        st.advance_clock(600);
        st.show_live_thinking = false;
        let tid = TurnId::new();
        st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 80);
        st.apply_agent_event(
            AgentEvent::ModelThinkingDelta {
                turn_id: tid,
                delta: "streaming live thought".to_owned(),
            },
            80,
        );
        let mut live_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut live_buf);
        let live_think_row = (0..16u16)
            .find(|&y| buf_text(&live_buf, Rect::new(0, y, 80, 1)).contains("▸ Thinking"))
            .expect("live thinking row");
        assert!(send_click(&mut st, 4, live_think_row, 80, 20).0);
        assert!(st.show_live_thinking);
    }

    #[test]
    fn fullscreen_drag_select_copies_clean_text_strips_code_gutter_and_handles_cjk() {
        use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
        use ratatui::style::Modifier;

        let mut st = fullscreen_test_state(true);
        st.transcript.push(TranscriptEntry::AssistantMarkdown {
            markdown: "你好世界 hello\n```rust\nlet x = 1;\nlet y = 2;\n```".to_owned(),
        });

        let area = Rect::new(0, 0, 80, 20);
        let mut buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf);

        let greet_row = (0..16u16)
            .find(|&y| buf_text(&buf, Rect::new(0, y, 80, 1)).contains("hello"))
            .expect("greeting row");
        let code_y_row = (0..16u16)
            .find(|&y| buf_text(&buf, Rect::new(0, y, 80, 1)).contains("let y = 2;"))
            .expect("code line 2 row");

        // 从中文第 2 汉字半格开始，拖拽到代码块第 2 行末尾（跨普通文本 + CJK + 带行号代码块）
        let (c1, _) = st.handle_mouse_with_actions(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: greet_row,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
            80,
            20,
        );
        assert!(!c1);
        let (c2, a2) = st.handle_mouse_with_actions(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 25,
                row: code_y_row,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
            80,
            20,
        );
        assert!(c2);
        assert_eq!(a2, [] as [crate::state::TuiAction; 0]);

        // 验证渲染层对选区（含双宽汉字）施加 REVERSED 高亮
        let mut hl_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut hl_buf);
        assert!(
            hl_buf
                .cell((2, greet_row))
                .unwrap()
                .style()
                .add_modifier
                .contains(Modifier::REVERSED)
        );
        assert!(
            hl_buf
                .cell((3, greet_row))
                .unwrap()
                .style()
                .add_modifier
                .contains(Modifier::REVERSED)
        );

        let (c3, acts) = st.handle_mouse_with_actions(
            MouseEvent {
                kind: MouseEventKind::Up(MouseButton::Left),
                column: 25,
                row: code_y_row,
                modifiers: crossterm::event::KeyModifiers::NONE,
            },
            80,
            20,
        );
        assert!(c3);
        let Some(TuiAction::CopyToClipboard(copied)) = acts.first() else {
            panic!("expected CopyToClipboard, got {acts:?}");
        };
        assert!(copied.contains("好世界 hello"), "{copied:?}");
        assert!(copied.contains("let x = 1;"), "{copied:?}");
        assert!(copied.contains("let y = 2;"), "{copied:?}");
        assert!(!copied.contains("│   1 │"), "gutter leaked: {copied:?}");
        assert!(!copied.contains("│   2 │"), "gutter leaked: {copied:?}");

        // 输入区顶部边框右侧展示轻量复制回执并在约 2s 后自动消失
        let mut toast_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut toast_buf);
        let toast_text = buf_text(&toast_buf, area);
        assert!(toast_text.contains("✓ Copied"), "{toast_text}");
        assert!(st.advance_clock(2_500));
        assert!(st.active_copy_notice().is_none());
    }

    #[test]
    fn fullscreen_double_and_triple_click_select_paths_and_lines() {
        use serde_json::json;

        let mut st = fullscreen_test_state(true);
        st.transcript.push(TranscriptEntry::AssistantMarkdown {
            markdown: "Check `crates/medal-tui/src/fullscreen.rs` please.\n\nSecond line content."
                .to_owned(),
        });
        st.transcript.push(TranscriptEntry::ToolExecution {
            call_id: "c_sel".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: "Bash(echo guard)".to_owned(),
            input: Some(json!({"command": "echo guard-expanded"})),
            output_preview: "ok".to_owned(),
            full_output: None,
            spill_path: None,
            original_output_bytes: None,
            loaded_spill_output: None,
            is_error: false,
            duration_ms: 50,
        });

        let area = Rect::new(0, 0, 80, 14);
        let mut buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf);

        let path_row = (0..10u16)
            .find(|&y| buf_text(&buf, Rect::new(0, y, 80, 1)).contains("fullscreen.rs"))
            .expect("path row");
        let row_str = buf_text(&buf, Rect::new(0, path_row, 80, 1));
        let path_col = u16::try_from(row_str.find("fullscreen.rs").unwrap()).unwrap();

        // 双击文件路径 -> 复制完整路径
        st.advance_clock(160);
        assert_eq!(
            send_click(&mut st, path_col, path_row, 80, 14).1,
            [] as [crate::state::TuiAction; 0]
        );
        st.advance_clock(160);
        let dbl = send_click(&mut st, path_col, path_row, 80, 14).1;
        assert_eq!(
            dbl,
            vec![TuiAction::CopyToClipboard(
                "crates/medal-tui/src/fullscreen.rs".to_owned()
            )]
        );

        // 存在选区时，点击下方可展开 Tool 卡片仅取消选中，不误触展开
        let tool_row = (0..10u16)
            .find(|&y| buf_text(&buf, Rect::new(0, y, 80, 1)).contains("Bash(echo guard)"))
            .expect("tool row");
        st.advance_clock(600);
        assert_eq!(
            send_click(&mut st, 6, tool_row, 80, 14).1,
            [] as [crate::state::TuiAction; 0]
        );
        assert!(!st.fullscreen.has_selection());
        assert!(!st.fullscreen.expanded_entries.contains_key(&2));

        // 三击整行复制
        st.advance_clock(600);
        send_click(&mut st, path_col, path_row, 80, 14);
        st.advance_clock(160);
        send_click(&mut st, path_col, path_row, 80, 14);
        st.advance_clock(160);
        let triple = send_click(&mut st, path_col, path_row, 80, 14).1;
        assert_eq!(
            triple,
            vec![TuiAction::CopyToClipboard(
                "Check crates/medal-tui/src/fullscreen.rs please.".to_owned()
            )]
        );
        assert!(st.fullscreen.has_selection());
    }

    #[test]
    fn fullscreen_keyboard_copy_esc_and_drag_autoscroll() {
        use crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };

        let mut st = fullscreen_test_state(true);
        st.transcript.push(TranscriptEntry::AssistantMarkdown {
            markdown: "Check `crates/medal-tui/src/fullscreen.rs` please.\n\nSecond line content."
                .to_owned(),
        });

        let area = Rect::new(0, 0, 80, 14);
        let mut buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf);

        let path_row = (0..10u16)
            .find(|&y| buf_text(&buf, Rect::new(0, y, 80, 1)).contains("fullscreen.rs"))
            .expect("path row");
        let row_str = buf_text(&buf, Rect::new(0, path_row, 80, 1));
        let path_col = u16::try_from(row_str.find("fullscreen.rs").unwrap()).unwrap();

        // 有选区时 Esc 仅取消选区、不进入 rewind 双击确认
        st.advance_clock(160);
        send_click(&mut st, path_col, path_row, 80, 14);
        st.advance_clock(160);
        send_click(&mut st, path_col, path_row, 80, 14);
        assert!(st.fullscreen.has_selection());
        assert_eq!(
            st.handle_key(key(KeyCode::Esc), 80, 14),
            [] as [crate::state::TuiAction; 0]
        );
        assert!(!st.fullscreen.has_selection());
        assert!(!st.esc_armed());

        // 选中后按 Ctrl+C 直接复制并清掉选区（且不触发退出双按）
        st.advance_clock(600);
        send_click(&mut st, path_col, path_row, 80, 14);
        st.advance_clock(160);
        send_click(&mut st, path_col, path_row, 80, 14);
        let ctrl_c = st.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            80,
            14,
        );
        assert_eq!(
            ctrl_c,
            vec![TuiAction::CopyToClipboard(
                "crates/medal-tui/src/fullscreen.rs".to_owned()
            )]
        );
        assert!(!st.fullscreen.has_selection());
        assert!(!st.ctrl_c_armed());

        // 无选区时按 Alt+C 复制最后一条助手回复
        let alt_c = st.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT), 80, 14);
        assert_eq!(
            alt_c,
            vec![TuiAction::CopyToClipboard(
                "Check `crates/medal-tui/src/fullscreen.rs` please.\n\nSecond line content."
                    .to_owned()
            )]
        );

        // 长历史中向上滚后拖到底部以下可自动向下滚动扩展选区
        for idx in 0..20 {
            st.transcript.push(TranscriptEntry::Notice {
                text: format!("scroll line {idx}"),
                is_error: false,
            });
        }
        let mut long_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut long_buf);
        st.fullscreen.jump_top();
        render_fullscreen_workspace(&mut st, area, &mut long_buf);
        let start_scroll = st.fullscreen.scroll;
        st.handle_mouse_with_actions(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 2,
                row: 3,
                modifiers: KeyModifiers::NONE,
            },
            80,
            14,
        );
        st.handle_mouse_with_actions(
            MouseEvent {
                kind: MouseEventKind::Drag(MouseButton::Left),
                column: 10,
                row: 12,
                modifiers: KeyModifiers::NONE,
            },
            80,
            14,
        );
        assert!(st.fullscreen.scroll > start_scroll);
    }

    #[test]
    fn fullscreen_gutter_table_and_softwrap_extraction_work() {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let mut st = fullscreen_test_state(true);
        st.transcript.push(TranscriptEntry::AssistantMarkdown {
            markdown: "```rust\nlet bar = \"│\";\nlet next = 1;\n```\n\n| A | B |\n| --- | --- |\n| left | right |\n\nalpha bravo charlie delta echo foxtrot".to_owned(),
        });
        let area = Rect::new(0, 0, 26, 20);
        let mut buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf);

        let rows: Vec<String> = (0..20)
            .map(|r| {
                (0..26)
                    .map(|c| buf.cell((c, r)).unwrap().symbol())
                    .collect::<String>()
            })
            .collect();
        let code1 = rows
            .iter()
            .position(|r| r.contains("let bar"))
            .expect("code line 1");
        let code2 = code1 + 1;

        st.fullscreen.selection = Some(TextSelection {
            anchor: TextPoint {
                row: st.fullscreen.scroll + code1,
                col: 1,
            },
            head: TextPoint {
                row: st.fullscreen.scroll + code2,
                col: 2,
            },
            dragging: false,
        });
        let multi = st.fullscreen.extract_selected_text(&st.theme).unwrap();
        assert!(multi.contains("let bar = \"│\";"), "{multi:?}");
        assert!(!multi.contains("│   2"), "leaked gutter: {multi:?}");

        let tbl_row = rows
            .iter()
            .position(|r| r.contains("left"))
            .expect("table row");
        st.fullscreen.selection = Some(TextSelection {
            anchor: TextPoint {
                row: st.fullscreen.scroll + tbl_row,
                col: 0,
            },
            head: TextPoint {
                row: st.fullscreen.scroll + tbl_row,
                col: 20,
            },
            dragging: false,
        });
        let tbl = st.fullscreen.extract_selected_text(&st.theme).unwrap();
        assert!(tbl.starts_with('│'), "{tbl:?}");

        let prose_r1 = rows
            .iter()
            .position(|r| r.contains("alpha bravo"))
            .expect("prose row 1");
        st.fullscreen.selection = Some(TextSelection {
            anchor: TextPoint {
                row: st.fullscreen.scroll + prose_r1,
                col: 0,
            },
            head: TextPoint {
                row: st.fullscreen.scroll + prose_r1 + 1,
                col: 10,
            },
            dragging: false,
        });
        let prose = st.fullscreen.extract_selected_text(&st.theme).unwrap();
        assert!(prose.contains(' '), "missing soft-wrap space: {prose:?}");
        assert!(!prose.contains('\n'), "expected soft unwrap: {prose:?}");
    }

    #[test]
    fn fullscreen_zwj_word_bounds_ctrl_c_and_singular_toast_work() {
        use crate::wrap::display_width;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;

        let mut st = fullscreen_test_state(true);
        st.transcript.push(TranscriptEntry::AssistantMarkdown {
            markdown: "👨‍👩‍👧 family .. std::vec::Vec".to_owned(),
        });
        let area = Rect::new(0, 0, 40, 14);
        let mut buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf);

        let rows: Vec<String> = (0..14)
            .map(|r| {
                (0..40)
                    .map(|c| buf.cell((c, r)).unwrap().symbol())
                    .collect::<String>()
            })
            .collect();
        let fam_row = rows
            .iter()
            .position(|r| r.contains("family"))
            .expect("family row");
        st.fullscreen.selection = Some(TextSelection {
            anchor: TextPoint {
                row: st.fullscreen.scroll + fam_row,
                col: 0,
            },
            head: TextPoint {
                row: st.fullscreen.scroll + fam_row,
                col: 8,
            },
            dragging: false,
        });
        let fam_acts = st.handle_key(
            KeyEvent::new(KeyCode::Char('C'), KeyModifiers::CONTROL),
            40,
            14,
        );
        assert_eq!(
            fam_acts,
            vec![TuiAction::CopyToClipboard("👨‍👩‍👧 family".to_owned())]
        );

        let (line, meta) = st
            .fullscreen
            .line_with_meta(st.fullscreen.scroll + fam_row)
            .unwrap();
        let dots_byte = rows[fam_row].find("..").unwrap();
        let dots_col = u16::try_from(display_width(&rows[fam_row][..dots_byte])).unwrap();
        let (d_lo, d_hi) = word_bounds_at(line, dots_col, meta).unwrap();
        assert_eq!(
            extract_line_slice(line, meta, d_lo, Some(d_hi), false),
            ".."
        );
        let scoped_byte = rows[fam_row].find("std::vec").unwrap();
        let scoped_col = u16::try_from(display_width(&rows[fam_row][..scoped_byte])).unwrap();
        let (s_lo, s_hi) = word_bounds_at(line, scoped_col, meta).unwrap();
        assert_eq!(
            extract_line_slice(line, meta, s_lo, Some(s_hi), false),
            "std::vec::Vec"
        );
        let singular = st.trigger_copy("one\n".to_owned());
        assert_eq!(
            singular,
            vec![TuiAction::CopyToClipboard("one\n".to_owned())]
        );
        assert_eq!(st.active_copy_notice(), Some("Copied 1 line"));
    }

    #[test]
    fn fullscreen_expand_click_wheel_drift_and_shortcut_guards() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use serde_json::json;

        let mut st = fullscreen_test_state(true);
        st.transcript.push(TranscriptEntry::ToolExecution {
            call_id: "c_exp".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: "Bash(seq 1 10)".to_owned(),
            input: Some(json!({"command": "seq 1 10"})),
            output_preview: "ok".to_owned(),
            full_output: Some("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8".to_owned()),
            spill_path: None,
            original_output_bytes: None,
            loaded_spill_output: None,
            is_error: false,
            duration_ms: 50,
        });
        let area = Rect::new(0, 0, 80, 18);
        let mut buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf);
        let tool_row = (0..18)
            .find(|&r| {
                (0..80)
                    .map(|c| buf.cell((c, r)).unwrap().symbol())
                    .collect::<String>()
                    .contains("Bash(seq 1 10)")
            })
            .expect("tool row");

        assert!(send_click(&mut st, 4, tool_row, 80, 18).0);
        assert!(st.fullscreen.expanded_entries.contains_key(&1));
        render_fullscreen_workspace(&mut st, area, &mut buf);
        st.advance_clock(160);
        assert!(send_click(&mut st, 4, tool_row, 80, 18).0);
        assert!(!st.fullscreen.expanded_entries.contains_key(&1));
        assert!(!st.fullscreen.has_selection());

        st.advance_clock(160);
        send_click(&mut st, 4, tool_row, 80, 18);
        st.handle_mouse_with_actions(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 4,
                row: tool_row,
                modifiers: KeyModifiers::NONE,
            },
            80,
            18,
        );
        st.advance_clock(80);
        let (_, acts_after_wheel) = send_click(&mut st, 4, tool_row, 80, 18);
        assert_eq!(acts_after_wheel, Vec::new());

        st.fullscreen.expanded_entries.clear();
        st.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::ALT), 80, 18);
        assert!(st.fullscreen.expanded_entries.contains_key(&1));
        st.apply_tui_event(
            crate::state::TuiEvent::MarkdownLineNumbersUpdated(false),
            80,
        );
        assert!(st.fullscreen.expanded_entries.contains_key(&1));

        for action_clear in [0u8, 1, 2, 3] {
            st.fullscreen.selection = Some(TextSelection {
                anchor: TextPoint { row: 0, col: 0 },
                head: TextPoint { row: 0, col: 3 },
                dragging: false,
            });
            match action_clear {
                0 => {
                    st.handle_key(
                        KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
                        80,
                        18,
                    );
                }
                1 => st.handle_paste("abc"),
                2 => st.apply_tui_event(crate::state::TuiEvent::OpenHelp, 80),
                _ => {
                    st.overlay = None;
                    st.apply_tui_event(crate::state::TuiEvent::MouseScrollUpdated(false), 80);
                }
            }
            assert!(!st.fullscreen.has_selection(), "case {action_clear}");
        }
    }

    fn key(code: crossterm::event::KeyCode) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }

    fn find_substring_cell(buf: &Buffer, area: Rect, needle: &str) -> Option<(u16, u16)> {
        for y in area.y..area.y.saturating_add(area.height) {
            let row_str: String = (area.x..area.x.saturating_add(area.width))
                .filter_map(|x| buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
                .collect();
            if let Some(byte_idx) = row_str.find(needle) {
                let col_offset = display_width(&row_str[..byte_idx]);
                return Some((
                    area.x
                        .saturating_add(u16::try_from(col_offset).unwrap_or(0)),
                    y,
                ));
            }
        }
        None
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn progressive_click_flow_peek_step_cap_safe_body_copy_and_drawer() {
        use serde_json::json;

        let mut st = fullscreen_test_state(false);
        let raw_cmd = (1..=14)
            .map(|i| format!("echo step_{i}"))
            .collect::<Vec<_>>()
            .join(" && ");
        let long_out = (1..=160)
            .map(|i| format!("out_line_{i:03}"))
            .collect::<Vec<_>>()
            .join("\n");
        let hdr =
            crate::transcript::format_tool_header("shell_exec", Some(&json!({"command": raw_cmd})));
        st.transcript.push(TranscriptEntry::ToolExecution {
            call_id: "c_prog".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: hdr,
            input: Some(json!({"command": raw_cmd, "cwd": "crates/medal-tui"})),
            output_preview: "out_line_001".to_owned(),
            full_output: Some(long_out.clone()),
            spill_path: None,
            original_output_bytes: None,
            loaded_spill_output: None,
            is_error: false,
            duration_ms: 250,
        });

        let area = Rect::new(0, 0, 100, 45);
        let mut buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf);
        let stage0 = buf_text(&buf, area);
        assert!(stage0.contains("[Peek +24]"), "{stage0}");
        assert!(!stage0.contains("(/fs to expand)"), "{stage0}");

        // 1. Click card (Collapsed -> Peek(24))
        let (px, py) = find_substring_cell(&buf, area, "[Peek +24]").expect("peek pill");
        assert!(send_click(&mut st, px + 1, py, 100, 45).0);
        assert_eq!(
            st.fullscreen.expanded_entries.get(&1).copied(),
            Some(ToolExpandLevel::Peek { output_limit: 24 })
        );

        let mut peek_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut peek_buf);
        let peek_text = buf_text(&peek_buf, area);
        assert!(peek_text.contains("more cmd line(s)"), "{peek_text}");
        assert!(peek_text.contains("out_line_024"), "{peek_text}");
        assert!(!peek_text.contains("out_line_025"), "{peek_text}");
        assert!(peek_text.contains("[+30 more (136 left)]"), "{peek_text}");

        // 2. Clicking a body line inside Peek does NOT collapse
        let (bx, by) = find_substring_cell(&peek_buf, area, "out_line_005").expect("body line");
        st.advance_clock(600);
        let (changed, acts) = send_click(&mut st, bx + 2, by, 100, 45);
        assert!(!changed);
        assert_eq!(acts, Vec::new());
        assert_eq!(
            st.fullscreen.expanded_entries.get(&1).copied(),
            Some(ToolExpandLevel::Peek { output_limit: 24 })
        );

        // 3. Click [Copy cmd] copies the EXACT raw command (not multi-line formatted)
        let (cx, cy) = find_substring_cell(&peek_buf, area, "[Copy cmd]").expect("copy cmd pill");
        st.advance_clock(600);
        let (_, copy_acts) = send_click(&mut st, cx + 2, cy, 100, 45);
        assert_eq!(copy_acts, vec![TuiAction::CopyToClipboard(raw_cmd)]);
        assert!(
            st.active_copy_notice()
                .is_some_and(|m| m.contains("Copied command"))
        );

        // 4. Click [+30 more] -> Peek(54) -> repeat until capped at 120
        let (mx, my) = find_substring_cell(&peek_buf, area, "[+30 more").expect("more pill");
        st.advance_clock(600);
        assert!(send_click(&mut st, mx + 2, my, 100, 45).0);
        assert_eq!(
            st.fullscreen.expanded_entries.get(&1).copied(),
            Some(ToolExpandLevel::Peek { output_limit: 54 })
        );

        // Scroll to bottom and click [+30 more] repeatedly until capped at 120
        for expected in [84usize, 114, 120] {
            st.fullscreen.jump_bottom();
            let mut b = Buffer::empty(area);
            render_fullscreen_workspace(&mut st, area, &mut b);
            let (x, y) = find_substring_cell(&b, area, "more (").expect("step pill");
            st.advance_clock(600);
            assert!(send_click(&mut st, x + 2, y, 100, 45).0);
            assert_eq!(
                st.fullscreen.expanded_entries.get(&1).copied(),
                Some(ToolExpandLevel::Peek {
                    output_limit: expected
                })
            );
        }

        // At cap 120: shows [Open Drawer (all 160 lines)] and clicking it opens ToolInspector on entry 1
        st.fullscreen.jump_bottom();
        let mut cap_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut cap_buf);
        let cap_text = buf_text(&cap_buf, area);
        assert!(
            cap_text.contains("[Open Drawer (all 160 lines)]"),
            "{cap_text}"
        );
        let (ox, oy) =
            find_substring_cell(&cap_buf, area, "[Open Drawer (all 160 lines)]").expect("drawer");
        st.advance_clock(600);
        assert!(send_click(&mut st, ox + 2, oy, 100, 45).0);
        assert!(matches!(
            st.overlay,
            Some(crate::popup::ActiveOverlay::ToolInspector(ref insp)) if insp.entry_idx == 1
        ));

        // Close drawer, click [Collapse] pill -> back to Collapsed
        st.overlay = None;
        let (kx, ky) = find_substring_cell(&cap_buf, area, "[Collapse]").expect("collapse pill");
        st.advance_clock(600);
        assert!(send_click(&mut st, kx + 2, ky, 100, 45).0);
        assert!(!st.fullscreen.expanded_entries.contains_key(&1));
    }

    #[test]
    fn per_tool_live_peek_expands_only_clicked_running_tool() {
        use serde_json::json;

        let mut st = fullscreen_test_state(false);
        let tid = TurnId::new();
        let cid1 = ToolCallId::new("live_1").unwrap();
        let cid2 = ToolCallId::new("live_2").unwrap();
        st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 100);
        st.apply_agent_event(
            AgentEvent::ToolStarted {
                turn_id: tid,
                call_id: cid1.clone(),
                tool_name: "shell_exec".to_owned(),
                input: Some(json!({"command": "cmd_one_a && cmd_one_b && cmd_one_c"})),
            },
            100,
        );
        st.apply_agent_event(
            AgentEvent::ToolStarted {
                turn_id: tid,
                call_id: cid2.clone(),
                tool_name: "shell_exec".to_owned(),
                input: Some(json!({"command": "cmd_two_alpha && cmd_two_beta"})),
            },
            100,
        );
        for i in 1..=30 {
            st.apply_agent_event(
                AgentEvent::ToolProgress {
                    turn_id: tid,
                    call_id: cid1.clone(),
                    message: format!("t1_prog_{i:02}"),
                },
                100,
            );
            st.apply_agent_event(
                AgentEvent::ToolProgress {
                    turn_id: tid,
                    call_id: cid2.clone(),
                    message: format!("t2_prog_{i:02}"),
                },
                100,
            );
        }

        let area = Rect::new(0, 0, 100, 40);
        let mut buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf);
        let (x1, y1) = find_substring_cell(&buf, area, "cmd_one_a").expect("tool 1 header");
        assert!(send_click(&mut st, x1, y1, 100, 40).0);
        assert!(st.fullscreen.expanded_live_tools.contains(&cid1));
        assert!(!st.fullscreen.expanded_live_tools.contains(&cid2));

        let mut peek_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut peek_buf);
        let txt = buf_text(&peek_buf, area);
        assert!(txt.contains("$ cmd_one_a &&"), "{txt}");
        assert!(txt.contains("t1_prog_07"), "{txt}"); // 30 - 24 + 1 = 07
        assert!(!txt.contains("t1_prog_06"), "{txt}"); // capped at 24 lines
        assert!(!txt.contains("$ cmd_two_alpha &&"), "{txt}"); // sibling stays collapsed
    }

    #[test]
    fn narrow_wrapped_tool_card_pills_remain_clickable_on_wrapped_visual_rows() {
        use serde_json::json;

        let mut st = fullscreen_test_state(false);
        let raw_cmd = (1..=6)
            .map(|i| format!("echo wrapped_arg_{i}"))
            .collect::<Vec<_>>()
            .join(" && ");
        let long_out = (1..=160)
            .map(|i| format!("row_{i:03}"))
            .collect::<Vec<_>>()
            .join("\n");
        let hdr =
            crate::transcript::format_tool_header("shell_exec", Some(&json!({"command": raw_cmd})));
        st.transcript.push(TranscriptEntry::ToolExecution {
            call_id: "c_narrow".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: hdr,
            input: Some(json!({"command": raw_cmd, "cwd": "crates/medal-tui"})),
            output_preview: "row_001".to_owned(),
            full_output: Some(long_out),
            spill_path: Some("/tmp/narrow-spill.log".to_owned()),
            original_output_bytes: Some(128 * 1024),
            loaded_spill_output: None,
            is_error: false,
            duration_ms: 420,
        });

        // Width 60 (body_w = 59) wraps Stage 0 spilled footer & Stage 1 footer onto 2 visual rows
        let area = Rect::new(0, 0, 60, 45);
        let mut s0_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut s0_buf);
        let s0_txt = buf_text(&s0_buf, area);
        assert!(s0_txt.contains("[Inspect]"), "{s0_txt}");

        // Find the footer [Inspect] on its wrapped row (distinct from the header row)
        let (peek_x, peek_y) = find_substring_cell(&s0_buf, area, "[Peek +24]").expect("peek pill");
        // Verify Stage 0 footer wraps onto 2 rows at width 60 (spilled tag pushes [Inspect] onto next row)
        let footer_inspect = (peek_y..area.height)
            .find_map(|y| find_substring_cell(&s0_buf, Rect::new(0, y, 60, 1), "[Inspect]"))
            .expect("footer [Inspect] pill");
        assert!(
            footer_inspect.1 > peek_y || footer_inspect.0 > peek_x,
            "expected footer [Inspect] after [Peek +24]"
        );

        // Clicking [Inspect] on the wrapped row must open ToolInspector
        assert!(send_click(&mut st, footer_inspect.0 + 1, footer_inspect.1, 60, 45).0);
        assert!(matches!(
            st.overlay,
            Some(crate::popup::ActiveOverlay::ToolInspector(ref insp)) if insp.entry_idx == 1
        ));
        st.overlay = None;

        // Now expand to Stage 1 Peek via clicking [Peek +24]
        st.advance_clock(600);
        assert!(send_click(&mut st, peek_x + 1, peek_y, 60, 45).0);
        assert_eq!(
            st.fullscreen.expanded_entries.get(&1).copied(),
            Some(ToolExpandLevel::Peek { output_limit: 24 })
        );

        // Render Stage 1 at width 60: footer `[+30 more (136 left)] [Open Drawer] [Copy output] [Collapse]` wraps onto 2 visual rows!
        st.fullscreen.jump_bottom();
        let mut s1_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut s1_buf);
        let (more_x, more_y) =
            find_substring_cell(&s1_buf, area, "[+30 more").expect("stage1 more pill");
        let (collapse_x, collapse_y) = (more_y..area.height)
            .find_map(|y| find_substring_cell(&s1_buf, Rect::new(0, y, 60, 1), "[Collapse]"))
            .expect("stage1 wrapped [Collapse] pill");
        assert!(
            collapse_y > more_y,
            "expected Stage 1 footer [Collapse] to wrap onto a second visual row (more_y={more_y}, collapse_y={collapse_y}, more_x={more_x})\n{}",
            buf_text(&s1_buf, area)
        );

        // Clicking [Collapse] on the wrapped second visual row MUST collapse the card!
        st.advance_clock(600);
        assert!(send_click(&mut st, collapse_x + 2, collapse_y, 60, 45).0);
        assert!(!st.fullscreen.expanded_entries.contains_key(&1));
    }

    #[test]
    fn command_report_expand_and_more_clicks_reveal_lines_and_clamp_step_label() {
        let mut st = fullscreen_test_state(false);
        let body_150 = (1..=150)
            .map(|i| format!("report_line_{i:03}"))
            .collect::<Vec<_>>()
            .join("\n");
        st.transcript.push(TranscriptEntry::CommandReport {
            title: "Audit Report".to_owned(),
            body: body_150,
            is_diff: false,
        });

        let area = Rect::new(0, 0, 100, 40);
        let mut buf0 = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf0);
        let txt0 = buf_text(&buf0, area);
        assert!(txt0.contains("report_line_080"), "{txt0}");
        assert!(!txt0.contains("report_line_081"), "{txt0}");
        assert!(txt0.contains("[Expand]"), "{txt0}");

        // First click on [Expand] MUST immediately reveal 30 more lines (80 -> 110)
        let (ex, ey) = find_substring_cell(&buf0, area, "[Expand]").expect("expand pill");
        assert!(send_click(&mut st, ex + 1, ey, 100, 40).0);
        assert_eq!(
            st.fullscreen.expanded_entries.get(&1).copied(),
            Some(ToolExpandLevel::Peek { output_limit: 110 })
        );

        st.fullscreen.jump_bottom();
        let mut buf1 = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf1);
        let txt1 = buf_text(&buf1, area);
        assert!(txt1.contains("report_line_110"), "{txt1}");
        assert!(!txt1.contains("report_line_111"), "{txt1}");
        assert!(txt1.contains("[+30 more (40 left)]"), "{txt1}");

        // Second click on [+30 more (40 left)] -> 140 lines, and next pill MUST clamp to [+10 more (10 left)]!
        let (m1x, m1y) =
            find_substring_cell(&buf1, area, "[+30 more (40 left)]").expect("more 30 pill");
        st.advance_clock(600);
        assert!(send_click(&mut st, m1x + 2, m1y, 100, 40).0);
        assert_eq!(
            st.fullscreen.expanded_entries.get(&1).copied(),
            Some(ToolExpandLevel::Peek { output_limit: 140 })
        );

        st.fullscreen.jump_bottom();
        let mut buf2 = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf2);
        let txt2 = buf_text(&buf2, area);
        assert!(txt2.contains("report_line_140"), "{txt2}");
        assert!(!txt2.contains("report_line_141"), "{txt2}");
        assert!(
            txt2.contains("[+10 more (10 left)]"),
            "expected clamped [+10 more (10 left)], got:\n{txt2}"
        );

        // Third click on [+10 more (10 left)] reveals all remaining lines up to 150
        let (m2x, m2y) =
            find_substring_cell(&buf2, area, "[+10 more (10 left)]").expect("more 10 pill");
        st.advance_clock(600);
        assert!(send_click(&mut st, m2x + 2, m2y, 100, 40).0);
        st.fullscreen.jump_bottom();
        let mut buf3 = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf3);
        let txt3 = buf_text(&buf3, area);
        assert!(txt3.contains("report_line_150"), "{txt3}");
        assert!(!txt3.contains("more ("), "{txt3}");
    }
}
