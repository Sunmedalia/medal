//! `Ctrl+O` 全屏交互式详情与实时流式检查器。
//!
//! # 核心体验
//! - 打开时默认**仅聚焦并展开当前/最新一条可展开项**（显示完整入参与完整输出/Diff），其余历史保持紧凑折叠；
//! - 若当前存在进行中的 Turn，则自动聚焦并展开底部的 `── LIVE ──` 实时流式区并开启 `follow_tail`；
//! - 支持鼠标左键点击任意条目展开/折叠、`↑`/`↓` 在条目间智能选中（长展开项先在项内滚动至边界再切项）、
//!   `Enter`/`Space`/`e` 切换选中项、`o` 独占展开当前项、`E` 全部展开/折叠、`1`–`4` 分类过滤、
//!   `/` 样式保留搜索高亮、`m` 切换鼠标捕获与按条目增量视觉行缓存（O(1) 滚动）。

use std::collections::BTreeSet;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::composer::SingleLineInput;
use crate::markdown::{IncrementalMarkdownCache, MarkdownRenderOptions};
use crate::popup::escape_untrusted_text;
use crate::state::TurnRuntimeState;
use crate::theme::ThemePalette;
use crate::transcript::{
    TranscriptEntry, TranscriptFilter, TranscriptLog, render_entry_inspector_with_opts,
    render_tool_input_details,
};
use crate::wrap::{display_width, truncate_line_to_width, truncate_str_to_width, wrap_line};

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// `Ctrl+O` 检查器消费按键后的外部副作用指令。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewerKeyOutcome {
    /// 停留在检查器内并重绘。
    Continue,
    /// 关闭检查器并回到进入前的画面模式。
    Close,
    /// 在检查器内动态切换终端鼠标捕获（便于滚轮/点击与原生拖选复制自由切换）。
    ToggleMouseCapture(bool),
    /// 将指定内容复制到系统剪贴板（由 `y` 复制回复 / `c` 复制代码块触发）。
    CopyText {
        /// 待复制纯文本。
        text: String,
        /// 简短来源标签（如 `"assistant reply"` / `"code block"`）。
        label: String,
    },
}

/// 渲染 `Ctrl+O` 实时区所需的活跃 Turn 只读快照。
#[derive(Debug, Clone, Copy)]
pub struct LiveTurnView<'a> {
    /// 当前是否正处于活跃 Turn。
    pub is_busy: bool,
    /// 当前逻辑时钟毫秒数。
    pub elapsed_ms: u64,
    /// 当前 80ms 动画时钟计数。
    pub tick_count: u64,
    /// 活跃 Turn 流式状态引用。
    pub turn: &'a TurnRuntimeState,
}

#[derive(Debug, Clone)]
struct CachedViewerEntry {
    entry_idx: usize,
    expandable: bool,
    expanded: bool,
    start_line: usize,
    end_line: usize,
    lines: Vec<Line<'static>>,
    plain_lines: Vec<String>,
}

#[derive(Debug, Clone)]
struct ViewerLineCache {
    cache_generation: u64,
    transcript_revision: u64,
    source_entry_count: usize,
    body_width: u16,
    theme_key: u64,
    md_opts: MarkdownRenderOptions,
    filter: TranscriptFilter,
    entries: Vec<CachedViewerEntry>,
    total_lines: usize,
}

#[derive(Debug, Clone, Default)]
struct SearchMatchCacheKey {
    query: String,
    filter: TranscriptFilter,
    cache_generation: u64,
    history_rev: u64,
    history_lines: usize,
    live_len: usize,
    live_fp: u64,
}

#[derive(Debug, Clone, Default)]
struct LiveThinkingCache {
    source_bytes: usize,
    tail_fp: u64,
    width: u16,
    theme_key: u64,
    line_count: usize,
    wrapped_lines: Vec<Line<'static>>,
}

impl ViewerLineCache {
    fn line_at(&self, global_row: usize) -> Option<(usize, &Line<'static>, &str)> {
        if global_row >= self.total_lines || self.entries.is_empty() {
            return None;
        }
        let pos = self.entries.partition_point(|e| e.end_line <= global_row);
        let item = self.entries.get(pos)?;
        let rel = global_row.checked_sub(item.start_line)?;
        let line = item.lines.get(rel)?;
        let plain = item.plain_lines.get(rel)?;
        Some((item.entry_idx, line, plain.as_str()))
    }

    fn range_of(&self, entry_idx: usize) -> Option<(usize, usize)> {
        self.entries
            .iter()
            .find(|e| e.entry_idx == entry_idx)
            .map(|e| (e.start_line, e.end_line))
    }

