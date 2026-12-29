//! 交互式全屏工作区（`/fullscreen`）：顶栏 + 缓存可滚动对话区 + 垂直滚动条 + 统一底部停靠区。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::markdown::MarkdownRenderOptions;
use crate::state::{ScreenMode, TuiState};
use crate::status_bar::{StatusBarView, desired_status_bar_height, render_status_bar};
use crate::theme::ThemePalette;
use crate::transcript::render_entry_compact_with_opts;
use crate::widgets::{build_streaming_tail_lines, render_active_area, render_status_strip};
use crate::wrap::{display_width, truncate_line_to_width, truncate_str_to_width, wrap_line};

#[derive(Debug, Clone)]
struct TranscriptLineCache {
    entry_count: usize,
    width: u16,
    show_live_thinking: bool,
    markdown_line_numbers: bool,
    use_color: bool,
    lines: Vec<Line<'static>>,
}

/// `/fullscreen` 交互式全屏工作区的滚动与行缓存状态。
#[derive(Debug, Clone)]
pub struct FullscreenState {
    /// 当前对话区顶部滚动偏移（Visual Line 下标）。
    pub scroll: usize,
    /// 是否自动贴底跟随最新输出（`LIVE` 模式）。
    pub follow_tail: bool,
    /// 上一次渲染的总视觉行数。
    pub last_total_lines: usize,
    /// 上一次对话区可视高度。
    pub last_pane_height: usize,
    /// 切换到全屏时刻已经刷入 Inline Scrollback 的条目数（退出回 Inline 时增量补刷）。
    pub(crate) inline_synced_entries: usize,
    line_cache: Option<TranscriptLineCache>,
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

