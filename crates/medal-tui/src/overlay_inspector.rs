//! Stage 2 独立可滚动双标签工具/详情检视抽屉（`ToolInspector`）：
//! 支持 Command（`syntect` 语法高亮，无 2048B 截断）与 Output（词级 Diff 高亮与行号）、
//! `/` 实时搜索与 `n`/`N` 跳转、`[`/`]` 跨条目切换、按需懒加载磁盘溢写文件及全屏鼠标交互。

use std::cell::{Cell, RefCell};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use serde_json::Value;

use crate::chrome::render_key_hint_spans;
use crate::composer::SingleLineInput;
use crate::diff::{looks_like_unified_diff, render_unified_diff_capped};
use crate::markdown::highlight_lines_untruncated;
use crate::popup::escape_untrusted_text;
use crate::state::TuiAction;
use crate::theme::ThemePalette;
use crate::transcript::{
    MAX_INSPECTOR_JSON_BYTES, TranscriptEntry, TranscriptLog,
    format_bounded_pretty_json_with_limit, format_shell_command_lines,
};
use crate::wrap::{
    display_width, grapheme_display_width, truncate_line_to_width, truncate_str_to_width, wrap_line,
};

/// Stage 2 `ToolInspector` 详情抽屉的活动标签页。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InspectorTab {
    /// Tab 1：格式化命令 / 结构化入参视图（带 `syntect` 语法高亮）。
    Command,
    /// Tab 2：完整工具输出 / Diff / 报表视图。
    #[default]
    Output,
}

#[derive(Debug, Clone, Copy, Default)]
struct InspectorHitRects {
    tab_command: Rect,
    tab_output: Rect,
    btn_copy: Rect,
    btn_wrap: Rect,
    btn_load_spill: Rect,
    btn_close: Rect,
}

/// Stage 2 独立可滚动双标签 `ToolInspector` 模态抽屉状态（Inline 与 Fullscreen 模式通用）。
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct ToolInspectorOverlayState {
    /// 当前聚焦的 `TranscriptLog` 条目索引。
    pub entry_idx: usize,
    /// 打开抽屉时的 `TuiState::transcript_generation`（用于异步溢写加载防串会话校验）。
    pub transcript_generation: u64,
    /// 当前活动标签页（`Command` / `Output`）。
    pub active_tab: InspectorTab,
    /// 是否启用软折行（默认 `true`）。
    pub wrap: bool,
    /// 当前垂直滚动顶行偏移（视觉行下标）。
    pub scroll: usize,
    /// 当前水平滚动列偏移（仅在 `wrap == false` 时生效）。
    pub h_scroll: usize,
    /// 是否处于 `/` 实时搜索输入模式。
    pub searching: bool,
    /// 当前搜索关键词。
    pub search_query: String,
    /// 搜索框光标字节偏移。
    pub(crate) search_cursor: usize,
    /// 命中当前搜索词的逻辑行下标集合（按升序排列）。
    pub match_lines: Vec<usize>,
    /// 当前聚焦命中项在 `match_lines` 中的下标。
    pub active_match: usize,
    /// 是否正在等待异步加载溢写文件。
    pub loading_spill: bool,
    /// 底部/横幅状态反馈消息 `(文本, 是否为错误)`。
    pub status_msg: Option<(String, bool)>,
    last_body_meta: Cell<(usize, usize)>,
    last_content_w: Cell<u16>,
    last_logical_to_visual: RefCell<Vec<usize>>,
    last_hit_rects: Cell<InspectorHitRects>,
}

impl ToolInspectorOverlayState {
    /// 构造指向指定 `entry_idx` 的 `ToolInspector` 抽屉状态，并智能选择默认标签页。
    pub fn new(entry_idx: usize, transcript: &TranscriptLog) -> Self {
        let default_tab = transcript
            .entries()
            .get(entry_idx)
            .map_or(InspectorTab::Output, default_tab_for_entry);
        Self {
            entry_idx,
            transcript_generation: transcript.revision(),
            active_tab: default_tab,
            wrap: true,
            scroll: 0,
            h_scroll: 0,
            searching: false,
            search_query: String::new(),
            search_cursor: 0,
            match_lines: Vec::new(),
            active_match: 0,
            loading_spill: false,
            status_msg: None,
            last_body_meta: Cell::new((0, 0)),
            last_content_w: Cell::new(0),
            last_logical_to_visual: RefCell::new(Vec::new()),
            last_hit_rects: Cell::new(InspectorHitRects::default()),
        }
    }

    /// 计算底部停靠抽屉高度（约占可用视口高度的 70%，矮终端平滑降级）。
    pub fn desired_height(&self, max_height: u16) -> u16 {
        if max_height <= 8 {
            return max_height.max(1);
        }
        let target = (u32::from(max_height).saturating_mul(7) / 10).max(10);
        u16::try_from(target)
            .unwrap_or(max_height)
            .min(max_height)
            .max(8)
    }

    /// 当后台溢写文件加载回执到达时刷新抽屉状态与搜索命中。
    pub fn on_spill_loaded(
        &mut self,
        entry_idx: usize,
        result: Result<(), &str>,
        transcript: &TranscriptLog,
    ) {
        if self.entry_idx != entry_idx {
            return;
        }
        self.loading_spill = false;
        match result {
            Ok(()) => {
                self.status_msg = Some(("Loaded full spilled output".to_owned(), false));
                self.last_logical_to_visual.borrow_mut().clear();
                self.recompute_matches(transcript);
            }
            Err(err) => {
                self.status_msg = Some((format!("Failed to load spill file: {err}"), true));
            }
        }
    }

