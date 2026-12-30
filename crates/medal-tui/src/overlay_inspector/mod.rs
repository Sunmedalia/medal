//! Stage 2 独立可滚动双标签工具/详情检视抽屉（`ToolInspector`）：
//! 支持 Command（`syntect` 语法高亮，无 2048B 截断）与 Output（词级 Diff 高亮与行号）、
//! `/` 实时搜索与 `n`/`N` 跳转、`[`/`]` 跨条目切换、按需懒加载磁盘溢写文件及全屏鼠标交互。

mod content;
mod render;
#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;

use crate::composer::SingleLineInput;
use crate::state::TuiAction;
use crate::theme::ThemePalette;
use crate::transcript::{TranscriptEntry, TranscriptLog};

use content::{build_inspector_visual_lines, default_tab_for_entry, extract_tab_plain_lines};
use render::rect_contains;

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
}
