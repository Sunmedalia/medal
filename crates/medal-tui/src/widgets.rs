//! 底部动态视口布局编排器：流式尾部、多工具并发进度、状态条、覆盖层、编辑器与自适应状态栏。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::chrome::render_key_hint_spans;
use crate::composer::ComposerRenderCtx;
use crate::popup::{ActiveOverlay, render_help_overlay, render_picker_box};
use crate::state::TuiState;
use crate::wrap::{display_width, truncate_line_to_width, truncate_str_to_width};

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// 根据当前状态与终端尺寸计算底部动态视口所需总行数。
pub fn desired_viewport_height(state: &TuiState, screen_width: u16, screen_height: u16) -> u16 {
    if screen_height <= 4 {
        return screen_height.max(1);
    }
    let footer_h = footer_height(screen_height);
    let max_body_h = screen_height.saturating_sub(footer_h).max(2);

    let active_h = if let Some(overlay) = &state.overlay {
        overlay.desired_height(screen_width, max_body_h, &state.theme)
    } else {
        let comp_max = (max_body_h / 2).clamp(3, 8);
        let comp_h = state.composer.desired_height(screen_width, comp_max);
        let pop_max = max_body_h.saturating_sub(comp_h);
        let pop_h = state.autocomplete.desired_height().min(pop_max);
        comp_h.saturating_add(pop_h)
    };

    let status_h = u16::from(
        state.is_busy()
            || state.compacting
            || !state.follow_up_queue.is_empty()
            || state.bg_activity.is_some(),
    );
    let tail_budget = screen_height
        .saturating_sub(footer_h)
        .saturating_sub(active_h)
        .saturating_sub(status_h)
        .min((screen_height / 3).max(2));
    let tail_lines = build_streaming_tail_lines(state, screen_width);
    let tail_h = u16::try_from(tail_lines.len())
        .unwrap_or(u16::MAX)
        .min(tail_budget);

    tail_h
        .saturating_add(status_h)
        .saturating_add(active_h)
        .saturating_add(footer_h)
        .clamp(1, screen_height)
}

/// 将完整底部动态视口渲染到 `area` 中，并返回硬件光标相对 `(0, 0)` 的位置（供 IME 跟随）。
pub fn render_inline_viewport(
    state: &TuiState,
    area: Rect,
    screen_height: u16,
    buf: &mut Buffer,
) -> Option<(u16, u16)> {
    if area.width == 0 || area.height == 0 {
        return None;
    }

    let footer_h = footer_height(screen_height).min(area.height);
    let mut remaining_h = area.height.saturating_sub(footer_h);
    let mut y = area.y;

    let status_h = u16::from(
        remaining_h > 0
            && (state.is_busy()
                || state.compacting
                || !state.follow_up_queue.is_empty()
                || state.bg_activity.is_some()),
    );

    let max_body_h = screen_height.saturating_sub(footer_h).max(2);
    let (active_h, comp_max) = if let Some(overlay) = &state.overlay {
        let cap = remaining_h.saturating_sub(status_h).max(1);
        let h = overlay
            .desired_height(area.width, cap, &state.theme)
            .min(cap);
        (h, 0)
    } else {
        let cap = remaining_h.saturating_sub(status_h);
        let cmax = (max_body_h / 2).clamp(3, 8).min(cap);
        let comp_h = state.composer.desired_height(area.width, cmax);
        let pop_max = cap.saturating_sub(comp_h);
        let pop_h = state.autocomplete.desired_height().min(pop_max);
        (comp_h.saturating_add(pop_h), cmax)
    };

    let tail_h = remaining_h
        .saturating_sub(status_h)
        .saturating_sub(active_h);

    if tail_h > 0 {
        let tail_lines = build_streaming_tail_lines(state, area.width);
        let skip = tail_lines.len().saturating_sub(usize::from(tail_h));
        for (idx, line) in tail_lines.into_iter().skip(skip).enumerate() {
            let row_y = y.saturating_add(u16::try_from(idx).unwrap_or(0));
            truncate_line_to_width(&line, area.width)
                .render(Rect::new(area.x, row_y, area.width, 1), buf);
        }
        y = y.saturating_add(tail_h);
        remaining_h = remaining_h.saturating_sub(tail_h);
    }

    if status_h > 0 && remaining_h > 0 {
        render_status_strip(state, Rect::new(area.x, y, area.width, 1), buf);
        y = y.saturating_add(1);
        remaining_h = remaining_h.saturating_sub(1);
    }

    let mut cursor = None;
    let draw_active_h = active_h.min(remaining_h);
    if draw_active_h > 0 {
        let active_rect = Rect::new(area.x, y, area.width, draw_active_h);
        cursor = render_active_area(state, active_rect, comp_max, buf);
        y = y.saturating_add(draw_active_h);
    }

    if footer_h > 0 {
        let footer_rect = Rect::new(area.x, y, area.width, footer_h);
        render_footer(state, footer_rect, buf);
    }

    cursor
}

