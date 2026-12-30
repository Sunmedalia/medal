//! 交互式全屏工作区（`/fullscreen`）：按条目增量缓存可滚动对话区、原地点击展开、增量流式渲染与统一底部停靠区。

use std::collections::BTreeSet;

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::markdown::{IncrementalMarkdownCache, MarkdownRenderOptions};
use crate::state::{ScreenMode, TuiState};
use crate::status_bar::{StatusBarView, desired_status_bar_height, render_status_bar};
use crate::theme::ThemePalette;
use crate::transcript::{
    TranscriptEntry, TranscriptLog, render_entry_compact_with_opts,
    render_entry_inspector_with_opts,
};
use crate::widgets::{
    has_active_todos, push_streaming_thinking_lines, push_streaming_tool_call_lines,
    push_streaming_tools_lines, render_active_area, render_status_strip, render_todo_strip,
};
use crate::wrap::{truncate_line_to_width, truncate_str_to_width, wrap_line};

#[derive(Debug, Clone)]
struct CachedFsEntry {
    entry_idx: usize,
    expandable: bool,
    expanded: bool,
    start_line: usize,
    end_line: usize,
    lines: Vec<Line<'static>>,
}

#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
struct TranscriptLineCache {
    transcript_revision: u64,
    entry_count: usize,
    width: u16,
    show_live_thinking: bool,
    markdown_line_numbers: bool,
    use_color: bool,
    is_light: bool,
    entries: Vec<CachedFsEntry>,
    total_lines: usize,
}

impl TranscriptLineCache {
    fn line_at(&self, global_row: usize) -> Option<&Line<'static>> {
        if global_row >= self.total_lines || self.entries.is_empty() {
            return None;
        }
        let pos = self.entries.partition_point(|e| e.end_line <= global_row);
        let item = self.entries.get(pos)?;
        let rel = global_row.checked_sub(item.start_line)?;
        item.lines.get(rel)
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

/// `/fullscreen` 交互式全屏工作区的滚动、原地展开与增量行缓存状态。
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
    /// 在 `/fullscreen` 对话区中通过鼠标点击原地展开的条目索引集合。
    pub expanded_entries: BTreeSet<usize>,
    /// 最近一次点击选中的可展开条目索引（供 `Ctrl+O` 直接聚焦承接）。
    pub selected_entry: Option<usize>,
    /// 切换到全屏时刻已经刷入 Inline Scrollback 的条目数（退出回 Inline 时增量补刷）。
    pub(crate) inline_synced_entries: usize,
    last_pane_rect: Rect,
    line_cache: Option<TranscriptLineCache>,
    streaming_cache: IncrementalMarkdownCache,
}