    fn entry_at_row(&self, global_row: usize) -> Option<&CachedViewerEntry> {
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

/// `Ctrl+O` 全屏 Alternate Screen 详情与实时流式检查器状态。
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct TranscriptViewerState {
    /// 顶行滚动行号。
    pub scroll: usize,
    /// 是否自动贴底跟随最新输出（`LIVE` 模式）。
    pub follow_tail: bool,
    /// 当前焦点所在的条目索引（用于展开/折叠思考块与工具详细输出）。
    pub focused_entry: usize,
    /// 当前焦点是否位于底部的 `LIVE` 实时流式区。
    pub focus_live: bool,
    /// `LIVE` 实时流式区是否展开展示完整详情（实时思考与完整工具滚动日志）。
    pub live_expanded: bool,
    /// 已展开查看完整内容的条目集合。
    pub expanded: BTreeSet<usize>,
    /// 全局全部展开开关 (`E`)。
    pub expand_all: bool,
    /// 分类过滤视图（`1`–`4` 切换）。
    pub filter: TranscriptFilter,
    /// 是否在检查器内启用鼠标事件（滚轮滚动与左键点击展开；按 `m` 可临时关闭以便拖选复制）。
    pub mouse_capture: bool,
    /// 是否激活 `/` 搜索输入框。
    pub searching: bool,
    /// 搜索关键字。
    pub search_query: String,
    /// 搜索框光标字节偏移。
    search_cursor: usize,
    /// 搜索命中的全局渲染行号列表。
    pub search_matches: Vec<usize>,
    /// 当前跳到的匹配下标。
    pub current_match: usize,
    /// 搜索匹配缓存签名（无变化时跳过全量扫描）。
    search_cache_key: Option<SearchMatchCacheKey>,
    /// 最近一次复制反馈提示（显示在底部状态栏）。
    pub copy_feedback: Option<String>,
    /// 按条目增量渲染缓存。
    cache: Option<ViewerLineCache>,
    /// 单调递增缓存代数（任意重建/展开/折叠/追加/尺寸变更均递增，确保搜索结果同步失效）。
    next_cache_generation: u64,
    /// 实时流式 Markdown 增量缓存。
    live_md_cache: IncrementalMarkdownCache,
    /// 实时展开态思考块折行缓存。
    live_thinking_cache: LiveThinkingCache,
    /// 上一次渲染时 LIVE 区块的全局行区间 `[start, end)`。
    last_live_range: Option<(usize, usize)>,
    /// 上一次渲染的正文区可视高度。
    last_content_height: usize,
    /// 上一次渲染的总视觉行数（历史 + LIVE）。
    last_total_lines: usize,
    /// 上一次渲染的正文区屏幕矩形（供鼠标点击命中测试）。
    last_body_rect: Rect,
    /// 搜索回车后等待在下次渲染时跳转到首个匹配行。
    pending_jump_to_match: bool,
    /// 打开或切换焦点后等待下次渲染时将焦点条目滚入可视区域。
    pending_scroll_to_focus: bool,
}

impl Default for TranscriptViewerState {
    fn default() -> Self {
        Self {
            scroll: 0,
            follow_tail: false,
            focused_entry: 0,
            focus_live: false,
            live_expanded: true,
            expanded: BTreeSet::new(),
            expand_all: false,
            filter: TranscriptFilter::All,
            mouse_capture: false,
            searching: false,
            search_query: String::new(),
            search_cursor: 0,
            search_matches: Vec::new(),
            current_match: 0,
            search_cache_key: None,
            copy_feedback: None,
            cache: None,
            next_cache_generation: 0,
            live_md_cache: IncrementalMarkdownCache::default(),
            live_thinking_cache: LiveThinkingCache::default(),
            last_live_range: None,
            last_content_height: 0,
            last_total_lines: 0,
            last_body_rect: Rect::ZERO,
            pending_jump_to_match: false,
            pending_scroll_to_focus: false,
        }
    }
}

impl TranscriptViewerState {
    /// 兼容入口：打开全屏查看器并聚焦展开最新一条可展开条目。
    pub fn open(&mut self, entries: &[TranscriptEntry]) {
        self.open_for_current(entries, None, false, false);
    }

    /// 打开 `Ctrl+O` 检查器：不默认全部展开，而是精准聚焦并仅展开当前这一条（或正在进行的 LIVE 项）。
    pub fn open_for_current(
        &mut self,
        entries: &[TranscriptEntry],
        preferred_entry: Option<usize>,
        has_live_turn: bool,
        mouse_scroll_enabled: bool,
    ) {
        self.expand_all = false;
        self.expanded.clear();
        self.live_md_cache.clear();
        self.filter = TranscriptFilter::All;
        self.searching = false;
        self.pending_jump_to_match = false;
        self.mouse_capture = mouse_scroll_enabled;
        self.live_expanded = true;

        let latest_expandable = entries.iter().rposition(TranscriptEntry::is_expandable);
        if has_live_turn {
            self.focus_live = true;
            self.follow_tail = true;
            self.focused_entry =
                latest_expandable.unwrap_or_else(|| entries.len().saturating_sub(1));
            self.scroll = usize::MAX / 2;
            self.pending_scroll_to_focus = false;
            return;
        }

        self.focus_live = false;
        self.follow_tail = false;
        let target = preferred_entry
            .filter(|&idx| entries.get(idx).is_some_and(TranscriptEntry::is_expandable))
            .or(latest_expandable);
        if let Some(idx) = target {
            self.focused_entry = idx;
            self.expanded.insert(idx);
            self.pending_scroll_to_focus = true;
        } else {
            self.focused_entry = entries.len().saturating_sub(1);
            self.scroll = usize::MAX / 2;
            self.pending_scroll_to_focus = false;
        }
    }

    /// 清空全部渲染缓存（会话切换或 `/rewind` 时调用）。
    pub fn invalidate_cache(&mut self) {
        self.cache = None;
        self.live_md_cache.clear();
        self.live_thinking_cache = LiveThinkingCache::default();
        self.search_cache_key = None;
        self.last_live_range = None;
    }

    /// 清空实时流式 Markdown 增量缓存（新 Turn 启动或流式段落盘时调用，防止跨步前缀复用）。
    pub fn invalidate_streaming_cache(&mut self) {
        self.live_md_cache.clear();
        self.live_thinking_cache = LiveThinkingCache::default();
        self.search_cache_key = None;
    }

    fn is_entry_expanded(&self, idx: usize) -> bool {
        self.expand_all || self.expanded.contains(&idx)
    }

    fn toggle_entry_expand(&mut self, idx: usize, entries: &[TranscriptEntry]) {
        if self.expand_all {
            // 从“全部展开”切为精确集合，再单独收起目标条目
            self.expand_all = false;
            self.expanded.clear();
            for (i, e) in entries.iter().enumerate() {
                if e.is_expandable() && i != idx {
                    self.expanded.insert(i);
                }
            }
            return;
        }
        if !self.expanded.remove(&idx) {
            self.expanded.insert(idx);
        }
    }

    fn toggle_focused_entry(&mut self, entries: &[TranscriptEntry]) {
        if self.focus_live {
            self.live_expanded = !self.live_expanded;
            return;
        }
        if entries
            .get(self.focused_entry)
            .is_some_and(|e| e.matches_filter(self.filter) && e.is_expandable())
        {
            self.toggle_entry_expand(self.focused_entry, entries);
        }
    }

    fn solo_expand_focused(&mut self, entries: &[TranscriptEntry]) {
        self.expand_all = false;
        self.expanded.clear();
        if self.focus_live {
            self.live_expanded = true;
            return;
        }
        if entries
            .get(self.focused_entry)
            .is_some_and(|e| e.matches_filter(self.filter) && e.is_expandable())
        {
            self.expanded.insert(self.focused_entry);
            self.pending_scroll_to_focus = true;
        }
    }

    fn visible_expandable_indices(&self, entries: &[TranscriptEntry]) -> Vec<usize> {
        entries
            .iter()
            .enumerate()
            .filter_map(|(idx, e)| {
                (e.matches_filter(self.filter) && e.is_expandable()).then_some(idx)
            })
            .collect()
    }

    fn jump_expandable(&mut self, entries: &[TranscriptEntry], forward: bool, has_live: bool) {
        let items = self.visible_expandable_indices(entries);
        if items.is_empty() {
            if has_live {
                self.focus_live = true;
                self.follow_tail = true;
            }
            return;
        }

        if forward {
            if self.focus_live {
                self.focus_live = false;
                self.focused_entry = items[0];
                self.follow_tail = false;
                self.pending_scroll_to_focus = true;
                return;
            }
            if let Some(&next) = items.iter().find(|&&idx| idx > self.focused_entry) {
                self.focused_entry = next;
                self.follow_tail = false;
                self.pending_scroll_to_focus = true;
            } else if has_live {
                self.focus_live = true;
                self.follow_tail = true;
                self.pending_scroll_to_focus = true;
            } else {
                self.focused_entry = items[0];
                self.follow_tail = false;
                self.pending_scroll_to_focus = true;
            }
        } else {
            if self.focus_live {
                self.focus_live = false;
                self.focused_entry = items[items.len() - 1];
                self.follow_tail = false;
                self.pending_scroll_to_focus = true;
                return;
            }
            if let Some(&prev) = items.iter().rfind(|&&idx| idx < self.focused_entry) {
                self.focused_entry = prev;
                self.follow_tail = false;
                self.pending_scroll_to_focus = true;
            } else if has_live {
                self.focus_live = true;
                self.follow_tail = true;
                self.pending_scroll_to_focus = true;
            } else {
                self.focused_entry = items[items.len() - 1];
                self.follow_tail = false;
                self.pending_scroll_to_focus = true;
            }
        }
    }

    /// 方向键 `↑`/`↓` 智能导航：长展开项先在项内滚动至边界，再顺滑切换选中上/下一条可展开项。
    fn step_arrow(&mut self, entries: &[TranscriptEntry], down: bool, has_live: bool) {
        let content_h = self.last_content_height.max(1);
        let items = self.visible_expandable_indices(entries);

        if down {
            if self.focus_live {
                self.scroll_lines(3, true);
                return;
            }
            if let Some((_start, end)) = self
                .cache
                .as_ref()
                .and_then(|c| c.range_of(self.focused_entry))
                && self.is_entry_expanded(self.focused_entry)
                && self.scroll.saturating_add(content_h) < end
            {
                self.scroll_lines(3, true);
                return;
            }
            if let Some(&next) = items.iter().find(|&&idx| idx > self.focused_entry) {
                self.focused_entry = next;
                self.follow_tail = false;
                self.pending_scroll_to_focus = true;
            } else if has_live {
                self.focus_live = true;
                self.follow_tail = true;
                self.pending_scroll_to_focus = true;
            } else {
                self.scroll_lines(3, true);
            }
            return;
        }

        // Up
        if self.focus_live {
            if let Some((live_start, _)) = self.last_live_range
                && self.live_expanded
                && self.scroll > live_start
            {
                self.scroll_lines(3, false);
                return;
            }
            if let Some(&last) = items.last() {
                self.focus_live = false;
                self.focused_entry = last;
                self.follow_tail = false;
                self.pending_scroll_to_focus = true;
            } else {
                self.scroll_lines(3, false);
            }
            return;
        }

        if let Some((start, _end)) = self
            .cache
            .as_ref()
            .and_then(|c| c.range_of(self.focused_entry))
            && self.is_entry_expanded(self.focused_entry)
            && self.scroll > start
        {
            self.scroll_lines(3, false);
            return;
        }
        if let Some(&prev) = items.iter().rfind(|&&idx| idx < self.focused_entry) {
            self.focused_entry = prev;
            self.follow_tail = false;
            self.pending_scroll_to_focus = true;
        } else {
            self.scroll_lines(3, false);
        }
    }

    fn scroll_lines(&mut self, amount: usize, down: bool) {
        let max_s = self
            .last_total_lines
            .saturating_sub(self.last_content_height);
        if down {
            self.scroll = self.scroll.saturating_add(amount).min(max_s);
            if self.scroll >= max_s {
                self.follow_tail = true;
            }
        } else {
            let cur = if self.follow_tail { max_s } else { self.scroll };
            self.scroll = cur.saturating_sub(amount);
            self.follow_tail = false;
        }
    }

    fn switch_filter(&mut self, filter: TranscriptFilter, entries: &[TranscriptEntry]) {
        if self.filter == filter {
            return;
        }
        self.filter = filter;
        self.follow_tail = false;
        self.focus_live = false;
        self.scroll = 0;
        let items = self.visible_expandable_indices(entries);
        if let Some(&last) = items.last() {
            self.focused_entry = last;
            self.pending_scroll_to_focus = true;
        } else {
            // 无匹配可展开项时置哨兵索引，避免后续 Enter/o 误操作被过滤隐藏的条目
            self.focused_entry = entries.len();
            self.pending_scroll_to_focus = false;
        }
    }

    /// 兼容旧接口：处理按键事件，返回 `false` 表示应退出检查器。
    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        transcript: &TranscriptLog,
        screen_height: u16,
    ) -> bool {
        self.handle_key_event(key, transcript, screen_height, false) != ViewerKeyOutcome::Close
    }

    /// 处理全屏检查器下的按键事件并返回细粒度外部动作。
    pub fn handle_key_event(
        &mut self,
        key: KeyEvent,
        transcript: &TranscriptLog,
        screen_height: u16,
        has_live_turn: bool,
    ) -> ViewerKeyOutcome {
        if self.searching {
            self.handle_search_key(key);
            return ViewerKeyOutcome::Continue;
        }
        self.copy_feedback = None;

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let entries = transcript.entries();
        let page = usize::from(screen_height.saturating_sub(4).max(4));
        let half_page = (page / 2).max(2);

        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return ViewerKeyOutcome::Close,
            KeyCode::Char('o') if ctrl => return ViewerKeyOutcome::Close,
            KeyCode::Char('m') if !ctrl => {
                self.mouse_capture = !self.mouse_capture;
                return ViewerKeyOutcome::ToggleMouseCapture(self.mouse_capture);
            }
            KeyCode::Char('y') if !ctrl => return self.trigger_copy(entries, false),
            KeyCode::Char('c') if !ctrl => return self.trigger_copy(entries, true),
            KeyCode::Char('/') => {
                self.searching = true;
                self.search_query.clear();
                self.search_cursor = 0;
                self.search_matches.clear();
                self.search_cache_key = None;
                self.current_match = 0;
                self.pending_jump_to_match = false;
            }
            KeyCode::Char('e' | ' ') | KeyCode::Enter => self.toggle_focused_entry(entries),
            KeyCode::Char('o') => self.solo_expand_focused(entries),
            KeyCode::Char('E') => {
                self.expand_all = !self.expand_all;
                self.expanded.clear();
                if self.expand_all {
                    for (idx, e) in entries.iter().enumerate() {
                        if e.is_expandable() {
                            self.expanded.insert(idx);
                        }
                    }
                    self.live_expanded = true;
                } else {
                    self.live_expanded = false;
                }
            }
            KeyCode::Char('1') if !ctrl => self.switch_filter(TranscriptFilter::All, entries),
            KeyCode::Char('2') if !ctrl => self.switch_filter(TranscriptFilter::Tools, entries),
            KeyCode::Char('3') if !ctrl => self.switch_filter(TranscriptFilter::Thinking, entries),
            KeyCode::Char('4') if !ctrl => self.switch_filter(TranscriptFilter::Errors, entries),
            KeyCode::Tab | KeyCode::Char(']') => self.jump_expandable(entries, true, has_live_turn),
            KeyCode::BackTab | KeyCode::Char('[') => {
                self.jump_expandable(entries, false, has_live_turn);
            }
            KeyCode::Up => self.step_arrow(entries, false, has_live_turn),
            KeyCode::Down => self.step_arrow(entries, true, has_live_turn),
            KeyCode::Char('k') if !ctrl => self.scroll_lines(1, false),
            KeyCode::Char('j') if !ctrl => self.scroll_lines(1, true),
            KeyCode::Char('u') => self.scroll_lines(half_page, false),
            KeyCode::Char('d') => self.scroll_lines(half_page, true),
            KeyCode::PageDown => self.scroll_lines(page, true),
            KeyCode::PageUp => self.scroll_lines(page, false),
            KeyCode::Char('g') | KeyCode::Home => {
                self.follow_tail = false;
                self.scroll = 0;
            }
            KeyCode::Char('G' | 'f') | KeyCode::End => {
                self.follow_tail = true;
                self.scroll = usize::MAX / 2;
                if has_live_turn {
                    self.focus_live = true;
                }
            }
            KeyCode::Char('n') if !self.search_matches.is_empty() => {
                let len = self.search_matches.len();
                let cur = self.current_match.min(len - 1);
                self.current_match = (cur + 1) % len;
                if let Some(&line_y) = self.search_matches.get(self.current_match) {
                    self.follow_tail = false;
                    self.scroll = line_y;
                }
            }
            KeyCode::Char('N') if !self.search_matches.is_empty() => {
                let len = self.search_matches.len();
                let cur = self.current_match.min(len);
                self.current_match = cur.checked_sub(1).unwrap_or(len - 1);
                if let Some(&line_y) = self.search_matches.get(self.current_match) {
                    self.follow_tail = false;
                    self.scroll = line_y;
                }
            }
            _ => {}
        }
        ViewerKeyOutcome::Continue
    }