fn footer_height(screen_height: u16) -> u16 {
    if screen_height >= 12 { 2 } else { 1 }
}

fn build_streaming_tail_lines(state: &TuiState, width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let theme = &state.theme;

    if !state.turn.thinking_buf.is_empty() {
        let line_count = state.turn.thinking_buf.lines().count().max(1);
        if state.show_live_thinking {
            lines.push(Line::from(Span::styled(
                format!("▾ Thinking ({line_count} lines, Ctrl+T to collapse)"),
                theme.thinking,
            )));
            let tail: Vec<&str> = state.turn.thinking_buf.lines().collect();
            let skip = tail.len().saturating_sub(5);
            for raw in tail.into_iter().skip(skip) {
                lines.push(Line::from(vec![
                    Span::styled("  │ ", theme.dim),
                    Span::styled(raw.to_owned(), theme.thinking),
                ]));
            }
        } else {
            lines.push(Line::from(Span::styled(
                format!("▸ Thinking ({line_count} lines · Ctrl+T to preview)"),
                theme.thinking,
            )));
        }
    }

    let md_tail = state.turn.markdown.active_tail_lines(width, theme);
    lines.extend(md_tail);

    let spinner =
        SPINNER_FRAMES[usize::try_from(state.tick_count).unwrap_or(0) % SPINNER_FRAMES.len()];
    if state.turn.active_tools.len() > 1 {
        lines.push(Line::from(Span::styled(
            format!(
                "{spinner} Running {} tools in parallel…",
                state.turn.active_tools.len()
            ),
            theme.info,
        )));
    }
    for tool in &state.turn.active_tools {
        let elapsed_ms = state
            .tick_count
            .saturating_sub(tool.started_tick)
            .saturating_mul(80);
        let dur = format_duration_tenths(elapsed_ms);
        lines.push(Line::from(vec![
            Span::styled(format!("{spinner} "), theme.tool_running),
            Span::styled(tool.header.clone(), theme.bold),
            Span::styled(format!("  [{dur}]"), theme.tool_meta),
        ]));
        if let Some(prog) = &tool.progress {
            lines.push(Line::from(vec![
                Span::styled("  ⎿ ", theme.dim),
                Span::styled(prog.clone(), theme.dim),
            ]));
        }
    }

    lines
}

fn render_status_strip(state: &TuiState, area: Rect, buf: &mut Buffer) {
    let theme = &state.theme;
    let spinner =
        SPINNER_FRAMES[usize::try_from(state.tick_count).unwrap_or(0) % SPINNER_FRAMES.len()];
    let mut spans = Vec::new();

    if state.compacting {
        let elapsed_ms = state
            .tick_count
            .saturating_sub(state.compacting_started_tick)
            .saturating_mul(80);
        let dur = format_duration_tenths(elapsed_ms);
        spans.push(Span::styled(
            format!("{spinner} Compacting context ({dur} · Esc to cancel)"),
            theme.info,
        ));
    } else if state.turn.turn_id.is_some() {
        let elapsed_ms = state
            .tick_count
            .saturating_sub(state.turn.started_tick)
            .saturating_mul(80);
        let dur = format_duration_tenths(elapsed_ms);
        spans.push(Span::styled(
            format!("{spinner} Working ({dur} · Esc interrupt)"),
            theme.info,
        ));
    } else if let Some(ref bg) = state.bg_activity {
        spans.push(Span::styled(format!("{spinner} {bg}"), theme.info));
    }

    if state.steer_sent_count > 0 {
        spans.push(Span::styled(
            format!("  ↳ Steer x{}", state.steer_sent_count),
            theme.accent,
        ));
    }

    if !state.follow_up_queue.is_empty() {
        let preview = state
            .follow_up_queue
            .front()
            .map_or("", |s| s.lines().next().unwrap_or(""));
        spans.push(Span::styled(
            format!(
                "  ⏳ Queued ({}): {}",
                state.follow_up_queue.len(),
                truncate_str_to_width(preview, 24)
            ),
            theme.warn,
        ));
    }

    truncate_line_to_width(&Line::from(spans), area.width).render(area, buf);
}

