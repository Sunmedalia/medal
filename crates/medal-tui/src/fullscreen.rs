//! 交互式全屏工作区（`/fullscreen`）：缓存可滚动对话区 + 垂直滚动条 + 统一底部停靠区。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::markdown::{MarkdownRenderOptions, render_markdown_with_options};
use crate::state::{ScreenMode, TuiState};
use crate::status_bar::{StatusBarView, desired_status_bar_height, render_status_bar};
use crate::theme::ThemePalette;
use crate::transcript::{TranscriptLog, render_entry_compact_with_opts};
use crate::widgets::{
    has_active_todos, push_streaming_thinking_lines, push_streaming_tools_lines,
    render_active_area, render_status_strip, render_todo_strip,
};
use crate::wrap::{truncate_line_to_width, truncate_str_to_width, wrap_line};

#[derive(Debug, Clone)]
struct TranscriptLineCache {
    transcript_revision: u64,
    entry_count: usize,
    width: u16,
    show_live_thinking: bool,
    markdown_line_numbers: bool,
    use_color: bool,
    lines: Vec<Line<'static>>,
}

#[derive(Debug, Clone)]
struct StreamingMarkdownCache {
    byte_len: usize,
    width: u16,
    markdown_line_numbers: bool,
    use_color: bool,
    lines: Vec<Line<'static>>,
}

/// `/fullscreen` 交互式全屏工作区的滚动与行缓存状态。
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
    /// 切换到全屏时刻已经刷入 Inline Scrollback 的条目数（退出回 Inline 时增量补刷）。
    pub(crate) inline_synced_entries: usize,
    line_cache: Option<TranscriptLineCache>,
    streaming_cache: Option<StreamingMarkdownCache>,
}

impl Default for FullscreenState {
    fn default() -> Self {
        Self {
            scroll: 0,
            follow_tail: true,
            last_total_lines: 0,
            last_pane_height: 0,
            inline_synced_entries: 0,
            line_cache: None,
            streaming_cache: None,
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
        self.streaming_cache = None;
    }

    pub(crate) fn invalidate_streaming_cache(&mut self) {
        self.streaming_cache = None;
    }

    fn cached_finalized_lines(
        &mut self,
        transcript: &TranscriptLog,
        body_w: u16,
        show_live_thinking: bool,
        markdown_line_numbers: bool,
        theme: &ThemePalette,
    ) -> &[Line<'static>] {
        let state_entries = transcript.entries();
        let rev = transcript.revision();
        let compatible = self.line_cache.as_ref().is_some_and(|c| {
            c.transcript_revision == rev
                && c.width == body_w
                && c.show_live_thinking == show_live_thinking
                && c.markdown_line_numbers == markdown_line_numbers
                && c.use_color == theme.use_color
                && c.entry_count <= state_entries.len()
        });
        let md_opts = MarkdownRenderOptions {
            show_line_numbers: markdown_line_numbers,
        };
        if compatible {
            if let Some(cache) = &mut self.line_cache
                && cache.entry_count < state_entries.len()
            {
                for entry in &state_entries[cache.entry_count..] {
                    for raw in render_entry_compact_with_opts(
                        entry,
                        body_w,
                        theme,
                        show_live_thinking,
                        md_opts,
                    ) {
                        cache.lines.extend(wrap_line(&raw, body_w, None, None));
                    }
                }
                cache.entry_count = state_entries.len();
            }
        } else {
            let mut lines = Vec::new();
            for entry in state_entries {
                for raw in render_entry_compact_with_opts(
                    entry,
                    body_w,
                    theme,
                    show_live_thinking,
                    md_opts,
                ) {
                    lines.extend(wrap_line(&raw, body_w, None, None));
                }
            }
            self.line_cache = Some(TranscriptLineCache {
                transcript_revision: rev,
                entry_count: state_entries.len(),
                width: body_w,
                show_live_thinking,
                markdown_line_numbers,
                use_color: theme.use_color,
                lines,
            });
        }
        self.line_cache.as_ref().map_or(&[], |c| c.lines.as_slice())
    }

    fn cached_streaming_markdown_lines(
        &mut self,
        full_md: &str,
        body_w: u16,
        markdown_line_numbers: bool,
        theme: &ThemePalette,
    ) -> &[Line<'static>] {
        if full_md.is_empty() {
            self.streaming_cache = None;
            return &[];
        }
        let hit = self.streaming_cache.as_ref().is_some_and(|c| {
            c.byte_len == full_md.len()
                && c.width == body_w
                && c.markdown_line_numbers == markdown_line_numbers
                && c.use_color == theme.use_color
        });
        if !hit {
            let opts = MarkdownRenderOptions {
                show_line_numbers: markdown_line_numbers,
            };
            let mut lines = Vec::new();
            for raw in render_markdown_with_options(full_md, body_w, theme, opts) {
                lines.extend(wrap_line(&raw, body_w, None, None));
            }
            self.streaming_cache = Some(StreamingMarkdownCache {
                byte_len: full_md.len(),
                width: body_w,
                markdown_line_numbers,
                use_color: theme.use_color,
                lines,
            });
        }
        self.streaming_cache
            .as_ref()
            .map_or(&[], |c| c.lines.as_slice())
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
    let mut thinking_raw = Vec::new();
    push_streaming_thinking_lines(state, &mut thinking_raw);
    let mut tools_raw = Vec::new();
    push_streaming_tools_lines(state, &mut tools_raw);

    let mut tail = Vec::new();
    for line in thinking_raw {
        tail.extend(wrap_line(&line, body_w, None, None));
    }
    {
        let full_md = state.turn.markdown.full_markdown();
        let md_lines = state.fullscreen.cached_streaming_markdown_lines(
            full_md,
            body_w,
            line_nums,
            &state.theme,
        );
        tail.extend(md_lines.iter().cloned());
    }
    for line in tools_raw {
        tail.extend(wrap_line(&line, body_w, None, None));
    }

    let pane_rows = usize::from(pane_h);
    let follow_tail = state.fullscreen.follow_tail;
    let requested = state.fullscreen.scroll;
    let history = state.fullscreen.cached_finalized_lines(
        &state.transcript,
        body_w,
        show_live,
        line_nums,
        &state.theme,
    );
    let total_rows = history.len().saturating_add(tail.len());
    let max_scroll = total_rows.saturating_sub(pane_rows);
    let scroll = if follow_tail {
        max_scroll
    } else {
        requested.min(max_scroll)
    };
    if pane_h > 0 {
        let pane_rect = Rect::new(area.x, area.y, area.width, pane_h);
        render_transcript_pane(
            (history, &tail),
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
        is_fullscreen: matches!(state.screen_mode, ScreenMode::Fullscreen),
        ctrl_c_armed: state.ctrl_c_armed(),
        esc_armed: state.esc_armed(),
    }
}

fn render_transcript_pane(
    (history, tail): (&[Line<'static>], &[Line<'static>]),
    scroll: usize,
    body_w: u16,
    pane_rect: Rect,
    has_scrollbar: bool,
    theme: &ThemePalette,
    buf: &mut Buffer,
) {
    let pane_rows = usize::from(pane_rect.height);
    let total_rows = history.len().saturating_add(tail.len());
    let max_scroll = total_rows.saturating_sub(pane_rows);
    let visible = history
        .iter()
        .skip(scroll)
        .chain(tail.iter().skip(scroll.saturating_sub(history.len())))
        .take(pane_rows);
    for (row, line) in visible.enumerate() {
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
}
