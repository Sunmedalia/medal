use super::prompt_rail::{PromptRailState, ScrollbarGeometry};
use super::{
    Buffer, Line, MarkdownRenderOptions, Rect, ScreenMode, Span, StatusBarView, TextSelection,
    ThemePalette, TuiState, VisualLineMeta, Widget, apply_selection_highlight,
    desired_status_bar_height, display_width, has_active_todos, has_status_strip,
    push_streaming_thinking_lines, push_streaming_tool_call_lines,
    push_streaming_tools_lines_with_owners, render_active_area, render_queue_strip,
    render_status_bar, render_status_strip, render_todo_strip, rewrap_visual_line_with_meta,
    truncate_line_to_width, truncate_str_to_width, wrap_line_with_meta,
};

/// 渲染 `/fullscreen` 完整交互式工作区并返回底部输入框/弹窗光标位置。
pub fn render_fullscreen_workspace(
    state: &mut TuiState,
    area: Rect,
    buf: &mut Buffer,
) -> Option<(u16, u16)> {
    state.fullscreen.scroll_hint_rect = Rect::ZERO;
    if area.width < 12 || area.height < 6 {
        state.fullscreen.last_pane_rect = Rect::ZERO;
        state.fullscreen.scrollbar_geom = None;
        state.fullscreen.scrollbar_drag = None;
        state.fullscreen.prompt_rail.close();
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
    let status_h = u16::from(has_status_strip(state));
    let queue_h = u16::from(!state.follow_up_queue.is_empty());
    let todo_h = u16::from(has_active_todos(state));

    let max_dock_h = if state.overlay.is_some() {
        area.height.max(1)
    } else {
        area.height.saturating_sub(2).max(2)
    };
    let max_active_h = max_dock_h
        .saturating_sub(sb_h)
        .saturating_sub(status_h)
        .saturating_sub(queue_h)
        .saturating_sub(todo_h)
        .max(1);
    let (active_h, comp_h) = if let Some(overlay) = &state.overlay {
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
        (comp_h.saturating_add(pop_h).min(max_active_h), comp_h)
    };

    let dock_h = todo_h
        .saturating_add(status_h)
        .saturating_add(queue_h)
        .saturating_add(active_h)
        .saturating_add(sb_h);
    let pane_h = area.height.saturating_sub(dock_h);

    render_history_pane(state, area, pane_h, buf);

    let scroll_below = if state.fullscreen.follow_tail {
        None
    } else {
        let max_scroll = state
            .fullscreen
            .last_total_lines
            .saturating_sub(state.fullscreen.last_pane_height);
        let diff = max_scroll.saturating_sub(state.fullscreen.scroll);
        (diff > 0).then_some(diff)
    };

    let mut dock_y = area.y.saturating_add(pane_h);
    if todo_h > 0 {
        render_todo_strip(state, Rect::new(area.x, dock_y, area.width, 1), buf);
        dock_y = dock_y.saturating_add(1);
    }
    if status_h > 0 {
        render_status_strip(state, Rect::new(area.x, dock_y, area.width, 1), buf);
        dock_y = dock_y.saturating_add(1);
    }
    if queue_h > 0 {
        render_queue_strip(state, Rect::new(area.x, dock_y, area.width, 1), buf);
        dock_y = dock_y.saturating_add(1);
    }

    let cursor = if active_h > 0 {
        let active_rect = Rect::new(area.x, dock_y, area.width, active_h);
        dock_y = dock_y.saturating_add(active_h);
        let (cursor, scroll_hint) =
            render_active_area(state, active_rect, comp_h, scroll_below, buf);
        state.fullscreen.scroll_hint_rect = scroll_hint;
        cursor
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
    state.fullscreen.scrollbar_geom = if has_sb && pane_h > 0 {
        ScrollbarGeometry::compute(pane_rect, total_rows, scroll)
    } else {
        state.fullscreen.scrollbar_drag = None;
        None
    };

    if state.fullscreen.prompt_rail.open {
        if pane_h == 0 || !PromptRailState::can_fit(pane_rect) {
            state.fullscreen.prompt_rail.close();
        } else {
            state.fullscreen.prompt_rail.sync_entries(
                state.fullscreen.line_cache.as_ref(),
                &state.transcript,
                scroll,
                pane_rows,
            );
            if state.fullscreen.prompt_rail.entries.is_empty() {
                state.fullscreen.prompt_rail.close();
            }
        }
    }

    if pane_h > 0 {
        let selection = state.fullscreen.selection;
        let show_scrollbar = has_sb && !state.fullscreen.prompt_rail.open;
        let dragging_sb = state.fullscreen.scrollbar_drag.is_some();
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
            show_scrollbar,
            dragging_sb,
            selection,
            &state.theme,
            buf,
        );

        if state.fullscreen.prompt_rail.open {
            state
                .fullscreen
                .prompt_rail
                .render(pane_rect, &state.transcript, &state.theme, buf);
        }
    }
    state.fullscreen.last_total_lines = total_rows;
    state.fullscreen.last_pane_height = pane_rows;
    state.fullscreen.scroll = scroll;
    state.fullscreen.follow_tail = scroll == max_scroll;
}

pub(crate) fn status_bar_view_from_state(state: &TuiState) -> StatusBarView<'_> {
    StatusBarView {
        approver: state.session.approver.as_deref(),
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
pub(super) fn render_transcript_pane_indexed<'a>(
    total_rows: usize,
    lookup: impl Fn(usize) -> Option<&'a Line<'static>>,
    scroll: usize,
    body_w: u16,
    pane_rect: Rect,
    has_scrollbar: bool,
    dragging_scrollbar: bool,
    selection: Option<TextSelection>,
    theme: &ThemePalette,
    buf: &mut Buffer,
) {
    let pane_rows = usize::from(pane_rect.height);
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

    if has_scrollbar
        && let Some(geom) = ScrollbarGeometry::compute(pane_rect, total_rows, scroll)
        && geom.is_scrollable()
    {
        let thumb_style = if dragging_scrollbar {
            theme.accent
        } else {
            theme.composer_border
        };
        for row in 0..geom.pane_rows {
            let y = geom.rect.y.saturating_add(u16::try_from(row).unwrap_or(0));
            let (sym, st) = if geom.hits_thumb(row) {
                ("┃", thumb_style)
            } else {
                ("│", theme.rule)
            };
            if let Some(cell) = buf.cell_mut((geom.rect.x, y)) {
                cell.set_symbol(sym).set_style(st);
            }
        }
    }
}