fn render_active_area(
    state: &TuiState,
    area: Rect,
    comp_max: u16,
    buf: &mut Buffer,
) -> Option<(u16, u16)> {
    let theme = &state.theme;
    if let Some(overlay) = &state.overlay {
        return render_overlay_area(state, overlay, area, buf);
    }

    let comp_h = state
        .composer
        .desired_height(area.width, comp_max.min(area.height));
    let pop_h = state
        .autocomplete
        .desired_height()
        .min(area.height.saturating_sub(comp_h));
    if pop_h >= 3 {
        let pop_rect = Rect::new(area.x, area.y, area.width, pop_h);
        state.autocomplete.render(pop_rect, buf, theme);
    }
    let comp_rect = Rect::new(
        area.x,
        area.y.saturating_add(pop_h),
        area.width,
        area.height.saturating_sub(pop_h),
    );
    let hint = state.inline_slash_hint();
    state.composer.render(
        comp_rect,
        buf,
        theme,
        ComposerRenderCtx {
            busy: state.is_busy() || state.compacting,
            provider_ready: state.session.provider_ready,
            inline_hint: hint.as_deref(),
        },
    )
}

fn render_overlay_area(
    state: &TuiState,
    overlay: &ActiveOverlay,
    area: Rect,
    buf: &mut Buffer,
) -> Option<(u16, u16)> {
    let theme = &state.theme;
    match overlay {
        ActiveOverlay::Approval(app) => app.render(area, buf, theme, state.config.read_only),
        ActiveOverlay::ModelPicker(mp) => {
            let scope = if mp.ready_only { "ready-only" } else { "all" };
            let hint =
                format!(" Tab filter:{scope} · Ctrl+K key · F5 sync · Enter switch · Esc close ");
            render_picker_box(
                &mp.picker,
                area,
                buf,
                theme,
                |m| {
                    let price = match (m.input_per_mtok, m.output_per_mtok) {
                        (Some(i), Some(o)) => format!("${i:.2}/${o:.2}"),
                        _ => "-".to_owned(),
                    };
                    let ready = if m.auth_ready { "●" } else { "○" };
                    let auth = m.auth_tag.as_deref().unwrap_or("no key");
                    let meta = format!(
                        "{ready} {} · {}k · {price} · {auth}",
                        m.provider_id,
                        m.context_window / 1000
                    );
                    let active = m.model_id == state.session.model_id;
                    (m.model_id.clone(), meta, active)
                },
                &hint,
            )
        }
        ActiveOverlay::SessionPicker(sp) => {
            let scope = if sp.picker.show_all {
                "all"
            } else {
                "workspace"
            };
            let hint = if let Some((_, ref draft)) = sp.renaming {
                format!(" Rename: {draft}_ · Enter save · Esc cancel ")
            } else if let Some(sid) = sp.confirm_delete {
                let s = sid.to_string();
                format!(
                    " Delete {}? [y] confirm / [any] cancel ",
                    &s[..s.len().min(8)]
                )
            } else if let Some((ref msg, _)) = sp.status_msg {
                format!(" {msg} · Tab:{scope} · Esc close ")
            } else {
                format!(" Tab:{scope} · Ctrl+R rename · Ctrl+E export · Ctrl+X delete · Esc close ")
            };
            render_picker_box(
                &sp.picker,
                area,
                buf,
                theme,
                |s| {
                    let sid = s.id.to_string();
                    let short = &sid[..sid.len().min(8)];
                    let label = s
                        .title
                        .clone()
                        .unwrap_or_else(|| format!("{short} ({})", s.model));
                    let meta = format!("{short} · {} · {} entries", s.model, s.entry_count);
                    (label, meta, s.is_current)
                },
                &hint,
            )
        }
        ActiveOverlay::RewindPicker(picker) => render_picker_box(
            picker,
            area,
            buf,
            theme,
            |rp| {
                let eid = rp.user_entry_id.to_string();
                let short = &eid[..eid.len().min(8)];
                let label = format!("Turn {:>2}: {}", rp.turn_index, rp.preview);
                (label, short.to_owned(), false)
            },
            " ↑/↓ select · Enter rewind before turn · Esc close ",
        ),
        ActiveOverlay::Auth(auth) => auth.render(area, buf, theme, state.tick_count),
        ActiveOverlay::Settings(settings) => settings.render(area, buf, theme),
        ActiveOverlay::Doctor(doctor) => doctor.render(area, buf, theme),
        ActiveOverlay::Help { scroll } => {
            render_help_overlay(*scroll, &state.commands, area, buf, theme);
            None
        }
    }
}