    /// 处理检查器内的鼠标事件（滚轮滚动 + 左键点击任意可展开项或 LIVE 区切换展开/折叠）。
    pub fn handle_mouse(&mut self, mouse: MouseEvent, transcript: &TranscriptLog) -> bool {
        if !self.mouse_capture {
            return false;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.scroll_lines(3, false);
                true
            }
            MouseEventKind::ScrollDown => {
                self.scroll_lines(3, true);
                true
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.handle_left_click(mouse.column, mouse.row, transcript)
            }
            _ => false,
        }
    }

    fn handle_left_click(&mut self, col: u16, row: u16, transcript: &TranscriptLog) -> bool {
        let body = self.last_body_rect;
        if body.width == 0
            || body.height == 0
            || col < body.x
            || col >= body.x.saturating_add(body.width)
            || row < body.y
            || row >= body.y.saturating_add(body.height)
        {
            return false;
        }
        let global_row = self.scroll.saturating_add(usize::from(row - body.y));
        if let Some((live_start, live_end)) = self.last_live_range
            && global_row >= live_start
            && global_row < live_end
        {
            self.focus_live = true;
            self.live_expanded = !self.live_expanded;
            return true;
        }
        let hit = self
            .cache
            .as_ref()
            .and_then(|c| c.entry_at_row(global_row))
            .map(|e| (e.entry_idx, e.expandable));
        if let Some((entry_idx, expandable)) = hit {
            self.focus_live = false;
            self.follow_tail = false;
            self.focused_entry = entry_idx;
            if expandable {
                self.toggle_entry_expand(entry_idx, transcript.entries());
            }
            return true;
        }
        false
    }

    fn handle_search_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.searching = false;
                self.search_query.clear();
                self.search_cursor = 0;
                self.search_matches.clear();
                self.search_cache_key = None;
                self.current_match = 0;
                self.pending_jump_to_match = false;
            }
            KeyCode::Enter => {
                self.searching = false;
                self.current_match = 0;
                self.pending_jump_to_match = true;
            }
            _ => {
                let prev_q = self.search_query.clone();
                if SingleLineInput::edit_key(&mut self.search_query, &mut self.search_cursor, key)
                    && self.search_query != prev_q
                {
                    self.current_match = 0;
                    self.search_cache_key = None;
                }
            }
        }
    }

    fn trigger_copy(&mut self, entries: &[TranscriptEntry], code_only: bool) -> ViewerKeyOutcome {
        if let Some((text, label)) = self.extract_copy_target(entries, code_only) {
            self.copy_feedback = Some(format!("Copied {label}"));
            ViewerKeyOutcome::CopyText { text, label }
        } else {
            self.copy_feedback = Some(if code_only {
                "No code block found".to_owned()
            } else {
                "Nothing to copy".to_owned()
            });
            ViewerKeyOutcome::Continue
        }
    }

    fn extract_copy_target(
        &self,
        entries: &[TranscriptEntry],
        code_only: bool,
    ) -> Option<(String, String)> {
        if code_only {
            if !self.focus_live
                && let Some(TranscriptEntry::AssistantMarkdown { markdown }) =
                    entries.get(self.focused_entry)
                && let Some(code) = extract_last_fenced_code_block(markdown)
            {
                return Some((code, "code block".to_owned()));
            }
            for entry in entries.iter().rev() {
                if let TranscriptEntry::AssistantMarkdown { markdown } = entry
                    && let Some(code) = extract_last_fenced_code_block(markdown)
                {
                    return Some((code, "last code block".to_owned()));
                }
            }
            return None;
        }

        if !self.focus_live
            && let Some(entry) = entries.get(self.focused_entry)
            && let Some((text, label)) = entry_copyable_text(entry)
        {
            return Some((text, label));
        }

        for entry in entries.iter().rev() {
            if let TranscriptEntry::AssistantMarkdown { markdown } = entry
                && !markdown.trim().is_empty()
            {
                return Some((markdown.clone(), "last assistant reply".to_owned()));
            }
        }
        None
    }

    /// 兼容旧入口：渲染全屏 Transcript 详情视图（无实时 Turn）。
    pub fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        transcript: &TranscriptLog,
        theme: &ThemePalette,
    ) -> Option<(u16, u16)> {
        self.render_with_opts(
            area,
            buf,
            transcript,
            theme,
            MarkdownRenderOptions::default(),
        )
    }

    /// 兼容旧入口：按指定 Markdown 选项渲染全屏 Transcript 详情视图。
    pub fn render_with_opts(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        transcript: &TranscriptLog,
        theme: &ThemePalette,
        md_opts: MarkdownRenderOptions,
    ) -> Option<(u16, u16)> {
        self.render_live(area, buf, transcript, None, theme, md_opts)
    }

    /// 渲染完整 `Ctrl+O` 检查器（增量缓存历史 + 可选实时 `LIVE` 区 + 右侧滚动条 + 样式无损搜索高亮）。
    pub fn render_live(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        transcript: &TranscriptLog,
        live: Option<LiveTurnView<'_>>,
        theme: &ThemePalette,
        md_opts: MarkdownRenderOptions,
    ) -> Option<(u16, u16)> {
        if area.width < 12 || area.height < 4 {
            return None;
        }

        let has_scrollbar = area.width > 14;
        let gutter_w: u16 = 2;
        let sb_w = u16::from(has_scrollbar);
        let body_w = area
            .width
            .saturating_sub(gutter_w)
            .saturating_sub(sb_w)
            .max(8);

        self.sync_history_cache(transcript, body_w, theme, md_opts);
        let history_lines = self.cache.as_ref().map_or(0, |c| c.total_lines);

        let live_lines = self.build_live_section_lines(live, body_w, theme, md_opts);
        self.last_live_range = (!live_lines.is_empty()).then_some((
            history_lines,
            history_lines.saturating_add(live_lines.len()),
        ));
        if live_lines.is_empty() && self.focus_live {
            self.focus_live = false;
            if let Some(&latest) = self.visible_expandable_indices(transcript.entries()).last() {
                self.focused_entry = latest;
            }
        }

        let total_lines = history_lines.saturating_add(live_lines.len());
        let content_h = usize::from(area.height.saturating_sub(2));
        self.last_content_height = content_h;
        self.last_total_lines = total_lines;
        self.last_body_rect = Rect::new(
            area.x,
            area.y.saturating_add(1),
            area.width.saturating_sub(sb_w),
            area.height.saturating_sub(2),
        );

        self.update_search_matches(transcript.revision(), &live_lines);

        if self.pending_scroll_to_focus {
            self.pending_scroll_to_focus = false;
            self.scroll_focus_into_view(content_h);
        }

        let max_scroll = total_lines.saturating_sub(content_h);
        if self.follow_tail || self.scroll > max_scroll {
            self.scroll = max_scroll;
        }

        self.render_header(area, buf, transcript.entries().len(), live, theme);
        self.render_body(
            area,
            buf,
            content_h,
            body_w,
            has_scrollbar,
            &live_lines,
            transcript.entries(),
            theme,
        );
        self.render_footer(area, buf, theme)
    }

    fn sync_history_cache(
        &mut self,
        transcript: &TranscriptLog,
        body_w: u16,
        theme: &ThemePalette,
        md_opts: MarkdownRenderOptions,
    ) {
        let entries = transcript.entries();
        let rev = transcript.revision();
        let theme_key = theme.cache_key();
        let compatible = self.cache.as_ref().is_some_and(|c| {
            c.transcript_revision == rev
                && c.body_width == body_w
                && c.theme_key == theme_key
                && c.md_opts == md_opts
                && c.filter == self.filter
                && c.source_entry_count <= entries.len()
        });

        if !compatible {
            let mut cached = Vec::new();
            let mut cursor = 0usize;
            for (idx, entry) in entries.iter().enumerate() {
                if !entry.matches_filter(self.filter) {
                    continue;
                }
                let is_exp = self.is_entry_expanded(idx);
                let item = build_cached_entry(idx, entry, body_w, theme, is_exp, md_opts, cursor);
                cursor = item.end_line;
                cached.push(item);
            }
            self.next_cache_generation = self.next_cache_generation.wrapping_add(1);
            self.cache = Some(ViewerLineCache {
                cache_generation: self.next_cache_generation,
                transcript_revision: rev,
                source_entry_count: entries.len(),
                body_width: body_w,
                theme_key,
                md_opts,
                filter: self.filter,
                entries: cached,
                total_lines: cursor,
            });
            return;
        }

        let expand_all = self.expand_all;
        let expanded_set = &self.expanded;
        let mut mutated = false;
        if let Some(cache) = &mut self.cache {
            let mut dirty_offsets = false;
            // 仅重排展开态发生变化的单条条目（O(1) 切换）
            for item in &mut cache.entries {
                let want_exp = expand_all || expanded_set.contains(&item.entry_idx);
                if item.expandable
                    && item.expanded != want_exp
                    && let Some(entry) = entries.get(item.entry_idx)
                {
                    let rebuilt = build_cached_entry(
                        item.entry_idx,
                        entry,
                        body_w,
                        theme,
                        want_exp,
                        md_opts,
                        0,
                    );
                    item.expanded = want_exp;
                    item.lines = rebuilt.lines;
                    item.plain_lines = rebuilt.plain_lines;
                    dirty_offsets = true;
                }
            }
            // 增量追加新落盘的历史条目
            if cache.source_entry_count < entries.len() {
                let mut cursor = cache.total_lines;
                for (idx, entry) in entries.iter().enumerate().skip(cache.source_entry_count) {
                    if !entry.matches_filter(self.filter) {
                        continue;
                    }
                    let want_exp = expand_all || expanded_set.contains(&idx);
                    let item =
                        build_cached_entry(idx, entry, body_w, theme, want_exp, md_opts, cursor);
                    cursor = item.end_line;
                    cache.entries.push(item);
                }
                cache.source_entry_count = entries.len();
                cache.total_lines = cursor;
                mutated = true;
            }
            if dirty_offsets {
                cache.rebuild_offsets();
                mutated = true;
            }
        }
        if mutated {
            self.next_cache_generation = self.next_cache_generation.wrapping_add(1);
            if let Some(cache) = &mut self.cache {
                cache.cache_generation = self.next_cache_generation;
            }
        }
    }

    fn build_live_section_lines(
        &mut self,
        live: Option<LiveTurnView<'_>>,
        body_w: u16,
        theme: &ThemePalette,
        md_opts: MarkdownRenderOptions,
    ) -> Vec<Line<'static>> {
        let Some(lv) = live.filter(|l| l.is_busy) else {
            self.live_md_cache.clear();
            return Vec::new();
        };

        let spinner =
            SPINNER_FRAMES[usize::try_from(lv.tick_count).unwrap_or(0) % SPINNER_FRAMES.len()];
        let elapsed_ms = if lv.turn.turn_id.is_some() {
            lv.elapsed_ms.saturating_sub(lv.turn.started_ms)
        } else {
            0
        };
        let dur = format_duration_tenths(elapsed_ms);
        let marker = if self.live_expanded { "▾" } else { "▸" };
        let mut out = Vec::new();
        out.push(Line::from(vec![
            Span::styled(format!("{marker} {spinner} LIVE "), theme.accent),
            Span::styled(format!("({dur})"), theme.dim),
        ]));

        // 1. 实时 Thinking（展开态复用折行缓存，避免 60fps 全量重排）
        append_live_thinking(
            &mut out,
            lv,
            body_w,
            self.live_expanded,
            theme,
            &mut self.live_thinking_cache,
        );

        // 2. 实时 Markdown 流式输出（增量缓存）
        let full_md = lv.turn.markdown.full_markdown();
        if full_md.is_empty() {
            self.live_md_cache.clear();
        } else {
            self.live_md_cache.sync(full_md, body_w, theme, md_opts);
            out.extend(self.live_md_cache.committed_lines().iter().cloned());
            out.extend(self.live_md_cache.tail_lines().iter().cloned());
        }

        // 3. 实时工具调用参数流与运行中工具
        append_live_tools(&mut out, lv, spinner, body_w, self.live_expanded, theme);

        out
    }

    fn update_search_matches(&mut self, history_rev: u64, live_lines: &[Line<'static>]) {
        if self.search_query.is_empty() {
            if !self.search_matches.is_empty() || self.search_cache_key.is_some() {
                self.search_matches.clear();
                self.search_cache_key = None;
                self.current_match = 0;
            }
            return;
        }

        let cache_generation = self.cache.as_ref().map_or(0, |c| c.cache_generation);
        let history_len = self.cache.as_ref().map_or(0, |c| c.total_lines);
        let live_fp = live_lines_fingerprint(live_lines);
        let cache_hit = self.search_cache_key.as_ref().is_some_and(|k| {
            k.query == self.search_query
                && k.filter == self.filter
                && k.cache_generation == cache_generation
                && k.history_rev == history_rev
                && k.history_lines == history_len
                && k.live_len == live_lines.len()
                && k.live_fp == live_fp
        });

        if !cache_hit {
            let needle = self.search_query.to_ascii_lowercase();
            let mut matches = Vec::new();
            if let Some(cache) = &self.cache {
                for item in &cache.entries {
                    for (rel, plain) in item.plain_lines.iter().enumerate() {
                        if plain.to_ascii_lowercase().contains(&needle) {
                            matches.push(item.start_line.saturating_add(rel));
                        }
                    }
                }
            }
            for (rel, line) in live_lines.iter().enumerate() {
                if plain_line_text(line).to_ascii_lowercase().contains(&needle) {
                    matches.push(history_len.saturating_add(rel));
                }
            }
            self.search_matches = matches;
            self.search_cache_key = Some(SearchMatchCacheKey {
                query: self.search_query.clone(),
                filter: self.filter,
                cache_generation,
                history_rev,
                history_lines: history_len,
                live_len: live_lines.len(),
                live_fp,
            });
        }

        if self.current_match >= self.search_matches.len() {
            self.current_match = 0;
        }
        if self.pending_jump_to_match {
            self.pending_jump_to_match = false;
            if let Some(&line_y) = self.search_matches.get(self.current_match) {
                self.follow_tail = false;
                self.scroll = line_y;
            }
        }
    }

    fn scroll_focus_into_view(&mut self, content_h: usize) {
        if self.focus_live {
            if let Some((start, end)) = self.last_live_range {
                let span = end.saturating_sub(start);
                if span <= content_h {
                    self.scroll = end.saturating_sub(content_h);
                } else {
                    self.scroll = start;
                    self.follow_tail = false;
                }
            }
            return;
        }
        if let Some((start, end)) = self
            .cache
            .as_ref()
            .and_then(|c| c.range_of(self.focused_entry))
        {
            if start < self.scroll || start >= self.scroll.saturating_add(content_h) {
                // 优先把焦点条目头部放在视口靠上位置（留 2 行上下文），让输入与输出起点一目了然
                self.scroll = start.saturating_sub(2);
            } else if end <= self.scroll.saturating_add(content_h) {
                // 已完整在视口内，保持原滚动不抖动
            } else if start > self.scroll.saturating_add(content_h / 2) {
                self.scroll = start.saturating_sub(2);
            }
        }
    }

    fn render_header(
        &self,
        area: Rect,
        buf: &mut Buffer,
        total_entries: usize,
        live: Option<LiveTurnView<'_>>,
        theme: &ThemePalette,
    ) {
        let focus_badge = if self.focus_live {
            "LIVE".to_owned()
        } else if total_entries == 0 || self.focused_entry >= total_entries {
            format!("#0/{total_entries}")
        } else {
            format!("#{}/{total_entries}", self.focused_entry + 1)
        };
        let state_badge = if live.is_some_and(|l| l.is_busy) {
            if self.follow_tail {
                "● LIVE"
            } else {
                "⏸ PAUSED"
            }
        } else if self.expand_all {
            "all expanded"
        } else {
            "focus mode"
        };
        let max_scroll = self
            .last_total_lines
            .saturating_sub(self.last_content_height);
        let pct = self
            .scroll
            .min(max_scroll)
            .saturating_mul(100)
            .checked_div(max_scroll)
            .unwrap_or(100);
        let mouse_tag = if self.mouse_capture {
            "mouse:on"
        } else {
            "mouse:off"
        };
        let header = format!(
            " Inspector · {state_badge} · [{}] · {focus_badge} · {pct}% · {mouse_tag} ",
            self.filter.label()
        );
        let h_clipped = truncate_str_to_width(&header, usize::from(area.width));
        let h_pad = usize::from(area.width).saturating_sub(display_width(&h_clipped));
        Line::from(vec![
            Span::styled(h_clipped, theme.selection),
            Span::styled(" ".repeat(h_pad), theme.selection),
        ])
        .render(Rect::new(area.x, area.y, area.width, 1), buf);
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal inspector body renderer"
    )]
    fn render_body(
        &self,
        area: Rect,
        buf: &mut Buffer,
        content_h: usize,
        body_w: u16,
        has_scrollbar: bool,
        live_lines: &[Line<'static>],
        entries: &[TranscriptEntry],
        theme: &ThemePalette,
    ) {
        let needle_lower = self.search_query.to_ascii_lowercase();
        let active_match_row = self.search_matches.get(self.current_match).copied();
        let history_len = self.cache.as_ref().map_or(0, |c| c.total_lines);
        let row_w = body_w.saturating_add(2);

        for row in 0..content_h {
            let y = area
                .y
                .saturating_add(1)
                .saturating_add(u16::try_from(row).unwrap_or(0));
            let global_row = self.scroll.saturating_add(row);

            let (gutter, line_ref) = if global_row < history_len {
                let Some((entry_idx, line, _plain)) =
                    self.cache.as_ref().and_then(|c| c.line_at(global_row))
                else {
                    continue;
                };
                let is_focus = !self.focus_live
                    && entry_idx == self.focused_entry
                    && entries
                        .get(entry_idx)
                        .is_some_and(TranscriptEntry::is_expandable);
                let is_first_row_of_focus = is_focus
                    && self
                        .cache
                        .as_ref()
                        .and_then(|c| c.range_of(entry_idx))
                        .is_some_and(|(s, _)| s == global_row);
                let g = if is_first_row_of_focus {
                    Span::styled("▸ ", theme.accent)
                } else if is_focus {
                    Span::styled("┃ ", theme.accent)
                } else {
                    Span::raw("  ")
                };
                (g, line)
            } else {
                let rel = global_row.saturating_sub(history_len);
                let Some(line) = live_lines.get(rel) else {
                    continue;
                };
                let g = if self.focus_live {
                    Span::styled(if rel == 0 { "▸ " } else { "┃ " }, theme.accent)
                } else {
                    Span::raw("  ")
                };
                (g, line)
            };

            let mut spans = vec![gutter];
            if needle_lower.is_empty() {
                spans.extend(line_ref.spans.iter().cloned());
            } else {
                let hl_style = if active_match_row == Some(global_row) {
                    theme.selection
                } else {
                    theme.match_highlight
                };
                spans.extend(highlight_line_preserving_styles(
                    line_ref,
                    &needle_lower,
                    hl_style,
                ));
            }
            truncate_line_to_width(&Line::from(spans), row_w)
                .render(Rect::new(area.x, y, row_w, 1), buf);
        }

        if has_scrollbar && content_h > 0 && self.last_total_lines > content_h {
            let sb_x = area.x.saturating_add(area.width.saturating_sub(1));
            let max_scroll = self.last_total_lines.saturating_sub(content_h);
            let thumb_h = (content_h.saturating_mul(content_h) / self.last_total_lines.max(1))
                .clamp(1, content_h);
            let track_avail = content_h.saturating_sub(thumb_h);
            let thumb_top = self
                .scroll
                .min(max_scroll)
                .saturating_mul(track_avail)
                .checked_div(max_scroll)
                .unwrap_or(0);
            for row in 0..content_h {
                let y = area
                    .y
                    .saturating_add(1)
                    .saturating_add(u16::try_from(row).unwrap_or(0));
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

    fn render_footer(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> Option<(u16, u16)> {
        let footer_y = area.y.saturating_add(area.height.saturating_sub(1));
        if self.searching {
            let bar = format!(
                "/{}  ({} hits · Enter jump · Esc cancel)",
                self.search_query,
                self.search_matches.len()
            );
            let clipped = truncate_str_to_width(&bar, usize::from(area.width));
            let pad = usize::from(area.width).saturating_sub(display_width(&clipped));
            Line::from(vec![
                Span::styled(clipped, theme.info),
                Span::raw(" ".repeat(pad)),
            ])
            .render(Rect::new(area.x, footer_y, area.width, 1), buf);
            let max_cx = area.x.saturating_add(area.width.saturating_sub(1));
            let cursor_cols = SingleLineInput::cursor_col(&self.search_query, self.search_cursor);
            let cx = area
                .x
                .saturating_add(1)
                .saturating_add(u16::try_from(cursor_cols).unwrap_or(0))
                .min(max_cx);
            return Some((cx, footer_y));
        }

        if let Some(ref fb) = self.copy_feedback {
            let msg = format!(" ✓ {fb} ");
            let f_clipped = truncate_str_to_width(&msg, usize::from(area.width));
            let f_pad = usize::from(area.width).saturating_sub(display_width(&f_clipped));
            Line::from(vec![
                Span::styled(f_clipped, theme.success),
                Span::raw(" ".repeat(f_pad)),
            ])
            .render(Rect::new(area.x, footer_y, area.width, 1), buf);
            return None;
        }

        let hits = if self.search_query.is_empty() {
            String::new()
        } else {
            format!(" ({} hits)", self.search_matches.len())
        };
        let footer = format!(
            " ↑/↓ select · Enter toggle · y copy · c code · o solo · E all · 1-4 filter · / search{hits} · m mouse · Esc back "
        );
        let f_clipped = truncate_str_to_width(&footer, usize::from(area.width));
        let f_pad = usize::from(area.width).saturating_sub(display_width(&f_clipped));
        Line::from(vec![
            Span::styled(f_clipped, theme.dim),
            Span::raw(" ".repeat(f_pad)),
        ])
        .render(Rect::new(area.x, footer_y, area.width, 1), buf);
        None
    }
}

fn fnv_tail_fp(text: &str) -> u64 {
    let bytes = text.as_bytes();
    let tail = if bytes.len() > 64 {
        &bytes[bytes.len() - 64..]
    } else {
        bytes
    };
    let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ (bytes.len() as u64);
    for &b in tail {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn live_lines_fingerprint(lines: &[Line<'static>]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ (lines.len() as u64);
    for line in lines {
        for span in &line.spans {
            for &b in span.content.as_bytes() {
                hash ^= u64::from(b);
                hash = hash.wrapping_mul(0x0100_0000_01b3);
            }
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// 从 Markdown 文本中提取最后一个围栏代码块的正文（供 `c` 快捷键复制代码）。
pub(crate) fn extract_last_fenced_code_block(markdown: &str) -> Option<String> {
    let mut in_fence: Option<(char, usize)> = None;
    let mut current = String::new();
    let mut last_code: Option<String> = None;

    for raw in markdown.lines() {
        let trimmed = raw.trim_start();
        if let Some((fc, flen)) = in_fence {
            let count = trimmed.bytes().take_while(|&b| b == fc as u8).count();
            if count >= flen && trimmed[count..].trim().is_empty() {
                let code = current.trim_end_matches('\n').to_owned();
                if !code.is_empty() {
                    last_code = Some(code);
                }
                current.clear();
                in_fence = None;
            } else {
                current.push_str(raw);
                current.push('\n');
            }
        } else if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fc = trimmed.chars().next().unwrap_or('`');
            let flen = trimmed.bytes().take_while(|&b| b == fc as u8).count();
            in_fence = Some((fc, flen));
            current.clear();
        }
    }
    last_code
}

fn entry_copyable_text(entry: &TranscriptEntry) -> Option<(String, String)> {
    match entry {
        TranscriptEntry::AssistantMarkdown { markdown } if !markdown.trim().is_empty() => {
            Some((markdown.clone(), "assistant reply".to_owned()))
        }
        TranscriptEntry::Thinking { text, .. } if !text.trim().is_empty() => {
            Some((text.clone(), "thinking".to_owned()))
        }
        TranscriptEntry::ToolExecution {
            full_output,
            output_preview,
            tool_name,
            ..
        } => {
            let body = full_output.as_deref().unwrap_or(output_preview.as_str());
            (!body.trim().is_empty()).then(|| (body.to_owned(), format!("{tool_name} output")))
        }
        TranscriptEntry::CommandReport { title, body, .. } if !body.trim().is_empty() => {
            Some((body.clone(), title.clone()))
        }
        TranscriptEntry::UserMessage { text, .. } if !text.trim().is_empty() => {
            Some((text.clone(), "user message".to_owned()))
        }
        _ => None,
    }
}

fn append_live_thinking(
    out: &mut Vec<Line<'static>>,
    lv: LiveTurnView<'_>,
    body_w: u16,
    expanded: bool,
    theme: &ThemePalette,
    cache: &mut LiveThinkingCache,
) {
    if lv.turn.thinking_buf.is_empty() {
        if cache.source_bytes != 0 {
            *cache = LiveThinkingCache::default();
        }
        return;
    }
    let fp = fnv_tail_fp(&lv.turn.thinking_buf);
    let theme_key = theme.cache_key();
    let cache_valid = cache.source_bytes == lv.turn.thinking_buf.len()
        && cache.tail_fp == fp
        && cache.width == body_w
        && cache.theme_key == theme_key;
    let line_count = if cache_valid && cache.line_count > 0 {
        cache.line_count
    } else {
        lv.turn.thinking_buf.lines().count().max(1)
    };
    let think_ms = lv
        .turn
        .thinking_started_ms
        .map_or(0, |s| lv.elapsed_ms.saturating_sub(s));
    let think_dur = format_duration_tenths(think_ms);
    if expanded {
        out.push(Line::from(Span::styled(
            format!("▾ Thinking ({think_dur} · {line_count} lines)"),
            theme.thinking,
        )));
        if !cache_valid || cache.wrapped_lines.is_empty() {
            let bar = Span::styled("  │ ", theme.dim);
            let mut wrapped = Vec::new();
            for raw in lv.turn.thinking_buf.lines() {
                wrapped.extend(wrap_line(
                    &Line::from(Span::styled(raw.to_owned(), theme.thinking)),
                    body_w,
                    Some(bar.clone()),
                    Some(&bar),
                ));
            }
            cache.source_bytes = lv.turn.thinking_buf.len();
            cache.tail_fp = fp;
            cache.width = body_w;
            cache.theme_key = theme_key;
            cache.line_count = line_count;
            cache.wrapped_lines = wrapped;
        }
        out.extend(cache.wrapped_lines.iter().cloned());
    } else {
        out.push(Line::from(Span::styled(
            format!("▸ Thinking ({think_dur} · {line_count} lines)"),
            theme.thinking,
        )));
    }
}

fn append_live_tools(
    out: &mut Vec<Line<'static>>,
    lv: LiveTurnView<'_>,
    spinner: &str,
    body_w: u16,
    expanded: bool,
    theme: &ThemePalette,
) {
    for call in &lv.turn.streaming_tool_calls {
        let c_dur = format_duration_tenths(lv.elapsed_ms.saturating_sub(call.started_ms));
        let label = escape_untrusted_text(&call.display_header());
        out.push(Line::from(vec![
            Span::styled(format!("{spinner} "), theme.info),
            Span::styled(format!("Preparing {label}"), theme.bold),
            Span::styled(
                format!(" · {} [{c_dur}]", format_bytes_compact(call.args_bytes)),
                theme.tool_meta,
            ),
        ]));
        if expanded && !call.args_buf.trim().is_empty() {
            let rail = Span::styled("  │ ", theme.dim);
            let mut visual_budget = 24usize;
            let mut truncated = false;
            let col_budget = usize::from(body_w.max(8));
            for line in call.args_buf.lines() {
                if visual_budget == 0 {
                    truncated = true;
                    break;
                }
                // 预裁剪超长单行压缩 JSON，避免每帧对 64KB 单行做全量转义与折行
                let byte_cap = visual_budget
                    .saturating_add(1)
                    .saturating_mul(col_budget)
                    .saturating_mul(2);
                let (slice, was_clipped) = if line.len() > byte_cap {
                    let mut end = byte_cap;
                    while end > 0 && !line.is_char_boundary(end) {
                        end -= 1;
                    }
                    (&line[..end], true)
                } else {
                    (line, false)
                };
                let safe = escape_untrusted_text(slice);
                let wrapped = wrap_line(
                    &Line::from(Span::styled(safe, theme.tool_meta)),
                    body_w,
                    Some(rail.clone()),
                    Some(&rail),
                );
                if wrapped.len() > visual_budget {
                    out.extend(wrapped.into_iter().take(visual_budget));
                    truncated = true;
                    break;
                }
                visual_budget -= wrapped.len();
                out.extend(wrapped);
                if was_clipped {
                    truncated = true;
                    break;
                }
            }
            if truncated {
                out.push(Line::from(vec![
                    rail,
                    Span::styled("… (streaming args preview capped)", theme.dim),
                ]));
            }
        }
    }

    for tool in &lv.turn.active_tools {
        let t_dur = format_duration_tenths(lv.elapsed_ms.saturating_sub(tool.started_ms));
        out.push(Line::from(vec![
            Span::styled(format!("{spinner} "), theme.tool_running),
            Span::styled(escape_untrusted_text(&tool.header), theme.bold),
            Span::styled(format!("  [{t_dur}]"), theme.tool_meta),
        ]));
        if expanded {
            if let Some(input) = &tool.input {
                render_tool_input_details(out, &tool.tool_name, input, false, body_w, theme);
            }
            let rail = Span::styled("  ⎿ ", theme.dim);
            let cont = Span::styled("    ", theme.dim);
            for (idx, prog) in tool.progress_lines.iter().enumerate() {
                let pfx = if idx == 0 { rail.clone() } else { cont.clone() };
                let safe = escape_untrusted_text(prog);
                out.extend(wrap_line(
                    &Line::from(Span::styled(safe, theme.normal)),
                    body_w,
                    Some(pfx),
                    Some(&cont),
                ));
            }
        } else if let Some(last) = tool.progress_lines.back() {
            let cont = Span::styled("    ", theme.dim);
            let safe = escape_untrusted_text(last);
            out.extend(wrap_line(
                &Line::from(Span::styled(safe, theme.dim)),
                body_w,
                Some(Span::styled("  ⎿ ", theme.dim)),
                Some(&cont),
            ));
        }
    }
}

fn build_cached_entry(
    entry_idx: usize,
    entry: &TranscriptEntry,
    body_w: u16,
    theme: &ThemePalette,
    expanded: bool,
    md_opts: MarkdownRenderOptions,
    start_line: usize,
) -> CachedViewerEntry {
    let mut lines = Vec::new();
    for raw in render_entry_inspector_with_opts(entry, body_w, theme, expanded, md_opts) {
        lines.extend(wrap_line(&raw, body_w, None, None));
    }
    let plain_lines = lines.iter().map(plain_line_text).collect();
    let end_line = start_line.saturating_add(lines.len());
    CachedViewerEntry {
        entry_idx,
        expandable: entry.is_expandable(),
        expanded,
        start_line,
        end_line,
        lines,
        plain_lines,
    }
}

fn plain_line_text(line: &Line<'static>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

/// 在保留原行各 Span 样式的前提下，对命中搜索关键字的片段精准着色。
fn highlight_line_preserving_styles(
    line: &Line<'static>,
    needle_lower: &str,
    hl_style: Style,
) -> Vec<Span<'static>> {
    if needle_lower.is_empty() {
        return line.spans.clone();
    }
    let full_plain = plain_line_text(line);
    let full_lower = full_plain.to_ascii_lowercase();
    if !full_lower.contains(needle_lower) {
        return line.spans.clone();
    }

    // 收集字符级的命中区间 [char_start, char_end)
    let needle_chars = needle_lower.chars().count();
    let mut hit_ranges: Vec<(usize, usize)> = Vec::new();
    let mut search_from = 0usize;
    while let Some(rel_byte) = full_lower[search_from..].find(needle_lower) {
        let byte_start = search_from + rel_byte;
        let char_start = full_lower[..byte_start].chars().count();
        let char_end = char_start + needle_chars;
        hit_ranges.push((char_start, char_end));
        search_from = byte_start + needle_lower.len().max(1);
    }

    let mut out = Vec::new();
    let mut char_cursor = 0usize;
    for span in &line.spans {
        let base_style = line.style.patch(span.style);
        let mut buf = String::new();
        let mut cur_hl = false;
        for ch in span.content.chars() {
            let is_hl = hit_ranges
                .iter()
                .any(|&(s, e)| char_cursor >= s && char_cursor < e);
            if is_hl != cur_hl && !buf.is_empty() {
                out.push(Span::styled(
                    std::mem::take(&mut buf),
                    if cur_hl { hl_style } else { base_style },
                ));
            }
            cur_hl = is_hl;
            buf.push(ch);
            char_cursor = char_cursor.saturating_add(1);
        }
        if !buf.is_empty() {
            out.push(Span::styled(
                buf,
                if cur_hl { hl_style } else { base_style },
            ));
        }
    }
    out
}

fn format_duration_tenths(duration_ms: u64) -> String {
    let tenths = duration_ms / 100;
    format!("{}.{}s", tenths / 10, tenths % 10)
}

#[allow(clippy::cast_precision_loss)]
fn format_bytes_compact(bytes: usize) -> String {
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
    use crate::state::{ActiveToolState, StreamingToolCallState};
    use medal_protocol::TurnId;
    use serde_json::json;
    use std::collections::VecDeque;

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
    fn ctrl_o_expands_only_current_entry_and_up_arrow_selects_previous() {
        let theme = ThemePalette::adaptive(false);
        let mut log = TranscriptLog::new();
        log.push(TranscriptEntry::Thinking {
            text: "first secret thought\nline two".to_owned(),
            duration_ms: 1200,
            line_count: 2,
        });
        log.push(TranscriptEntry::ToolExecution {
            call_id: "c1".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: "Bash(echo one)".to_owned(),
            input: Some(json!({"command": "echo one --verbose-first"})),
            output_preview: "one".to_owned(),
            full_output: Some("one-output-detail".to_owned()),
            is_error: false,
            duration_ms: 300,
        });
        log.push(TranscriptEntry::ToolExecution {
            call_id: "c2".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: "Bash(echo two)".to_owned(),
            input: Some(json!({"command": "echo two --verbose-latest"})),
            output_preview: "two".to_owned(),
            full_output: Some("two-output-detail".to_owned()),
            is_error: false,
            duration_ms: 400,
        });

        let mut viewer = TranscriptViewerState::default();
        viewer.open_for_current(log.entries(), None, false, true);
        assert!(!viewer.expand_all);
        assert_eq!(viewer.focused_entry, 2);
        assert!(viewer.expanded.contains(&2));
        assert!(!viewer.expanded.contains(&0));
        assert!(!viewer.expanded.contains(&1));

        let area = Rect::new(0, 0, 72, 16);
        let mut buf = Buffer::empty(area);
        viewer.render(area, &mut buf, &log, &theme);
        let rendered = buf_text(&buf, area);
        assert!(rendered.contains("--verbose-latest"), "{rendered}");
        assert!(rendered.contains("two-output-detail"), "{rendered}");
        assert!(!rendered.contains("first secret thought"), "{rendered}");

        // 按上箭头选中前一条 c1，再按 Enter 展开 c1
        viewer.handle_key_event(
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            &log,
            16,
            false,
        );
        assert_eq!(viewer.focused_entry, 1);
        viewer.handle_key_event(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            &log,
            16,
            false,
        );
        assert!(viewer.expanded.contains(&1));

        // 按 o 独占展开当前选中项 c1（收起 c2）
        viewer.handle_key_event(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE),
            &log,
            16,
            false,
        );
        assert!(viewer.expanded.contains(&1));
        assert!(!viewer.expanded.contains(&2));
    }

    #[test]
    fn viewer_renders_live_tail_with_streaming_tools_and_thinking() {
        let theme = ThemePalette::adaptive(true);
        let log = TranscriptLog::new();
        let mut turn = TurnRuntimeState {
            turn_id: Some(TurnId::new()),
            started_ms: 0,
            ..TurnRuntimeState::default()
        };
        turn.thinking_buf.push_str("live thinking line");
        turn.thinking_started_ms = Some(100);
        turn.markdown.push_delta("Live streaming **answer**");
        let mut call = StreamingToolCallState::new("sc1".to_owned(), "edit_file".to_owned(), 200);
        call.append_args(r#"{"path":"src/main.rs","old_text":"a"}"#);
        turn.streaming_tool_calls.push(call);
        let mut prog = VecDeque::new();
        prog.push_back("Compiling medal-tui".to_owned());
        turn.active_tools.push(ActiveToolState {
            call_id: "at1".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header: "Bash(cargo check)".to_owned(),
            input: Some(json!({"command": "cargo check"})),
            started_tick: 1,
            started_ms: 300,
            progress: Some("Compiling medal-tui".to_owned()),
            progress_lines: prog,
            total_progress_lines: 1,
        });

        let mut viewer = TranscriptViewerState::default();
        viewer.open_for_current(log.entries(), None, true, true);
        assert!(viewer.focus_live);
        assert!(viewer.follow_tail);

        let area = Rect::new(0, 0, 76, 20);
        let mut buf = Buffer::empty(area);
        let live = LiveTurnView {
            is_busy: true,
            elapsed_ms: 1500,
            tick_count: 10,
            turn: &turn,
        };
        viewer.render_live(
            area,
            &mut buf,
            &log,
            Some(live),
            &theme,
            MarkdownRenderOptions::default(),
        );
        let rendered = buf_text(&buf, area);
        assert!(rendered.contains("LIVE"), "{rendered}");
        assert!(rendered.contains("live thinking line"), "{rendered}");
        assert!(rendered.contains("Live streaming"), "{rendered}");
        assert!(
            rendered.contains("Preparing Edit(src/main.rs)"),
            "{rendered}"
        );
        assert!(rendered.contains("Compiling medal-tui"), "{rendered}");
    }

    #[test]
    fn viewer_filters_clicks_and_highlights_preserving_styles() {
        let theme = ThemePalette::adaptive(true);
        let mut log = TranscriptLog::new();
        log.push(TranscriptEntry::Thinking {
            text: "analyze issue".to_owned(),
            duration_ms: 500,
            line_count: 1,
        });
        log.push(TranscriptEntry::ToolExecution {
            call_id: "c_err".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: "Bash(cargo test)".to_owned(),
            input: Some(json!({"command": "cargo test --workspace"})),
            output_preview: "failed".to_owned(),
            full_output: Some("test failed with keyword_needle".to_owned()),
            is_error: true,
            duration_ms: 900,
        });

        let mut viewer = TranscriptViewerState::default();
        viewer.open_for_current(log.entries(), None, false, true);
        let area = Rect::new(0, 0, 76, 20);

        // 切到 Errors 过滤（按 '4'），仅展示失败工具
        viewer.handle_key_event(
            KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE),
            &log,
            20,
            false,
        );
        assert_eq!(viewer.filter, TranscriptFilter::Errors);
        let mut err_buf = Buffer::empty(area);
        viewer.render(area, &mut err_buf, &log, &theme);
        let err_text = buf_text(&err_buf, area);
        assert!(err_text.contains("[Errors]"), "{err_text}");
        assert!(err_text.contains("Bash(cargo test)"), "{err_text}");

        // 左键点击第 1 行正文切换该错误工具展开/折叠
        let before_exp = viewer.expanded.contains(&1);
        assert!(viewer.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 6,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
            &log,
        ));
        assert_ne!(viewer.expanded.contains(&1), before_exp);

        // 样式保留搜索高亮：非命中部分保留原始样式，命中部分使用高亮样式
        let styled_line = Line::from(vec![
            Span::styled("prefix ", theme.diff_add),
            Span::styled("keyword_needle", theme.diff_add),
            Span::styled(" suffix", theme.diff_del),
        ]);
        let hl = highlight_line_preserving_styles(&styled_line, "keyword_needle", theme.selection);
        assert_eq!(hl.len(), 3);
        assert_eq!(hl[0].style, theme.diff_add);
        assert_eq!(hl[1].style, theme.selection);
        assert_eq!(hl[2].style, theme.diff_del);

        // Esc 取消搜索会彻底清空关键字与高亮结果
        viewer.handle_key_event(
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
            &log,
            20,
            false,
        );
        viewer.handle_key_event(
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
            &log,
            20,
            false,
        );
        viewer.handle_key_event(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &log,
            20,
            false,
        );
        assert!(!viewer.searching);
        assert_eq!(viewer.search_query, "");
        assert_eq!(viewer.search_matches, [] as [usize; 0]);
    }

    #[test]
    fn viewer_copy_shortcuts_extract_reply_and_code_block_with_feedback() {
        let mut log = TranscriptLog::new();
        log.push(TranscriptEntry::AssistantMarkdown {
            markdown: "Here is code:\n```rust\nfn answer() -> u32 { 42 }\n```\nDone.".to_owned(),
        });

        let mut viewer = TranscriptViewerState::default();
        viewer.open_for_current(log.entries(), None, false, false);

        let y_out = viewer.handle_key_event(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &log,
            20,
            false,
        );
        assert!(matches!(
            y_out,
            ViewerKeyOutcome::CopyText { ref text, .. } if text.contains("Here is code:")
        ));
        assert!(
            viewer
                .copy_feedback
                .as_deref()
                .is_some_and(|s| s.contains("Copied"))
        );

        let c_out = viewer.handle_key_event(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE),
            &log,
            20,
            false,
        );
        assert_eq!(
            c_out,
            ViewerKeyOutcome::CopyText {
                text: "fn answer() -> u32 { 42 }".to_owned(),
                label: "code block".to_owned(),
            }
        );
    }

    #[test]
    fn search_cache_invalidates_on_expand_and_hashes_all_live_lines() {
        let theme = ThemePalette::adaptive(true);
        let mut log = TranscriptLog::new();
        log.push(TranscriptEntry::Thinking {
            text: "hidden_secret_token_alpha".to_owned(),
            duration_ms: 120,
            line_count: 1,
        });
        log.push(TranscriptEntry::Thinking {
            text: "latest_thinking_beta".to_owned(),
            duration_ms: 100,
            line_count: 1,
        });

        let mut viewer = TranscriptViewerState::default();
        viewer.open_for_current(log.entries(), None, false, false);
        viewer.search_query = "hidden_secret_token_alpha".to_owned();
        let area = Rect::new(0, 0, 80, 20);
        let mut buf = Buffer::empty(area);

        // Entry 0 is collapsed initially -> 0 search hits
        viewer.render(area, &mut buf, &log, &theme);
        assert!(viewer.search_matches.is_empty());

        // Collapse entry 1 and expand entry 0 (total lines may even stay identical!)
        viewer.expanded.clear();
        viewer.expanded.insert(0);
        viewer.render(area, &mut buf, &log, &theme);
        assert!(
            !viewer.search_matches.is_empty(),
            "expanding entry 0 must bump cache_generation and recompute search_matches"
        );

        // live_lines_fingerprint hashes ALL lines, not only the last 4
        let lines_a: Vec<Line<'static>> = (0..10).map(|i| Line::from(format!("row {i}"))).collect();
        let mut lines_b = lines_a.clone();
        lines_b[0] = Line::from("row 0 mutated");
        assert_ne!(
            live_lines_fingerprint(&lines_a),
            live_lines_fingerprint(&lines_b)
        );
    }
}