    /// 处理键盘事件；返回 `(keep_open, actions)`。
    #[allow(clippy::too_many_lines)]
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        transcript: &TranscriptLog,
    ) -> (bool, Vec<TuiAction>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let no_ctrl_alt = !ctrl && !alt;

        if self.searching {
            return self.handle_search_key(key, transcript);
        }

        if ctrl && key.code == KeyCode::Char('o') {
            return (false, Vec::new());
        }

        let (total, visible) = self.last_body_meta.get();
        let has_layout = total > 0 || visible > 0;
        let page_step = visible.saturating_sub(2).max(1);
        let max_scroll = total.saturating_sub(visible.max(1));
        let clamped_scroll = if has_layout {
            self.scroll.min(max_scroll)
        } else {
            self.scroll
        };

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if key.code == KeyCode::Esc || no_ctrl_alt => {
                return (false, Vec::new());
            }
            KeyCode::Tab => {
                self.active_tab = match self.active_tab {
                    InspectorTab::Command => InspectorTab::Output,
                    InspectorTab::Output => InspectorTab::Command,
                };
                self.scroll = 0;
                self.h_scroll = 0;
                self.last_logical_to_visual.borrow_mut().clear();
                self.recompute_matches(transcript);
            }
            KeyCode::Char('1') if no_ctrl_alt => {
                self.active_tab = InspectorTab::Command;
                self.scroll = 0;
                self.h_scroll = 0;
                self.last_logical_to_visual.borrow_mut().clear();
                self.recompute_matches(transcript);
            }
            KeyCode::Char('2') if no_ctrl_alt => {
                self.active_tab = InspectorTab::Output;
                self.scroll = 0;
                self.h_scroll = 0;
                self.last_logical_to_visual.borrow_mut().clear();
                self.recompute_matches(transcript);
            }
            KeyCode::Up | KeyCode::Char('k') if key.code == KeyCode::Up || no_ctrl_alt => {
                self.scroll = clamped_scroll.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') if key.code == KeyCode::Down || no_ctrl_alt => {
                self.scroll = if has_layout {
                    clamped_scroll.saturating_add(1).min(max_scroll)
                } else {
                    self.scroll.saturating_add(1)
                };
            }
            KeyCode::PageUp => {
                self.scroll = clamped_scroll.saturating_sub(page_step);
            }
            KeyCode::PageDown => {
                self.scroll = if has_layout {
                    clamped_scroll.saturating_add(page_step).min(max_scroll)
                } else {
                    self.scroll.saturating_add(page_step)
                };
            }
            KeyCode::Char('u') if ctrl => {
                self.scroll = clamped_scroll.saturating_sub(page_step);
            }
            KeyCode::Char('d') if ctrl => {
                self.scroll = if has_layout {
                    clamped_scroll.saturating_add(page_step).min(max_scroll)
                } else {
                    self.scroll.saturating_add(page_step)
                };
            }
            KeyCode::Home | KeyCode::Char('g') if key.code == KeyCode::Home || no_ctrl_alt => {
                self.scroll = 0;
            }
            KeyCode::End | KeyCode::Char('G') if key.code == KeyCode::End || no_ctrl_alt => {
                self.scroll = max_scroll;
            }
            KeyCode::Left if !self.wrap => {
                self.h_scroll = self.h_scroll.saturating_sub(4);
            }
            KeyCode::Right if !self.wrap => {
                self.h_scroll = self.h_scroll.saturating_add(4);
            }
            KeyCode::Char('w') if no_ctrl_alt => {
                self.wrap = !self.wrap;
                self.scroll = 0;
                self.h_scroll = 0;
                self.last_logical_to_visual.borrow_mut().clear();
            }
            KeyCode::Char('/') if no_ctrl_alt => {
                self.searching = true;
                self.search_cursor = self.search_query.len();
            }
            KeyCode::Char('n') if no_ctrl_alt => {
                self.jump_match(true, transcript);
            }
            KeyCode::Char('N') if no_ctrl_alt => {
                self.jump_match(false, transcript);
            }
            KeyCode::Char('[') if no_ctrl_alt => {
                self.cycle_entry(false, transcript);
            }
            KeyCode::Char(']') if no_ctrl_alt => {
                self.cycle_entry(true, transcript);
            }
            KeyCode::Char('c') if no_ctrl_alt => {
                return (true, self.copy_active_tab(transcript));
            }
            KeyCode::Char('y') if no_ctrl_alt => {
                return (true, self.copy_raw_command(transcript));
            }
            KeyCode::Char('l') if no_ctrl_alt => {
                return (true, self.request_load_spill(transcript));
            }
            _ => {}
        }
        (true, Vec::new())
    }

    /// 处理搜索框内的 Bracketed Paste 文本粘贴。
    pub fn handle_paste(&mut self, raw: &str, transcript: &TranscriptLog) {
        if !self.searching {
            return;
        }
        SingleLineInput::paste_into(&mut self.search_query, &mut self.search_cursor, raw);
        self.recompute_matches(transcript);
        if let Some(&first_line) = self.match_lines.first() {
            self.active_match = 0;
            self.scroll = self.visual_row_for_logical(first_line, transcript);
        }
    }

    /// 处理全屏模式下的鼠标事件（滚轮滚动正文、点击标签与操作胶囊）。
    /// 返回 `(changed, keep_open, actions)`。
    pub fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        transcript: &TranscriptLog,
    ) -> (bool, bool, Vec<TuiAction>) {
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                let (total, visible) = self.last_body_meta.get();
                let has_layout = total > 0 || visible > 0;
                let max_scroll = total.saturating_sub(visible.max(1));
                let base = if has_layout {
                    self.scroll.min(max_scroll)
                } else {
                    self.scroll
                };
                let next = base.saturating_sub(3);
                let changed = next != base || next != self.scroll;
                self.scroll = next;
                (changed, true, Vec::new())
            }
            MouseEventKind::ScrollDown => {
                let (total, visible) = self.last_body_meta.get();
                let has_layout = total > 0 || visible > 0;
                let max_scroll = total.saturating_sub(visible.max(1));
                let base = if has_layout {
                    self.scroll.min(max_scroll)
                } else {
                    self.scroll
                };
                let next = if has_layout {
                    base.saturating_add(3).min(max_scroll)
                } else {
                    base.saturating_add(3)
                };
                let changed = next != base || next != self.scroll;
                self.scroll = next;
                (changed, true, Vec::new())
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let rects = self.last_hit_rects.get();
                let col = mouse.column;
                let row = mouse.row;
                if rect_contains(rects.btn_close, col, row) {
                    return (true, false, Vec::new());
                }
                if rect_contains(rects.tab_command, col, row) {
                    if self.active_tab != InspectorTab::Command {
                        self.active_tab = InspectorTab::Command;
                        self.scroll = 0;
                        self.h_scroll = 0;
                        self.last_logical_to_visual.borrow_mut().clear();
                        self.recompute_matches(transcript);
                        return (true, true, Vec::new());
                    }
                    return (false, true, Vec::new());
                }
                if rect_contains(rects.tab_output, col, row) {
                    if self.active_tab != InspectorTab::Output {
                        self.active_tab = InspectorTab::Output;
                        self.scroll = 0;
                        self.h_scroll = 0;
                        self.last_logical_to_visual.borrow_mut().clear();
                        self.recompute_matches(transcript);
                        return (true, true, Vec::new());
                    }
                    return (false, true, Vec::new());
                }
                if rect_contains(rects.btn_copy, col, row) {
                    return (true, true, self.copy_active_tab(transcript));
                }
                if rect_contains(rects.btn_wrap, col, row) {
                    self.wrap = !self.wrap;
                    self.scroll = 0;
                    self.h_scroll = 0;
                    self.last_logical_to_visual.borrow_mut().clear();
                    return (true, true, Vec::new());
                }
                if rect_contains(rects.btn_load_spill, col, row) {
                    let acts = self.request_load_spill(transcript);
                    return (!acts.is_empty(), true, acts);
                }
                (false, true, Vec::new())
            }
            _ => (false, true, Vec::new()),
        }
    }

    fn visual_row_for_logical(&self, logical_idx: usize, transcript: &TranscriptLog) -> usize {
        if !self.wrap {
            return logical_idx;
        }
        {
            let cached = self.last_logical_to_visual.borrow();
            if !cached.is_empty() {
                return cached.get(logical_idx).copied().unwrap_or(logical_idx);
            }
        }
        let content_w = self.last_content_w.get();
        if content_w == 0 {
            return logical_idx;
        }
        let Some(entry) = transcript.entries().get(self.entry_idx) else {
            return logical_idx;
        };
        let (_, map) = build_inspector_visual_lines(
            entry,
            self.active_tab,
            content_w,
            true,
            0,
            "",
            None,
            &ThemePalette::adaptive(false),
        );
        let target = map.get(logical_idx).copied().unwrap_or(logical_idx);
        *self.last_logical_to_visual.borrow_mut() = map;
        target
    }

    fn handle_search_key(
        &mut self,
        key: KeyEvent,
        transcript: &TranscriptLog,
    ) -> (bool, Vec<TuiAction>) {
        match key.code {
            KeyCode::Enter => {
                self.searching = false;
                self.recompute_matches(transcript);
                if let Some(&line_idx) = self.match_lines.get(self.active_match) {
                    self.scroll = self.visual_row_for_logical(line_idx, transcript);
                }
            }
            KeyCode::Esc => {
                self.searching = false;
                self.search_query.clear();
                self.search_cursor = 0;
                self.match_lines.clear();
                self.active_match = 0;
            }
            _ => {
                let prev = self.search_query.clone();
                if SingleLineInput::edit_key(&mut self.search_query, &mut self.search_cursor, key)
                    && self.search_query != prev
                {
                    self.recompute_matches(transcript);
                    if let Some(&first_line) = self.match_lines.first() {
                        self.active_match = 0;
                        self.scroll = self.visual_row_for_logical(first_line, transcript);
                    }
                }
            }
        }
        (true, Vec::new())
    }

    fn recompute_matches(&mut self, transcript: &TranscriptLog) {
        self.match_lines.clear();
        self.active_match = 0;
        let query = self.search_query.trim();
        if query.is_empty() {
            return;
        }
        let needle = query.to_lowercase();
        let Some(entry) = transcript.entries().get(self.entry_idx) else {
            return;
        };
        let plain_lines = extract_tab_plain_lines(entry, self.active_tab);
        for (idx, line) in plain_lines.iter().enumerate() {
            if line.to_lowercase().contains(&needle) {
                self.match_lines.push(idx);
            }
        }
    }

    fn jump_match(&mut self, forward: bool, transcript: &TranscriptLog) {
        if self.search_query.trim().is_empty() {
            return;
        }
        if self.match_lines.is_empty() {
            self.recompute_matches(transcript);
        }
        let len = self.match_lines.len();
        if len == 0 {
            self.status_msg = Some(("No matches found".to_owned(), false));
            return;
        }
        self.active_match = if forward {
            (self.active_match + 1) % len
        } else {
            self.active_match.checked_sub(1).unwrap_or(len - 1)
        };
        let logical_idx = self.match_lines[self.active_match];
        self.scroll = self.visual_row_for_logical(logical_idx, transcript);
    }

    fn cycle_entry(&mut self, next: bool, transcript: &TranscriptLog) {
        let indices = transcript.expandable_indices();
        if indices.len() <= 1 {
            return;
        }
        let cur_pos = indices
            .iter()
            .position(|&idx| idx == self.entry_idx)
            .unwrap_or(indices.len() - 1);
        let new_pos = if next {
            (cur_pos + 1) % indices.len()
        } else {
            cur_pos.checked_sub(1).unwrap_or(indices.len() - 1)
        };
        self.entry_idx = indices[new_pos];
        self.scroll = 0;
        self.h_scroll = 0;
        self.loading_spill = false;
        self.status_msg = None;
        self.last_logical_to_visual.borrow_mut().clear();
        if let Some(entry) = transcript.entries().get(self.entry_idx) {
            self.active_tab = default_tab_for_entry(entry);
        }
        self.recompute_matches(transcript);
    }

    fn copy_active_tab(&mut self, transcript: &TranscriptLog) -> Vec<TuiAction> {
        let Some(entry) = transcript.entries().get(self.entry_idx) else {
            return Vec::new();
        };
        let (text, kind) = match self.active_tab {
            InspectorTab::Command => (entry.raw_command_text(), "command"),
            InspectorTab::Output => (entry.output_copy_text(), "output"),
        };
        if let Some(content) = text {
            let chars = content.chars().count();
            self.status_msg = Some((format!("Copied {kind} ({chars} chars)"), false));
            vec![TuiAction::CopyToClipboard(content)]
        } else {
            self.status_msg = Some((format!("No {kind} to copy"), false));
            Vec::new()
        }
    }

    fn copy_raw_command(&mut self, transcript: &TranscriptLog) -> Vec<TuiAction> {
        let Some(entry) = transcript.entries().get(self.entry_idx) else {
            return Vec::new();
        };
        if let Some(cmd) = entry.raw_command_text() {
            let chars = cmd.chars().count();
            self.status_msg = Some((format!("Copied raw command ({chars} chars)"), false));
            vec![TuiAction::CopyToClipboard(cmd)]
        } else {
            self.status_msg = Some(("No command to copy".to_owned(), false));
            Vec::new()
        }
    }

    fn request_load_spill(&mut self, transcript: &TranscriptLog) -> Vec<TuiAction> {
        let Some(TranscriptEntry::ToolExecution {
            spill_path: Some(path),
            loaded_spill_output: None,
            ..
        }) = transcript.entries().get(self.entry_idx)
        else {
            return Vec::new();
        };
        if self.loading_spill {
            return Vec::new();
        }
        self.loading_spill = true;
        self.status_msg = Some(("Loading full spilled output…".to_owned(), false));
        vec![TuiAction::LoadSpillFile {
            entry_idx: self.entry_idx,
            spill_path: path.clone(),
            transcript_generation: self.transcript_generation,
        }]
    }

    /// 渲染 `ToolInspector` 双标签详情抽屉，搜索编辑态下返回硬件光标坐标。
    #[allow(clippy::too_many_lines)]
    pub fn render(
        &self,
        transcript: &TranscriptLog,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> Option<(u16, u16)> {
        self.last_hit_rects.set(InspectorHitRects::default());
        if area.width < 20 || area.height < 6 {
            self.last_body_meta.set((0, 0));
            if area.width > 0 && area.height > 0 {
                let notice = truncate_str_to_width("Inspector (Esc)", usize::from(area.width));
                Line::from(Span::styled(notice, theme.dim))
                    .render(Rect::new(area.x, area.y, area.width, 1), buf);
            }
            return None;
        }
        let Some(entry) = transcript.entries().get(self.entry_idx) else {
            self.last_body_meta.set((0, 0));
            let notice = truncate_str_to_width("Inspector (Esc)", usize::from(area.width));
            Line::from(Span::styled(notice, theme.dim))
                .render(Rect::new(area.x, area.y, area.width, 1), buf);
            return None;
        };

        let mut rects = InspectorHitRects::default();
        let expandables = transcript.expandable_indices();
        let pos = expandables
            .iter()
            .position(|&i| i == self.entry_idx)
            .map_or(1, |p| p + 1);
        let total_exp = expandables.len().max(1);

        // Row 0: Top title bar
        let title_y = area.y;
        let close_label = "[Esc close]";
        let close_w = display_width(close_label);
        let left_title = format_inspector_title(entry, pos, total_exp);
        let avail_top = usize::from(area.width).saturating_sub(2);
        let left_budget = avail_top.saturating_sub(close_w + 1);
        let clipped_left = truncate_str_to_width(&left_title, left_budget);
        let pad_top = avail_top
            .saturating_sub(display_width(&clipped_left))
            .saturating_sub(close_w);
        let close_x = area
            .x
            .saturating_add(u16::try_from(1 + display_width(&clipped_left) + pad_top).unwrap_or(0));
        rects.btn_close = Rect::new(close_x, title_y, u16::try_from(close_w).unwrap_or(0), 1);
        Line::from(vec![
            Span::styled(" ", theme.border_focus),
            Span::styled(clipped_left, theme.brand),
            Span::styled(" ".repeat(pad_top), theme.border_focus),
            Span::styled(close_label, theme.dim),
            Span::styled(" ", theme.border_focus),
        ])
        .render(Rect::new(area.x, title_y, area.width, 1), buf);

        // Row 1: Tab & metadata bar
        let tab_y = area.y.saturating_add(1);
        let cmd_count = extract_tab_plain_lines(entry, InspectorTab::Command).len();
        let out_count = extract_tab_plain_lines(entry, InspectorTab::Output).len();
        let (is_spilled, orig_bytes, cwd_meta, net_meta) = extract_entry_meta(entry);
        let cmd_tab_label = format!("[1: Command ({cmd_count}L)]");
        let out_tab_label = if is_spilled {
            format!("[2: Output ({out_count}L · spilled)]")
        } else {
            format!("[2: Output ({out_count}L)]")
        };
        let copy_label = "[c Copy]";
        let wrap_label = if self.wrap {
            "[w Wrap:on]"
        } else {
            "[w Wrap:off]"
        };

        let mut tab_spans = Vec::new();
        let mut cur_x = usize::from(area.x);
        let push_tab_text =
            |spans: &mut Vec<Span<'static>>, x: &mut usize, text: String, style: Style| {
                *x = x.saturating_add(display_width(&text));
                spans.push(Span::styled(text, style));
            };
        let push_tab_btn = |spans: &mut Vec<Span<'static>>,
                            x: &mut usize,
                            label: String,
                            style: Style,
                            y: u16|
         -> Rect {
            let w = display_width(&label);
            let rect = Rect::new(
                u16::try_from(*x).unwrap_or(u16::MAX),
                y,
                u16::try_from(w).unwrap_or(0),
                1,
            );
            *x = x.saturating_add(w);
            spans.push(Span::styled(label, style));
            rect
        };

        push_tab_text(&mut tab_spans, &mut cur_x, "  ".to_owned(), theme.dim);
        let cmd_style = if self.active_tab == InspectorTab::Command {
            theme.selection
        } else {
            theme.dim
        };
        let out_style = if self.active_tab == InspectorTab::Output {
            theme.selection
        } else {
            theme.dim
        };
        rects.tab_command =
            push_tab_btn(&mut tab_spans, &mut cur_x, cmd_tab_label, cmd_style, tab_y);
        push_tab_text(&mut tab_spans, &mut cur_x, "  ".to_owned(), theme.dim);
        rects.tab_output =
            push_tab_btn(&mut tab_spans, &mut cur_x, out_tab_label, out_style, tab_y);
        push_tab_text(&mut tab_spans, &mut cur_x, "   ".to_owned(), theme.dim);
        rects.btn_copy = push_tab_btn(
            &mut tab_spans,
            &mut cur_x,
            copy_label.to_owned(),
            theme.key_hint,
            tab_y,
        );
        push_tab_text(&mut tab_spans, &mut cur_x, " ".to_owned(), theme.dim);
        rects.btn_wrap = push_tab_btn(
            &mut tab_spans,
            &mut cur_x,
            wrap_label.to_owned(),
            theme.info,
            tab_y,
        );
        if let Some(cwd) = cwd_meta {
            push_tab_text(
                &mut tab_spans,
                &mut cur_x,
                format!("  cwd:{}", truncate_str_to_width(&cwd, 18)),
                theme.dim,
            );
        }
        if net_meta {
            push_tab_text(
                &mut tab_spans,
                &mut cur_x,
                "  net:on".to_owned(),
                theme.warn,
            );
        }
        truncate_line_to_width(&Line::from(tab_spans), area.width)
            .render(Rect::new(area.x, tab_y, area.width, 1), buf);

        // Optional Row 2: search bar OR spill load banner OR status notice
        let mut cursor_pos = None;
        let has_banner_row = self.searching
            || !self.search_query.is_empty()
            || is_spilled
            || self.status_msg.is_some();
        let mut body_y = area.y.saturating_add(2);

        if has_banner_row && area.height >= 7 {
            let banner_y = body_y;
            body_y = body_y.saturating_add(1);
            if self.searching || !self.search_query.is_empty() {
                cursor_pos = self.render_search_row(banner_y, area, buf, theme);
            } else if let Some((ref msg, is_err)) = self.status_msg {
                let st = if is_err { theme.error } else { theme.info };
                truncate_line_to_width(
                    &Line::from(vec![
                        Span::styled("  ", theme.dim),
                        Span::styled(escape_untrusted_text(msg), st),
                    ]),
                    area.width,
                )
                .render(Rect::new(area.x, banner_y, area.width, 1), buf);
            } else if is_spilled {
                rects.btn_load_spill =
                    self.render_spill_banner(banner_y, area, orig_bytes, buf, theme);
            }
        }

        // Scrollable body
        let footer_y = area.y.saturating_add(area.height.saturating_sub(1));
        let body_h = footer_y.saturating_sub(body_y);
        let body_rows = usize::from(body_h);
        let has_sb = area.width > 16;
        let content_w = if has_sb {
            area.width.saturating_sub(3) // 2 left pad + 1 scrollbar
        } else {
            area.width.saturating_sub(2)
        }
        .max(8);

        let active_logical = self.match_lines.get(self.active_match).copied();
        let (visual_lines, logical_to_visual) = build_inspector_visual_lines(
            entry,
            self.active_tab,
            content_w,
            self.wrap,
            self.h_scroll,
            &self.search_query,
            active_logical,
            theme,
        );
        let total_lines = visual_lines.len();
        self.last_body_meta.set((total_lines, body_rows));
        self.last_content_w.set(content_w);
        *self.last_logical_to_visual.borrow_mut() = logical_to_visual;
        let max_scroll = total_lines.saturating_sub(body_rows.max(1));
        let scroll = self.scroll.min(max_scroll);

        for row in 0..body_rows {
            let y = body_y.saturating_add(u16::try_from(row).unwrap_or(0));
            if let Some(line) = visual_lines.get(scroll + row) {
                let mut row_spans = vec![Span::styled("  ", theme.dim)];
                row_spans.extend(line.spans.clone());
                truncate_line_to_width(&Line::from(row_spans), area.width.saturating_sub(1))
                    .render(Rect::new(area.x, y, area.width.saturating_sub(1), 1), buf);
            }
        }

        if has_sb && body_rows > 0 && total_lines > body_rows {
            let sb_x = area.x.saturating_add(area.width.saturating_sub(1));
            let thumb_h =
                (body_rows.saturating_mul(body_rows) / total_lines.max(1)).clamp(1, body_rows);
            let track_avail = body_rows.saturating_sub(thumb_h);
            let thumb_top = scroll
                .min(max_scroll)
                .saturating_mul(track_avail)
                .checked_div(max_scroll)
                .unwrap_or(0);
            for row in 0..body_rows {
                let y = body_y.saturating_add(u16::try_from(row).unwrap_or(0));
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

        // Bottom key hints row
        let mut hints: Vec<(&str, &str)> = vec![
            ("Tab/1/2", "tab"),
            ("↑/↓", "scroll"),
            ("w", "wrap"),
            ("/", "search"),
            ("[/]", "entry"),
            ("c", "copy"),
            ("y", "cmd"),
        ];
        if is_spilled {
            hints.push(("l", "load spill"));
        }
        hints.push(("Esc", "close"));
        let avail_bottom = usize::from(area.width).saturating_sub(2);
        let hint_spans = render_key_hint_spans(&hints, theme, avail_bottom);
        let mut bottom_spans = vec![Span::styled(" ", theme.border_focus)];
        bottom_spans.extend(hint_spans);
        truncate_line_to_width(&Line::from(bottom_spans), area.width)
            .render(Rect::new(area.x, footer_y, area.width, 1), buf);

        rects.tab_command = clamp_hit_rect(rects.tab_command, area);
        rects.tab_output = clamp_hit_rect(rects.tab_output, area);
        rects.btn_copy = clamp_hit_rect(rects.btn_copy, area);
        rects.btn_wrap = clamp_hit_rect(rects.btn_wrap, area);
        rects.btn_load_spill = clamp_hit_rect(rects.btn_load_spill, area);
        rects.btn_close = clamp_hit_rect(rects.btn_close, area);
        self.last_hit_rects.set(rects);
        cursor_pos
    }

    fn render_search_row(
        &self,
        y: u16,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> Option<(u16, u16)> {
        let match_badge = if self.search_query.trim().is_empty() {
            String::new()
        } else if self.match_lines.is_empty() {
            "  (no matches)".to_owned()
        } else {
            format!(
                "  ({}/{} · n/N)",
                self.active_match.saturating_add(1),
                self.match_lines.len()
            )
        };
        let prompt = "  / ";
        let spans = vec![
            Span::styled(prompt, theme.input_focus),
            Span::styled(self.search_query.clone(), theme.normal),
            Span::styled(match_badge, theme.dim),
        ];
        truncate_line_to_width(&Line::from(spans), area.width)
            .render(Rect::new(area.x, y, area.width, 1), buf);
        if self.searching {
            let prefix_w = display_width(prompt);
            let before_cursor = self
                .search_query
                .get(..self.search_cursor.min(self.search_query.len()))
                .unwrap_or(&self.search_query);
            let cur_x = area
                .x
                .saturating_add(u16::try_from(prefix_w + display_width(before_cursor)).unwrap_or(0))
                .min(area.x.saturating_add(area.width.saturating_sub(1)));
            Some((cur_x, y))
        } else {
            None
        }
    }

    fn render_spill_banner(
        &self,
        y: u16,
        area: Rect,
        orig_bytes: Option<usize>,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> Rect {
        if self.loading_spill {
            truncate_line_to_width(
                &Line::from(Span::styled(
                    "  ⏳ Loading full spilled output…",
                    theme.info,
                )),
                area.width,
            )
            .render(Rect::new(area.x, y, area.width, 1), buf);
            return Rect::ZERO;
        }
        let size_note = orig_bytes.map_or_else(
            || "Output truncated on disk".to_owned(),
            |b| format!("Output truncated ({})", format_bytes_human(b)),
        );
        let lead = format!("  ⚠ {size_note}  ");
        let btn = "[l Load full spilled output]";
        let btn_x = area
            .x
            .saturating_add(u16::try_from(display_width(&lead)).unwrap_or(0));
        let btn_w = u16::try_from(display_width(btn)).unwrap_or(0);
        truncate_line_to_width(
            &Line::from(vec![
                Span::styled(lead, theme.warn),
                Span::styled(btn, theme.key_hint),
            ]),
            area.width,
        )
        .render(Rect::new(area.x, y, area.width, 1), buf);
        Rect::new(btn_x, y, btn_w, 1)
    }
}

fn clamp_hit_rect(rect: Rect, area: Rect) -> Rect {
    if rect.width == 0 || rect.height == 0 || area.width == 0 || area.height == 0 {
        return Rect::ZERO;
    }
    let right = area.right();
    let bottom = area.bottom();
    if rect.x < area.x || rect.y < area.y || rect.x >= right || rect.y >= bottom {
        return Rect::ZERO;
    }
    let width = rect.width.min(right.saturating_sub(rect.x));
    let height = rect.height.min(bottom.saturating_sub(rect.y));
    if width == 0 || height == 0 {
        Rect::ZERO
    } else {
        Rect::new(rect.x, rect.y, width, height)
    }
}

fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}

fn default_tab_for_entry(entry: &TranscriptEntry) -> InspectorTab {
    match entry {
        TranscriptEntry::ToolExecution { .. } => {
            let cmd_trunc = entry.is_command_truncated();
            let out_trunc = entry.is_output_truncated();
            let has_out = entry.output_copy_text().is_some();
            if (cmd_trunc && !out_trunc) || (!has_out && entry.raw_command_text().is_some()) {
                InspectorTab::Command
            } else {
                InspectorTab::Output
            }
        }
        _ => InspectorTab::Output,
    }
}

fn format_inspector_title(entry: &TranscriptEntry, pos: usize, total: usize) -> String {
    match entry {
        TranscriptEntry::ToolExecution {
            tool_name,
            is_error,
            duration_ms,
            ..
        } => {
            let status = if *is_error { "error" } else { "ok" };
            let elapsed = format_duration_hundredths(*duration_ms);
            format!("Tool Inspector · {tool_name} [{pos}/{total} · {status} · {elapsed}]")
        }
        TranscriptEntry::CommandReport { title, .. } => {
            format!("Tool Inspector · {title} [{pos}/{total}]")
        }
        TranscriptEntry::Thinking {
            duration_ms,
            line_count,
            ..
        } => {
            let elapsed = format_duration_hundredths(*duration_ms);
            format!("Tool Inspector · Thinking [{pos}/{total} · {line_count}L · {elapsed}]")
        }
        _ => format!("Tool Inspector [{pos}/{total}]"),
    }
}

fn extract_entry_meta(entry: &TranscriptEntry) -> (bool, Option<usize>, Option<String>, bool) {
    let TranscriptEntry::ToolExecution {
        input,
        spill_path,
        original_output_bytes,
        loaded_spill_output,
        ..
    } = entry
    else {
        return (false, None, None, false);
    };
    let is_spilled = spill_path.is_some() && loaded_spill_output.is_none();
    let cwd = input
        .as_ref()
        .and_then(|v| v.get("cwd"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned);
    let allow_net = input
        .as_ref()
        .and_then(|v| v.get("allow_network"))
        .and_then(Value::as_bool)
        == Some(true);
    (is_spilled, *original_output_bytes, cwd, allow_net)
}

fn extract_tab_plain_lines(entry: &TranscriptEntry, tab: InspectorTab) -> Vec<String> {
    match (entry, tab) {
        (
            TranscriptEntry::ToolExecution {
                tool_name, input, ..
            },
            InspectorTab::Command,
        ) => {
            let Some(val) = input.as_ref() else {
                return vec!["(no command / input metadata)".to_owned()];
            };
            if matches!(tool_name.as_str(), "shell_exec" | "shell_bg_start")
                && let Some(cmd) = val.get("command").and_then(Value::as_str)
            {
                let lines = format_shell_command_lines(cmd);
                return if lines.is_empty() {
                    vec!["(empty command)".to_owned()]
                } else {
                    lines
                };
            }
            let (pretty, _) = format_bounded_pretty_json_with_limit(val, MAX_INSPECTOR_JSON_BYTES);
            if pretty.is_empty() {
                vec!["(empty input)".to_owned()]
            } else {
                pretty.lines().map(str::to_owned).collect()
            }
        }
        (TranscriptEntry::CommandReport { title, is_diff, .. }, InspectorTab::Command) => vec![
            format!("Report: {title}"),
            format!("Format: {}", if *is_diff { "unified diff" } else { "text" }),
        ],
        (
            TranscriptEntry::Thinking {
                duration_ms,
                line_count,
                ..
            },
            InspectorTab::Command,
        ) => vec![
            format!("Thinking block ({line_count} lines)"),
            format!("Duration: {}", format_duration_hundredths(*duration_ms)),
        ],
        (_, InspectorTab::Output) => {
            if let Some(out) = entry.output_copy_text() {
                let lines: Vec<String> = out.lines().map(str::to_owned).collect();
                if lines.is_empty() {
                    vec!["(empty output)".to_owned()]
                } else {
                    lines
                }
            } else {
                vec!["(no output)".to_owned()]
            }
        }
        _ => Vec::new(),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal inspector body line builder"
)]
fn build_inspector_visual_lines(
    entry: &TranscriptEntry,
    tab: InspectorTab,
    content_w: u16,
    wrap: bool,
    h_scroll: usize,
    search_query: &str,
    active_logical_line: Option<usize>,
    theme: &ThemePalette,
) -> (Vec<Line<'static>>, Vec<usize>) {
    // Diff path for Output tab on edit_file / multi_edit / unified diff / CommandReport(is_diff)
    if tab == InspectorTab::Output {
        let diff_text = match entry {
            TranscriptEntry::ToolExecution { tool_name, .. } => {
                entry.effective_output().filter(|out| {
                    matches!(tool_name.as_str(), "edit_file" | "multi_edit")
                        || looks_like_unified_diff(out)
                })
            }
            TranscriptEntry::CommandReport {
                body,
                is_diff: true,
                ..
            } => Some(body.as_str()),
            _ => None,
        };
        if let Some(diff_src) = diff_text {
            let (raw_diff_lines, _) = render_unified_diff_capped(diff_src, None, theme);
            return finalize_styled_lines(
                raw_diff_lines,
                content_w,
                wrap,
                h_scroll,
                search_query,
                active_logical_line,
                None,
                theme,
            );
        }
    }

    let plain_lines = extract_tab_plain_lines(entry, tab);
    let safe_lines: Vec<String> = plain_lines
        .iter()
        .map(|l| escape_untrusted_text(l))
        .collect();
    let total = safe_lines.len().max(1);
    let num_w = total.to_string().len().max(2);

    let styled_body: Vec<Line<'static>> = match (entry, tab) {
        (TranscriptEntry::ToolExecution { tool_name, .. }, InspectorTab::Command) => {
            let lang = if matches!(tool_name.as_str(), "shell_exec" | "shell_bg_start") {
                "sh"
            } else {
                "json"
            };
            highlight_lines_untruncated(&safe_lines, lang, theme)
        }
        (TranscriptEntry::ToolExecution { is_error: true, .. }, InspectorTab::Output) => safe_lines
            .iter()
            .map(|l| Line::from(Span::styled(l.clone(), theme.error)))
            .collect(),
        (TranscriptEntry::Thinking { .. }, InspectorTab::Output) => safe_lines
            .iter()
            .map(|l| Line::from(Span::styled(l.clone(), theme.thinking)))
            .collect(),
        _ => safe_lines
            .iter()
            .map(|l| Line::from(Span::styled(l.clone(), theme.normal)))
            .collect(),
    };

    finalize_styled_lines(
        styled_body,
        content_w,
        wrap,
        h_scroll,
        search_query,
        active_logical_line,
        Some(num_w),
        theme,
    )
}

#[expect(clippy::too_many_arguments, reason = "internal styled line wrapper")]
fn finalize_styled_lines(
    styled_lines: Vec<Line<'static>>,
    content_w: u16,
    wrap: bool,
    h_scroll: usize,
    search_query: &str,
    active_logical_line: Option<usize>,
    line_num_width: Option<usize>,
    theme: &ThemePalette,
) -> (Vec<Line<'static>>, Vec<usize>) {
    let query_lower = search_query.trim().to_lowercase();
    let mut out = Vec::with_capacity(styled_lines.len());
    let mut logical_to_visual = Vec::with_capacity(styled_lines.len());

    for (idx, line) in styled_lines.into_iter().enumerate() {
        logical_to_visual.push(out.len());
        let is_active_match = active_logical_line == Some(idx);
        let highlighted = if query_lower.is_empty() {
            line
        } else {
            apply_search_highlight(line, &query_lower, is_active_match, theme)
        };

        if let Some(num_w) = line_num_width {
            let gutter_style = if is_active_match {
                theme.accent
            } else {
                theme.code_gutter
            };
            let first_pfx = Span::styled(format!("{:>num_w$} │ ", idx + 1), gutter_style);
            let cont_pfx = Span::styled(format!("{} │ ", " ".repeat(num_w)), theme.code_gutter);
            if wrap {
                out.extend(wrap_line(
                    &highlighted,
                    content_w,
                    Some(first_pfx),
                    Some(&cont_pfx),
                ));
            } else {
                let shifted = slice_line_horizontal(&highlighted, h_scroll);
                let mut spans = vec![first_pfx];
                spans.extend(shifted.spans);
                out.push(truncate_line_to_width(&Line::from(spans), content_w));
            }
        } else if wrap {
            out.extend(wrap_line(&highlighted, content_w, None, None));
        } else {
            let shifted = slice_line_horizontal(&highlighted, h_scroll);
            out.push(truncate_line_to_width(&shifted, content_w));
        }
    }
    (out, logical_to_visual)
}

fn apply_search_highlight(
    line: Line<'static>,
    needle_lower: &str,
    is_active: bool,
    theme: &ThemePalette,
) -> Line<'static> {
    if needle_lower.is_empty() || line.spans.is_empty() {
        return line;
    }
    let total_len: usize = line.spans.iter().map(|s| s.content.len()).sum();
    if total_len == 0 {
        return line;
    }

    let mut full_text = String::with_capacity(total_len);
    let mut span_ranges: Vec<(usize, usize, Style)> = Vec::with_capacity(line.spans.len());
    for span in &line.spans {
        let start = full_text.len();
        full_text.push_str(span.content.as_ref());
        let end = full_text.len();
        span_ranges.push((start, end, line.style.patch(span.style)));
    }

    let mut lower_text = String::with_capacity(full_text.len());
    let mut byte_map: Vec<(usize, usize)> = Vec::with_capacity(full_text.len());
    for (orig_start, ch) in full_text.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        for lch in ch.to_lowercase() {
            lower_text.push(lch);
            for _ in 0..lch.len_utf8() {
                byte_map.push((orig_start, orig_end));
            }
        }
    }

    let mut match_ranges: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel) = lower_text.get(cursor..).and_then(|s| s.find(needle_lower)) {
        let l_start = cursor + rel;
        let l_end = l_start + needle_lower.len();
        if l_end > l_start
            && let (Some(&(orig_s, _)), Some(&(_, orig_e))) =
                (byte_map.get(l_start), byte_map.get(l_end - 1))
            && orig_s < orig_e
            && full_text.is_char_boundary(orig_s)
            && full_text.is_char_boundary(orig_e)
        {
            if let Some(last) = match_ranges.last_mut()
                && orig_s <= last.1
            {
                last.1 = last.1.max(orig_e);
            } else {
                match_ranges.push((orig_s, orig_e));
            }
        }
        cursor = l_end.max(cursor + 1);
    }

    if match_ranges.is_empty() {
        return line;
    }

    let hl_style = if is_active {
        theme.match_highlight.add_modifier(Modifier::REVERSED)
    } else {
        theme.match_highlight
    };

    let mut out_spans = Vec::with_capacity(span_ranges.len() + match_ranges.len() * 2);
    for (span_start, span_end, orig_style) in span_ranges {
        let mut pos = span_start;
        for &(m_start, m_end) in &match_ranges {
            if m_end <= span_start {
                continue;
            }
            if m_start >= span_end {
                break;
            }
            let hit_start = m_start.max(pos);
            let hit_end = m_end.min(span_end);
            if hit_start > pos
                && let Some(before) = full_text.get(pos..hit_start)
            {
                out_spans.push(Span::styled(before.to_owned(), orig_style));
            }
            if hit_end > hit_start
                && let Some(hit) = full_text.get(hit_start..hit_end)
            {
                out_spans.push(Span::styled(hit.to_owned(), hl_style));
            }
            pos = hit_end;
        }
        if pos < span_end
            && let Some(rest) = full_text.get(pos..span_end)
        {
            out_spans.push(Span::styled(rest.to_owned(), orig_style));
        }
    }

    Line::from(out_spans)
}