fn render_footer(state: &TuiState, area: Rect, buf: &mut Buffer) {
    let theme = &state.theme;
    let w = usize::from(area.width);
    let (mode_label, mode_style) = theme.policy_badge(state.session.policy_mode);
    let ws_name = state.config.workspace_name.as_str();
    let git_part = state
        .session
        .git_branch
        .as_deref()
        .map_or_else(String::new, |b| format!(" (git:{b})"));
    let sandbox_str = if state.config.sandbox_enabled {
        "sandbox:on"
    } else {
        "sandbox:off"
    };

    let mut left_spans = vec![Span::styled(mode_label, mode_style)];
    if !state.session.provider_ready {
        left_spans.push(Span::styled(" · ⚠ no key", theme.badge_warn));
    }
    if state.session.doctor_issue_count > 0 {
        left_spans.push(Span::styled(
            format!(" · ⚠ doctor:{}", state.session.doctor_issue_count),
            theme.warn,
        ));
    }
    left_spans.push(Span::styled(
        format!(" · {ws_name}{git_part} · {sandbox_str}"),
        theme.dim,
    ));

    let effort_str = state
        .session
        .effort
        .as_deref()
        .map_or_else(String::new, |e| format!(" [{e}]"));
    let pct = state.session.context_utilization_percent;
    let ctx_style = if pct >= 85 {
        theme.ctx_danger
    } else if pct >= 70 {
        theme.ctx_warn
    } else {
        theme.ctx_ok
    };
    let bar_w = 8usize;
    let filled = usize::from(pct).min(100) * bar_w / 100;
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(bar_w - filled));
    let cost_part = state
        .session
        .estimated_cost_usd
        .map_or_else(String::new, |c| format!(" · ${c:.3}"));

    let right_spans = vec![
        Span::styled(
            format!("{}{effort_str} · ctx {pct}% ", state.session.model_id),
            theme.dim,
        ),
        Span::styled(format!("[{bar}]"), ctx_style),
        Span::styled(cost_part, theme.dim),
    ];

    let left_w: usize = left_spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let right_w: usize = right_spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();

    let mut row1 = Vec::new();
    if left_w + right_w + 2 <= w {
        row1.extend(left_spans);
        row1.push(Span::raw(" ".repeat(w - left_w - right_w)));
        row1.extend(right_spans);
    } else if right_w + 12 <= w {
        let left_line = truncate_line_to_width(
            &Line::from(left_spans),
            u16::try_from(w - right_w - 1).unwrap_or(10),
        );
        let lw: usize = left_line
            .spans
            .iter()
            .map(|s| display_width(s.content.as_ref()))
            .sum();
        row1.extend(left_line.spans);
        row1.push(Span::raw(" ".repeat(w.saturating_sub(lw + right_w))));
        row1.extend(right_spans);
    } else {
        row1.extend(right_spans);
    }

    truncate_line_to_width(&Line::from(row1), area.width)
        .render(Rect::new(area.x, area.y, area.width, 1), buf);

    if area.height >= 2 {
        render_footer_hints(
            state,
            Rect::new(area.x, area.y.saturating_add(1), area.width, 1),
            buf,
        );
    }
}

fn render_footer_hints(state: &TuiState, row_rect: Rect, buf: &mut Buffer) {
    let theme = &state.theme;
    let w = usize::from(row_rect.width);
    if state.ctrl_c_armed() {
        let msg = truncate_str_to_width("Press Ctrl+C again to exit", w);
        Line::from(Span::styled(msg, theme.warn)).render(row_rect, buf);
        return;
    }
    if state.esc_armed() {
        let msg = truncate_str_to_width("Press Esc again to rewind conversation", w);
        Line::from(Span::styled(msg, theme.warn)).render(row_rect, buf);
        return;
    }

    let spans = if state.overlay.is_some() {
        render_key_hint_spans(
            &[("↑/↓", "navigate"), ("Enter", "confirm"), ("Esc", "close")],
            theme,
            w,
        )
    } else if state.is_busy() {
        render_key_hint_spans(
            &[
                ("Enter", "steer"),
                ("Alt+Enter", "queue"),
                ("Esc", "interrupt"),
                ("Shift+Tab", "mode"),
                ("Ctrl+T", "thinking"),
                ("Ctrl+O", "details"),
            ],
            theme,
            w,
        )
    } else if !state.session.provider_ready {
        render_key_hint_spans(
            &[
                ("/login", "set key"),
                ("/doctor", "repair"),
                ("/settings", "prefs"),
                ("Ctrl+P", "model"),
                ("/help", "commands"),
            ],
            theme,
            w,
        )
    } else if w < 84 {
        render_key_hint_spans(
            &[
                ("Shift+Tab", "mode"),
                ("Ctrl+P", "model"),
                ("Ctrl+O", "details"),
                ("/login", "keys"),
                ("/help", ""),
            ],
            theme,
            w,
        )
    } else {
        render_key_hint_spans(
            &[
                ("Shift+Enter", "newline"),
                ("Shift+Tab", "mode"),
                ("Ctrl+P", "model"),
                ("Ctrl+T", "thinking"),
                ("Ctrl+O", "details"),
                ("Esc×2", "rewind"),
                ("/settings", "prefs"),
            ],
            theme,
            w,
        )
    };
    truncate_line_to_width(&Line::from(spans), row_rect.width).render(row_rect, buf);
}

fn format_duration_tenths(duration_ms: u64) -> String {
    let tenths = duration_ms / 100;
    format!("{}.{}s", tenths / 10, tenths % 10)
}