    /// 向下滚动指定行数；抵达末尾时自动恢复 `LIVE` 贴底。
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
    }

    fn cached_finalized_lines(
        &mut self,
        state_entries: &[crate::transcript::TranscriptEntry],
        body_w: u16,
        show_live_thinking: bool,
        markdown_line_numbers: bool,
        theme: &ThemePalette,
    ) -> &[Line<'static>] {
        let hit = self.line_cache.as_ref().is_some_and(|c| {
            c.entry_count == state_entries.len()
                && c.width == body_w
                && c.show_live_thinking == show_live_thinking
                && c.markdown_line_numbers == markdown_line_numbers
                && c.use_color == theme.use_color
        });
        if !hit {
            let md_opts = MarkdownRenderOptions {
                show_line_numbers: markdown_line_numbers,
            };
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
}

/// 渲染 `/fullscreen` 完整交互式工作区并返回底部输入框/弹窗光标位置。
pub fn render_fullscreen_workspace(
    state: &mut TuiState,
    area: Rect,
    buf: &mut Buffer,
) -> Option<(u16, u16)> {
    if area.width < 12 || area.height < 6 {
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

    let max_dock_h = area.height.saturating_sub(3).max(2);
    let max_active_h = max_dock_h
        .saturating_sub(sb_h)
        .saturating_sub(status_h)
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
        let pop_h = state.autocomplete.desired_height().min(pop_max);
        (comp_h.saturating_add(pop_h), cmax)
    };

    let dock_h = status_h.saturating_add(active_h).saturating_add(sb_h);
    let pane_h = area.height.saturating_sub(1).saturating_sub(dock_h);

    render_history_and_header(state, area, pane_h, buf);

    let mut dock_y = area.y.saturating_add(1).saturating_add(pane_h);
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

fn render_history_and_header(state: &mut TuiState, area: Rect, pane_h: u16, buf: &mut Buffer) {
    let has_sb = area.width > 12;
    let body_w = if has_sb {
        area.width.saturating_sub(1)
    } else {
        area.width
    };

    let entries = state.transcript.entries();
    let show_live = state.show_live_thinking;
    let line_nums = state.markdown_line_numbers;
    let mut tail = Vec::new();
    for line in build_streaming_tail_lines(state, body_w) {
        tail.extend(wrap_line(&line, body_w, None, None));
    }

    let pane_rows = usize::from(pane_h);
    let follow_tail = state.fullscreen.follow_tail;
    let requested = state.fullscreen.scroll;
    let history = state.fullscreen.cached_finalized_lines(
        entries,
        body_w,
        show_live,
        line_nums,
        &state.theme,
    );
    let total_rows = history.len() + tail.len();
    let max_scroll = total_rows.saturating_sub(pane_rows);
    let scroll = if follow_tail {
        max_scroll
    } else {
        requested.min(max_scroll)
    };
    if pane_h > 0 {
        let pane_rect = Rect::new(area.x, area.y.saturating_add(1), area.width, pane_h);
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
    render_top_header_bar(
        state,
        Rect::new(area.x, area.y, area.width, 1),
        max_scroll,
        buf,
    );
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

fn render_top_header_bar(state: &TuiState, area: Rect, max_scroll: usize, buf: &mut Buffer) {
    let theme = &state.theme;
    let w = usize::from(area.width);
    let git_tag = state
        .session
        .git_branch
        .as_deref()
        .map_or_else(String::new, |b| format!(" ({b})"));
    let ready_dot = if state.session.provider_ready {
        ("●", theme.badge_ok)
    } else {
        ("○", theme.badge_warn)
    };

    let right_text = if state.fullscreen.follow_tail || max_scroll == 0 {
        " LIVE · /fs exit ".to_owned()
    } else {
        let pct = (state.fullscreen.scroll * 100) / max_scroll.max(1);
        format!(" ↑ {pct}% · End follow · /fs exit ")
    };
    let right_w = display_width(&right_text);

    let left_spans = vec![
        Span::styled(" ◆ medal ", theme.brand),
        Span::styled(format!("v{}", state.config.version), theme.dim),
        Span::styled(
            format!(" · {}{git_tag} · ", state.config.workspace_name),
            theme.dim,
        ),
        Span::styled(ready_dot.0, ready_dot.1),
        Span::styled(format!(" {}", state.session.model_id), theme.normal),
    ];
    let left_budget = w.saturating_sub(right_w.saturating_add(1));
    let mut line = truncate_line_to_width(
        &Line::from(left_spans),
        u16::try_from(left_budget).unwrap_or(0),
    );
    let pad = w.saturating_sub(line.width().saturating_add(right_w));
    if pad > 0 {
        line.spans.push(Span::styled(" ".repeat(pad), theme.dim));
    }
    let right_style = if state.fullscreen.follow_tail {
        theme.badge_ok
    } else {
        theme.warn
    };
    line.spans.push(Span::styled(
        truncate_str_to_width(&right_text, w),
        right_style,
    ));
    truncate_line_to_width(&line, area.width).render(area, buf);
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
    let total_rows = history.len() + tail.len();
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
    use crate::{TuiConfig, TuiSessionInfo};
    use medal_core::ThinkingMode;
    use medal_protocol::{AgentEvent, PolicyMode, SessionId, TokenUsage, TurnId};
    use medal_provider::WireProtocol;

    fn fullscreen_test_state(use_color: bool) -> TuiState {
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
            git_branch: Some("main".to_owned()),
        };
        TuiState::new(cfg, sess, Vec::new(), Vec::new(), 80)
    }

    fn buf_text(buf: &Buffer, area: Rect) -> String {
        (0..area.height)
            .map(|y| {
                (0..area.width)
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
    fn fullscreen_workspace_renders_header_scrollbar_live_tail_and_scrolls() {
        for color in [true, false] {
            let mut st = fullscreen_test_state(color);
            assert!(st.is_fullscreen());
            assert!(st.take_pending_scrollback().is_empty());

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

            let area = Rect::new(0, 0, 80, 20);
            let mut buf = Buffer::empty(area);
            let cursor = render_fullscreen_workspace(&mut st, area, &mut buf);
            assert!(cursor.is_some());
            assert!(st.fullscreen.follow_tail);
            assert!(st.fullscreen.last_total_lines > st.fullscreen.last_pane_height);

            let bottom_view = buf_text(&buf, area);
            assert!(bottom_view.contains("medal"));
            assert!(bottom_view.contains("LIVE"));
            assert!(bottom_view.contains("Streaming live answer..."));
            assert!(bottom_view.contains('┃'));

            // Scroll up disables LIVE auto-follow and reveals percentage indicator
            st.fullscreen.scroll_up(15);
            assert!(!st.fullscreen.follow_tail);
            let mut scrolled_buf = Buffer::empty(area);
            render_fullscreen_workspace(&mut st, area, &mut scrolled_buf);
            let scrolled_view = buf_text(&scrolled_buf, area);
            assert!(scrolled_view.contains('%'));

            // Jump to top then back to bottom restores LIVE
            st.fullscreen.jump_top();
            assert_eq!(st.fullscreen.scroll, 0);
            st.fullscreen.jump_bottom();
            assert!(st.fullscreen.follow_tail);
        }
    }
}