impl Default for FullscreenState {
    fn default() -> Self {
        Self {
            scroll: 0,
            follow_tail: true,
            last_total_lines: 0,
            last_pane_height: 0,
            expanded_entries: BTreeSet::new(),
            selected_entry: None,
            inline_synced_entries: 0,
            last_pane_rect: Rect::ZERO,
            line_cache: None,
            streaming_cache: IncrementalMarkdownCache::default(),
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

    /// 清空已缓存的历史视觉行（例如会话切换或 `/rewind` 后调用）。
    pub fn invalidate_cache(&mut self) {
        self.line_cache = None;
        self.streaming_cache.clear();
        self.expanded_entries.clear();
        self.selected_entry = None;
    }

    pub(crate) fn invalidate_streaming_cache(&mut self) {
        self.streaming_cache.clear();
    }

    /// 处理 `/fullscreen` 历史对话区内的鼠标左键点击：命中可展开条目时原地切换展开/折叠。
    pub fn handle_click(&mut self, col: u16, row: u16, transcript: &TranscriptLog) -> bool {
        let pane = self.last_pane_rect;
        if pane.width == 0
            || pane.height == 0
            || col < pane.x
            || col >= pane.x.saturating_add(pane.width)
            || row < pane.y
            || row >= pane.y.saturating_add(pane.height)
        {
            return false;
        }
        let global_row = self.scroll.saturating_add(usize::from(row - pane.y));
        let hit = self
            .line_cache
            .as_ref()
            .and_then(|c| c.entry_at_row(global_row))
            .map(|e| (e.entry_idx, e.expandable));
        if let Some((entry_idx, expandable)) = hit
            && expandable
            && transcript
                .entries()
                .get(entry_idx)
                .is_some_and(TranscriptEntry::is_expandable)
        {
            self.follow_tail = false;
            self.selected_entry = Some(entry_idx);
            if !self.expanded_entries.remove(&entry_idx) {
                self.expanded_entries.insert(entry_idx);
            }
            return true;
        }
        false
    }

    fn sync_finalized_cache(
        &mut self,
        transcript: &TranscriptLog,
        body_w: u16,
        show_live_thinking: bool,
        markdown_line_numbers: bool,
        theme: &ThemePalette,
    ) {
        let state_entries = transcript.entries();
        let rev = transcript.revision();
        let compatible = self.line_cache.as_ref().is_some_and(|c| {
            c.transcript_revision == rev
                && c.width == body_w
                && c.show_live_thinking == show_live_thinking
                && c.markdown_line_numbers == markdown_line_numbers
                && c.use_color == theme.use_color
                && c.is_light == theme.is_light
                && c.entry_count <= state_entries.len()
        });
        let md_opts = MarkdownRenderOptions {
            show_line_numbers: markdown_line_numbers,
        };
        if !compatible {
            let mut entries = Vec::with_capacity(state_entries.len());
            let mut cursor = 0usize;
            for (idx, entry) in state_entries.iter().enumerate() {
                let is_exp = self.expanded_entries.contains(&idx);
                let item = build_fs_entry(
                    idx,
                    entry,
                    body_w,
                    theme,
                    show_live_thinking,
                    is_exp,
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
                use_color: theme.use_color,
                is_light: theme.is_light,
                entries,
                total_lines: cursor,
            });
            return;
        }

        let expanded = &self.expanded_entries;
        if let Some(cache) = &mut self.line_cache {
            let mut dirty_offsets = false;
            for item in &mut cache.entries {
                let want_exp = expanded.contains(&item.entry_idx);
                if item.expandable
                    && item.expanded != want_exp
                    && let Some(entry) = state_entries.get(item.entry_idx)
                {
                    let rebuilt = build_fs_entry(
                        item.entry_idx,
                        entry,
                        body_w,
                        theme,
                        show_live_thinking,
                        want_exp,
                        md_opts,
                        0,
                    );
                    item.expanded = want_exp;
                    item.lines = rebuilt.lines;
                    dirty_offsets = true;
                }
            }
            if cache.entry_count < state_entries.len() {
                let mut cursor = cache.total_lines;
                for (idx, entry) in state_entries.iter().enumerate().skip(cache.entry_count) {
                    let is_exp = expanded.contains(&idx);
                    let item = build_fs_entry(
                        idx,
                        entry,
                        body_w,
                        theme,
                        show_live_thinking,
                        is_exp,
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
            }
        }
    }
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
    toggled: bool,
    md_opts: MarkdownRenderOptions,
    start_line: usize,
) -> CachedFsEntry {
    // Thinking 条目点击作为相对 show_live_thinking 的反相切换，保证在 show_live_thinking=true 时也能点收起
    let raw_lines = if matches!(entry, TranscriptEntry::Thinking { .. }) {
        let effective_show = show_live_thinking ^ toggled;
        if toggled {
            render_entry_inspector_with_opts(entry, body_w, theme, effective_show, md_opts)
        } else {
            render_entry_compact_with_opts(entry, body_w, theme, effective_show, md_opts)
        }
    } else if toggled {
        render_entry_inspector_with_opts(entry, body_w, theme, true, md_opts)
    } else {
        render_entry_compact_with_opts(entry, body_w, theme, show_live_thinking, md_opts)
    };
    let mut lines = Vec::new();
    for raw in raw_lines {
        lines.extend(wrap_line(&raw, body_w, None, None));
    }
    let end_line = start_line.saturating_add(lines.len());
    CachedFsEntry {
        entry_idx,
        expandable: entry.is_expandable(),
        expanded: toggled,
        start_line,
        end_line,
        lines,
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
        let comp_h = state.composer.desired_height(area.width, cmax);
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

    let mut thinking_wrapped = Vec::new();
    {
        let mut raw = Vec::new();
        push_streaming_thinking_lines(state, &mut raw);
        for line in raw {
            thinking_wrapped.extend(wrap_line(&line, body_w, None, None));
        }
    }

    let mut tools_wrapped = Vec::new();
    {
        let mut raw = Vec::new();
        push_streaming_tool_call_lines(state, &mut raw);
        push_streaming_tools_lines(state, &mut raw);
        for line in raw {
            tools_wrapped.extend(wrap_line(&line, body_w, None, None));
        }
    }

    state.fullscreen.streaming_cache.sync(
        state.turn.markdown.full_markdown(),
        body_w,
        &state.theme,
        md_opts,
    );
    state.fullscreen.sync_finalized_cache(
        &state.transcript,
        body_w,
        show_live,
        line_nums,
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
        .saturating_add(thinking_wrapped.len())
        .saturating_add(md_committed.len())
        .saturating_add(md_tail.len())
        .saturating_add(tools_wrapped.len());
    let max_scroll = total_rows.saturating_sub(pane_rows);
    let scroll = if follow_tail {
        max_scroll
    } else {
        requested.min(max_scroll)
    };
    let pane_rect = Rect::new(area.x, area.y, area.width, pane_h);
    state.fullscreen.last_pane_rect = Rect::new(area.x, area.y, body_w, pane_h);

    if pane_h > 0 {
        let history_cache = state.fullscreen.line_cache.as_ref();
        render_transcript_pane_indexed(
            total_rows,
            |global_row| {
                lookup_fullscreen_row(
                    global_row,
                    history_cache,
                    history_len,
                    &thinking_wrapped,
                    md_committed,
                    md_tail,
                    &tools_wrapped,
                )
            },
            scroll,
            body_w,
            pane_rect,
            has_sb,
            &state.theme,
            buf,
        );
    }
    state.fullscreen.last_total_lines = total_rows;
    state.fullscreen.last_pane_height = pane_rows;
    state.fullscreen.scroll = scroll;
    state.fullscreen.follow_tail = scroll == max_scroll;
}

fn lookup_fullscreen_row<'a>(
    global_row: usize,
    history: Option<&'a TranscriptLineCache>,
    history_len: usize,
    thinking: &'a [Line<'static>],
    md_committed: &'a [Line<'static>],
    md_tail: &'a [Line<'static>],
    tools: &'a [Line<'static>],
) -> Option<&'a Line<'static>> {
    if global_row < history_len {
        return history.and_then(|c| c.line_at(global_row));
    }
    let r1 = global_row - history_len;
    if r1 < thinking.len() {
        return thinking.get(r1);
    }
    let r2 = r1 - thinking.len();
    if r2 < md_committed.len() {
        return md_committed.get(r2);
    }
    let r3 = r2 - md_committed.len();
    if r3 < md_tail.len() {
        return md_tail.get(r3);
    }
    tools.get(r3 - md_tail.len())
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
    theme: &ThemePalette,
    buf: &mut Buffer,
) {
    let pane_rows = usize::from(pane_rect.height);
    let max_scroll = total_rows.saturating_sub(pane_rows);
    for row in 0..pane_rows {
        let Some(line) = lookup(scroll.saturating_add(row)) else {
            break;
        };
        let y = pane_rect.y.saturating_add(u16::try_from(row).unwrap_or(0));
        truncate_line_to_width(line, body_w).render(Rect::new(pane_rect.x, y, body_w, 1), buf);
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

    #[test]
    fn fullscreen_click_toggles_expandable_entry_in_place_and_hands_focus_to_ctrl_o() {
        use crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };
        use serde_json::json;

        let mut st = fullscreen_test_state(false);
        st.transcript.push(TranscriptEntry::ToolExecution {
            call_id: "c_click".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header_summary: "Bash(echo hi)".to_owned(),
            input: Some(json!({"command": "echo hi --full-clicked-arg"})),
            output_preview: "line 1".to_owned(),
            full_output: Some("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8-expanded-tail".to_owned()),
            is_error: false,
            duration_ms: 150,
        });

        let area = Rect::new(0, 0, 80, 20);
        let mut buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut buf);
        let before = buf_text(&buf, area);
        assert!(!before.contains("l8-expanded-tail"), "{before}");

        // 找到工具卡片行并模拟左键点击原地展开
        let tool_row = (0..12u16)
            .find(|&y| buf_text(&buf, Rect::new(0, y, 80, 1)).contains("Bash(echo hi)"))
            .expect("tool row in fullscreen pane");
        assert!(st.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 6,
                row: tool_row,
                modifiers: KeyModifiers::NONE,
            },
            80,
            20,
        ));
        assert_eq!(st.fullscreen.selected_entry, Some(1));
        assert!(st.fullscreen.expanded_entries.contains(&1));

        let mut expanded_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut expanded_buf);
        let after = buf_text(&expanded_buf, area);
        assert!(after.contains("--full-clicked-arg"), "{after}");
        assert!(after.contains("l8-expanded-tail"), "{after}");

        // 此时按 Ctrl+O 会直接承接选中条目 #1 并只展开它
        st.handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            80,
            20,
        );
        assert!(st.is_fullscreen_transcript());
        assert_eq!(st.viewer.focused_entry, 1);
        assert!(st.viewer.expanded.contains(&1));

        // 退出回 fullscreen，验证 show_live_thinking=true 时点击 Thinking 条目能原地收起且暂停 follow_tail
        st.handle_key(key(KeyCode::Esc), 80, 20);
        st.show_live_thinking = true;
        st.fullscreen.follow_tail = true;
        st.transcript.push(TranscriptEntry::Thinking {
            text: "deep thought detail line".to_owned(),
            duration_ms: 800,
            line_count: 1,
        });
        let mut t_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut t_buf);
        let before_t = buf_text(&t_buf, area);
        assert!(before_t.contains("deep thought detail line"), "{before_t}");
        let think_row = (0..15u16)
            .find(|&y| buf_text(&t_buf, Rect::new(0, y, 80, 1)).contains("Thought for"))
            .expect("thinking row");
        assert!(st.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 6,
                row: think_row,
                modifiers: KeyModifiers::NONE,
            },
            80,
            20,
        ));
        assert!(!st.fullscreen.follow_tail);
        let mut t_collapsed = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut t_collapsed);
        let after_t = buf_text(&t_collapsed, area);
        assert!(!after_t.contains("deep thought detail line"), "{after_t}");
    }

    fn key(code: crossterm::event::KeyCode) -> crossterm::event::KeyEvent {
        crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
    }
}