fn slice_line_horizontal(line: &Line<'static>, skip_cols: usize) -> Line<'static> {
    use unicode_segmentation::UnicodeSegmentation;

    if skip_cols == 0 {
        return line.clone();
    }
    let mut skipped = 0usize;
    let mut spans = Vec::new();
    for span in &line.spans {
        let mut piece = String::new();
        for g in span.content.graphemes(true) {
            let w = grapheme_display_width(g);
            if skipped < skip_cols {
                skipped = skipped.saturating_add(w);
                continue;
            }
            piece.push_str(g);
        }
        if !piece.is_empty() {
            spans.push(Span::styled(piece, span.style));
        }
    }
    Line::from(spans)
}

fn format_duration_hundredths(duration_ms: u64) -> String {
    let hundredths = duration_ms / 10;
    format!("{}.{:02}s", hundredths / 100, hundredths % 100)
}

#[allow(clippy::cast_precision_loss)]
fn format_bytes_human(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", (bytes as f64) / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", (bytes as f64) / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::format_tool_header;
    use serde_json::json;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn render_to_text(
        insp: &ToolInspectorOverlayState,
        log: &TranscriptLog,
        w: u16,
        h: u16,
    ) -> (String, Buffer) {
        let theme = ThemePalette::adaptive(true);
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        insp.render(log, area, &mut buf, &theme);
        let txt = (0..h)
            .map(|y| {
                (0..w)
                    .filter_map(|x| buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        (txt, buf)
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn inspector_tabs_untruncated_command_wrap_scroll_search_cycle_copy_and_spill() {
        let mut log = TranscriptLog::new();
        let huge_single_line = format!("echo {} TAIL_MARKER_2600", "x".repeat(2500));
        let idx0 = log.push(TranscriptEntry::ToolExecution {
            call_id: "c_cmd".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: format_tool_header(
                "shell_exec",
                Some(&json!({"command": huge_single_line})),
            ),
            input: Some(json!({"command": huge_single_line, "cwd": "crates/medal-tui", "allow_network": true})),
            output_preview: "first line".to_owned(),
            full_output: Some("alpha line\nbeta target\ngamma line\ndelta target\nepsilon".to_owned()),
            spill_path: Some("/tmp/medal-spill/c_cmd.txt".to_owned()),
            original_output_bytes: Some(98_304),
            loaded_spill_output: None,
            is_error: false,
            duration_ms: 340,
        });
        let idx1 = log.push(TranscriptEntry::ToolExecution {
            call_id: "c_edit".to_owned(),
            tool_name: "edit_file".to_owned(),
            header_summary: "Edit(src/lib.rs)".to_owned(),
            input: Some(
                json!({"path": "src/lib.rs", "old_text": "let a = 1;", "new_text": "let a = 2;"}),
            ),
            output_preview: "applied edit".to_owned(),
            full_output: Some(
                "--- src/lib.rs\n+++ src/lib.rs\n@@ -1,1 +1,1 @@\n-let a = 1;\n+let a = 2;\n"
                    .to_owned(),
            ),
            spill_path: None,
            original_output_bytes: None,
            loaded_spill_output: None,
            is_error: false,
            duration_ms: 15,
        });

        let mut insp = ToolInspectorOverlayState::new(idx0, &log);
        // Output is spilled (truncated), so starts on Output tab; switch to Command tab via '1'
        assert_eq!(insp.active_tab, InspectorTab::Output);
        let (keep, _) = insp.handle_key(key(KeyCode::Char('1')), &log);
        assert!(keep);
        assert_eq!(insp.active_tab, InspectorTab::Command);

        // Render wrapped >2500-byte single-line command and jump to bottom ('G'): TAIL_MARKER_2600 MUST appear (no 2048B truncation!)
        let _ = render_to_text(&insp, &log, 110, 16);
        insp.handle_key(key(KeyCode::Char('G')), &log);
        let (cmd_tail, _) = render_to_text(&insp, &log, 110, 16);
        assert!(cmd_tail.contains("TAIL_MARKER_2600"), "{cmd_tail}");
        assert!(cmd_tail.contains("net:on"), "{cmd_tail}");

        // Toggle wrap off ('w') and back on
        insp.handle_key(key(KeyCode::Char('w')), &log);
        assert!(!insp.wrap);
        let (unwrap_txt, _) = render_to_text(&insp, &log, 80, 16);
        assert!(unwrap_txt.contains("[w Wrap:off]"), "{unwrap_txt}");
        insp.handle_key(key(KeyCode::Char('w')), &log);
        assert!(insp.wrap);

        // 'y' copies EXACT raw command even when on Output tab
        insp.handle_key(key(KeyCode::Tab), &log);
        assert_eq!(insp.active_tab, InspectorTab::Output);
        let (_, y_acts) = insp.handle_key(key(KeyCode::Char('y')), &log);
        assert_eq!(y_acts, vec![TuiAction::CopyToClipboard(huge_single_line)]);

        // 'c' copies active Output tab
        let (_, c_acts) = insp.handle_key(key(KeyCode::Char('c')), &log);
        assert!(
            matches!(c_acts.as_slice(), [TuiAction::CopyToClipboard(s)] if s.contains("beta target"))
        );

        // '/' live search + Enter + n/N jumping
        insp.handle_key(key(KeyCode::Char('/')), &log);
        assert!(insp.searching);
        for ch in "target".chars() {
            insp.handle_key(key(KeyCode::Char(ch)), &log);
        }
        assert_eq!(insp.match_lines, vec![1, 3]);
        assert_eq!(insp.active_match, 0);
        insp.handle_key(key(KeyCode::Enter), &log);
        assert!(!insp.searching);
        insp.handle_key(key(KeyCode::Char('n')), &log);
        assert_eq!(insp.active_match, 1);
        assert_eq!(insp.scroll, 3);
        insp.handle_key(key(KeyCode::Char('N')), &log);
        assert_eq!(insp.active_match, 0);
        assert_eq!(insp.scroll, 1);

        // 'l' emits LoadSpillFile
        let (_, l_acts) = insp.handle_key(key(KeyCode::Char('l')), &log);
        assert_eq!(
            l_acts,
            vec![TuiAction::LoadSpillFile {
                entry_idx: idx0,
                spill_path: "/tmp/medal-spill/c_cmd.txt".to_owned(),
                transcript_generation: log.revision(),
            }]
        );
        assert!(insp.loading_spill);

        // Simulate spill loaded into log
        assert!(log.set_loaded_spill_output(idx0, "spilled_full_1\nspilled_target_2\n".to_owned()));
        insp.on_spill_loaded(idx0, Ok(()), &log);
        assert!(!insp.loading_spill);
        assert_eq!(insp.match_lines, vec![1]);

        // ']' cycles to next expandable entry (edit_file with word-level diff on Output tab)
        insp.handle_key(key(KeyCode::Char(']')), &log);
        assert_eq!(insp.entry_idx, idx1);
        let (diff_txt, _) = render_to_text(&insp, &log, 80, 16);
        assert!(diff_txt.contains("let a = 2;"), "{diff_txt}");
        assert!(diff_txt.contains("[2/2"), "{diff_txt}");

        // '[' cycles back to idx0
        insp.handle_key(key(KeyCode::Char('[')), &log);
        assert_eq!(insp.entry_idx, idx0);

        // Mouse clicks on tabs, wrap, copy, and close hit rects work
        let _ = render_to_text(&insp, &log, 90, 16);
        let rects = insp.last_hit_rects.get();
        let (changed, keep_open, _) = insp.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rects.tab_command.x + 1,
                row: rects.tab_command.y,
                modifiers: KeyModifiers::NONE,
            },
            &log,
        );
        assert!(changed && keep_open);
        assert_eq!(insp.active_tab, InspectorTab::Command);

        let (_, keep_after_close, _) = insp.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: rects.btn_close.x + 1,
                row: rects.btn_close.y,
                modifiers: KeyModifiers::NONE,
            },
            &log,
        );
        assert!(!keep_after_close);
    }

    #[test]
    fn wrapped_search_scrolls_to_visual_row_and_highlights_across_spans() {
        let mut log = TranscriptLog::new();
        let line0 = "a".repeat(90);
        let line1 = "b".repeat(90);
        let line2 = "fn foo_bar() { println!(\"needle_hit\"); }";
        let idx = log.push(TranscriptEntry::ToolExecution {
            call_id: "c_wrap_search".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: "Bash(test)".to_owned(),
            input: Some(json!({"command": "echo test"})),
            output_preview: "head".to_owned(),
            full_output: Some(format!("{line0}\n{line1}\n{line2}\ntail")),
            spill_path: None,
            original_output_bytes: None,
            loaded_spill_output: None,
            is_error: false,
            duration_ms: 10,
        });

        let mut insp = ToolInspectorOverlayState::new(idx, &log);
        assert!(insp.wrap);
        // Narrow viewport (36 cols -> content_w = 33) forces line0 and line1 to wrap onto multiple visual rows
        let _ = render_to_text(&insp, &log, 36, 10);
        let map = insp.last_logical_to_visual.borrow().clone();
        assert!(
            map.len() >= 3 && map[2] > 2,
            "expected logical line 2 to start past visual row 2, got {map:?}"
        );

        insp.handle_key(key(KeyCode::Char('/')), &log);
        for ch in "needle_hit".chars() {
            insp.handle_key(key(KeyCode::Char(ch)), &log);
        }
        assert_eq!(insp.match_lines, vec![2]);
        assert_eq!(insp.scroll, map[2]);
        assert!(insp.scroll > 2);

        let (view, _) = render_to_text(&insp, &log, 36, 10);
        assert!(view.contains("needle_hit"), "{view}");

        // Cross-span match highlighting on a multi-span styled line (e.g. syntect tokens)
        let theme = ThemePalette::adaptive(true);
        let multi_span = Line::from(vec![
            Span::styled("fn ", theme.accent),
            Span::styled("foo_bar", theme.bold),
            Span::styled("()", theme.dim),
        ]);
        let highlighted = apply_search_highlight(multi_span, "fn foo", true, &theme);
        let expected_hl = theme.match_highlight.add_modifier(Modifier::REVERSED);
        let reconstructed: String = highlighted
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(reconstructed, "fn foo_bar()");
        let hl_text: String = highlighted
            .spans
            .iter()
            .filter(|s| s.style == expected_hl)
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(hl_text, "fn foo");

        // Unicode case-insensitive cross-span match (non-ASCII char length safety)
        let uni_line = Line::from(vec![
            Span::styled("ÜB", theme.accent),
            Span::styled("ER_İ_test", theme.normal),
        ]);
        let uni_hl = apply_search_highlight(uni_line, "über", false, &theme);
        let uni_matched: String = uni_hl
            .spans
            .iter()
            .filter(|s| s.style == theme.match_highlight)
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(uni_matched, "ÜBER");
    }

    #[test]
    fn spill_status_msg_is_not_shadowed_by_static_spill_banner() {
        let mut log = TranscriptLog::new();
        let idx = log.push(TranscriptEntry::ToolExecution {
            call_id: "c_spill_err".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: "Bash(run)".to_owned(),
            input: Some(json!({"command": "echo run"})),
            output_preview: "preview".to_owned(),
            full_output: Some("clipped output".to_owned()),
            spill_path: Some("/tmp/missing-spill.log".to_owned()),
            original_output_bytes: Some(4096),
            loaded_spill_output: None,
            is_error: false,
            duration_ms: 20,
        });
        let mut insp = ToolInspectorOverlayState::new(idx, &log);
        // Before any status_msg, static spill banner is shown
        let (before, _) = render_to_text(&insp, &log, 90, 12);
        assert!(before.contains("Load full spilled output"), "{before}");

        // After spill load error, status_msg takes precedence over static spill banner
        insp.on_spill_loaded(idx, Err("file deleted"), &log);
        let (after_err, _) = render_to_text(&insp, &log, 90, 12);
        assert!(
            after_err.contains("Failed to load spill file: file deleted"),
            "{after_err}"
        );
        assert!(!after_err.contains("Output truncated"), "{after_err}");

        // Copy confirmation also shows even while spilled
        insp.handle_key(key(KeyCode::Char('y')), &log);
        let (after_copy, _) = render_to_text(&insp, &log, 90, 12);
        assert!(after_copy.contains("Copied raw command"), "{after_copy}");
    }

    #[test]
    fn inspector_clamps_hit_rects_handles_tiny_viewport_and_resets_sticky_scroll_on_resize() {
        let mut log = TranscriptLog::new();
        let body = (0..25)
            .map(|i| format!("line_{i:02} {}", "word ".repeat(14)))
            .collect::<Vec<_>>()
            .join("\n");
        let idx = log.push(TranscriptEntry::ToolExecution {
            call_id: "c_m10".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: "Bash(long)".to_owned(),
            input: Some(json!({"command": "echo long"})),
            output_preview: "line_00".to_owned(),
            full_output: Some(body),
            spill_path: Some("/tmp/m10-spill.log".to_owned()),
            original_output_bytes: Some(8192),
            loaded_spill_output: None,
            is_error: false,
            duration_ms: 5,
        });

        let mut insp = ToolInspectorOverlayState::new(idx, &log);
        // 1. Narrow width (24 cols): every hit rect must stay strictly within area bounds
        let narrow = Rect::new(2, 1, 24, 10);
        let theme = ThemePalette::adaptive(true);
        let mut buf = Buffer::empty(Rect::new(0, 0, 30, 12));
        insp.render(&log, narrow, &mut buf, &theme);
        let rects = insp.last_hit_rects.get();
        for r in [
            rects.tab_command,
            rects.tab_output,
            rects.btn_copy,
            rects.btn_wrap,
            rects.btn_load_spill,
            rects.btn_close,
        ] {
            if r.width > 0 {
                assert!(r.x >= narrow.x, "rect {r:?} left of {narrow:?}");
                assert!(
                    r.right() <= narrow.right(),
                    "rect {r:?} overflows right of {narrow:?}"
                );
                assert!(r.y >= narrow.y && r.bottom() <= narrow.bottom());
            }
        }

        // 2. Tiny viewport (< 20x6) renders dismiss notice instead of blank void, and Esc closes cleanly
        let (tiny_txt, _) = render_to_text(&insp, &log, 18, 5);
        assert!(tiny_txt.contains("Inspector (Esc)"), "{tiny_txt}");
        let (keep_esc, _) = insp.handle_key(key(KeyCode::Esc), &log);
        assert!(!keep_esc);

        // 3. Resize scroll stickiness: scroll to bottom at narrow width, then widen and press Up ONCE
        let mut insp2 = ToolInspectorOverlayState::new(idx, &log);
        let _ = render_to_text(&insp2, &log, 30, 10);
        insp2.handle_key(key(KeyCode::Char('G')), &log);
        let narrow_scroll = insp2.scroll;
        assert!(
            narrow_scroll > 30,
            "expected large wrapped scroll, got {narrow_scroll}"
        );

        // Widen terminal so total visual lines shrink dramatically
        let _ = render_to_text(&insp2, &log, 110, 16);
        let (wide_total, wide_vis) = insp2.last_body_meta.get();
        let wide_max_scroll = wide_total.saturating_sub(wide_vis.max(1));
        assert!(wide_max_scroll < narrow_scroll);

        // Single Up keypress must immediately scroll above wide_max_scroll
        insp2.handle_key(key(KeyCode::Up), &log);
        assert_eq!(insp2.scroll, wide_max_scroll.saturating_sub(1));

        // Same for WheelUp after jumping back to a stale huge scroll
        insp2.scroll = narrow_scroll;
        let (changed, _, _) = insp2.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::ScrollUp,
                column: 10,
                row: 5,
                modifiers: KeyModifiers::NONE,
            },
            &log,
        );
        assert!(changed);
        assert_eq!(insp2.scroll, wide_max_scroll.saturating_sub(3));
    }
}
