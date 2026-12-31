//! 底部动态视口布局编排器：流式尾部、多工具并发进度、状态条、覆盖层、编辑器与自适应状态栏。

use medal_protocol::{TodoStatus, ToolCallId};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use serde_json::Value;

use crate::composer::ComposerRenderCtx;
use crate::fullscreen::status_bar_view_from_state;
use crate::popup::{
    ActiveOverlay, escape_untrusted_text, render_help_overlay, render_picker_box,
    render_picker_box_with_empty,
};
use crate::state::{TuiState, TurnPhase};
use crate::status_bar::{desired_status_bar_height, render_status_bar};
use crate::transcript::format_shell_command_lines;
use crate::wrap::{compact_model_display, truncate_line_to_width, truncate_str_to_width};

const SPINNER_FRAMES: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const MAX_INLINE_TOOL_PROGRESS_LINES: usize = 3;
const MAX_LIVE_TOOL_PEEK_CMD_LINES: usize = 8;
const MAX_LIVE_TOOL_PEEK_PROGRESS_LINES: usize = 24;

/// 根据当前状态与终端尺寸计算底部动态视口所需总行数。
pub fn desired_viewport_height(state: &TuiState, screen_width: u16, screen_height: u16) -> u16 {
    if screen_height <= 4 {
        return screen_height.max(1);
    }
    let footer_h = footer_height(state);
    let max_body_h = screen_height.saturating_sub(footer_h).max(2);

    let active_h = if let Some(overlay) = &state.overlay {
        overlay.desired_height(screen_width, max_body_h, &state.theme)
    } else {
        let comp_max = (max_body_h / 2).clamp(3, 8);
        let comp_h = state.composer.desired_height(screen_width, comp_max);
        let pop_max = max_body_h.saturating_sub(comp_h);
        let raw_pop = state.autocomplete.desired_height().min(pop_max);
        let pop_h = if raw_pop >= 3 { raw_pop } else { 0 };
        comp_h.saturating_add(pop_h)
    };

    let status_h = u16::from(has_status_strip(state));
    let queue_h = u16::from(!state.follow_up_queue.is_empty());
    let todo_h = u16::from(has_active_todos(state));
    let tail_budget = screen_height
        .saturating_sub(footer_h)
        .saturating_sub(active_h)
        .saturating_sub(status_h)
        .saturating_sub(queue_h)
        .saturating_sub(todo_h)
        .min((screen_height / 3).max(2));
    let tail_count = streaming_tail_line_count(state, screen_width);
    let tail_h = u16::try_from(tail_count)
        .unwrap_or(u16::MAX)
        .min(tail_budget);

    tail_h
        .saturating_add(todo_h)
        .saturating_add(status_h)
        .saturating_add(queue_h)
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

    let footer_h = footer_height(state).min(area.height.saturating_sub(1));
    let mut remaining_h = area.height.saturating_sub(footer_h);
    let mut y = area.y;

    // 至少保留 1 行给活跃输入区或模态浮窗，避免极矮终端被辅助状态条挤占至 0 行
    let status_h = u16::from(remaining_h > 1 && has_status_strip(state));
    let queue_h =
        u16::from(remaining_h > status_h.saturating_add(1) && !state.follow_up_queue.is_empty());
    let todo_h = u16::from(
        remaining_h > status_h.saturating_add(queue_h).saturating_add(1) && has_active_todos(state),
    );

    let max_body_h = screen_height.saturating_sub(footer_h).max(2);
    let (active_h, comp_h, comp_max) = if let Some(overlay) = &state.overlay {
        let cap = remaining_h
            .saturating_sub(status_h)
            .saturating_sub(queue_h)
            .saturating_sub(todo_h)
            .max(1);
        let h = overlay
            .desired_height(area.width, cap, &state.theme)
            .min(cap);
        (h, 0, 0)
    } else {
        let cap = remaining_h
            .saturating_sub(status_h)
            .saturating_sub(queue_h)
            .saturating_sub(todo_h);
        let cmax = (max_body_h / 2).clamp(3, 8).min(cap);
        let ch = state.composer.desired_height(area.width, cmax).min(cap);
        let pop_max = cap.saturating_sub(ch);
        let raw_pop = state.autocomplete.desired_height().min(pop_max);
        let pop_h = if raw_pop >= 3 { raw_pop } else { 0 };
        (ch.saturating_add(pop_h), ch, cmax)
    };

    let tail_h = remaining_h
        .saturating_sub(todo_h)
        .saturating_sub(status_h)
        .saturating_sub(queue_h)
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

    if todo_h > 0 && remaining_h > 0 {
        render_todo_strip(state, Rect::new(area.x, y, area.width, 1), buf);
        y = y.saturating_add(1);
        remaining_h = remaining_h.saturating_sub(1);
    }

    if status_h > 0 && remaining_h > 0 {
        render_status_strip(state, Rect::new(area.x, y, area.width, 1), buf);
        y = y.saturating_add(1);
        remaining_h = remaining_h.saturating_sub(1);
    }

    if queue_h > 0 && remaining_h > 0 {
        render_queue_strip(state, Rect::new(area.x, y, area.width, 1), buf);
        y = y.saturating_add(1);
        remaining_h = remaining_h.saturating_sub(1);
    }

    let mut cursor = None;
    let draw_active_h = active_h.min(remaining_h);
    if draw_active_h > 0 {
        let active_rect = Rect::new(area.x, y, area.width, draw_active_h);
        cursor = render_active_area_with_height(state, active_rect, comp_h, comp_max, None, buf);
        y = y.saturating_add(draw_active_h);
    }

    if footer_h > 0 {
        let footer_rect = Rect::new(area.x, y, area.width, footer_h);
        render_footer(state, footer_rect, buf);
    }

    cursor
}

fn footer_height(state: &TuiState) -> u16 {
    desired_status_bar_height(
        &state.status_bar,
        state.overlay.is_some(),
        state.ctrl_c_armed(),
        state.esc_armed(),
    )
}

pub(crate) fn push_streaming_thinking_lines(state: &TuiState, lines: &mut Vec<Line<'static>>) {
    let theme = &state.theme;
    if !state.turn.thinking_buf.is_empty() {
        let line_count = state.turn.thinking_buf.lines().count().max(1);
        let dur_ms = state
            .turn
            .thinking_started_ms
            .map_or(0, |s| state.elapsed_ms.saturating_sub(s));
        let dur = format_duration_tenths(dur_ms);
        if state.show_live_thinking {
            lines.push(Line::from(Span::styled(
                format!("▾ Thinking ({dur} · {line_count} lines)"),
                theme.thinking,
            )));
            let tail: Vec<&str> = state.turn.thinking_buf.lines().collect();
            let skip = tail.len().saturating_sub(8);
            for raw in tail.into_iter().skip(skip) {
                lines.push(Line::from(vec![
                    Span::styled("  │ ", theme.dim),
                    Span::styled(raw.to_owned(), theme.thinking),
                ]));
            }
        } else {
            lines.push(Line::from(Span::styled(
                format!("▸ Thinking ({dur} · {line_count} lines)"),
                theme.thinking,
            )));
        }
    }
}

pub(crate) fn push_streaming_tool_call_lines(state: &TuiState, lines: &mut Vec<Line<'static>>) {
    let theme = &state.theme;
    let spinner =
        SPINNER_FRAMES[usize::try_from(state.tick_count).unwrap_or(0) % SPINNER_FRAMES.len()];
    for call in &state.turn.streaming_tool_calls {
        let elapsed_ms = state.elapsed_ms.saturating_sub(call.started_ms);
        let dur = format_duration_tenths(elapsed_ms);
        let size_str = format_bytes_compact(call.args_bytes);
        let safe_header = escape_untrusted_text(&call.display_header());
        lines.push(Line::from(vec![
            Span::styled(format!("{spinner} "), theme.info),
            Span::styled(format!("Preparing {safe_header}"), theme.bold),
            Span::styled(format!("  · {size_str} [{dur}]"), theme.tool_meta),
        ]));
    }
}

pub(crate) fn push_streaming_tools_lines(state: &TuiState, lines: &mut Vec<Line<'static>>) {
    let mut ignored = Vec::new();
    push_streaming_tools_lines_with_owners(state, lines, &mut ignored);
}

#[allow(clippy::too_many_lines)]
pub(crate) fn push_streaming_tools_lines_with_owners(
    state: &TuiState,
    lines: &mut Vec<Line<'static>>,
    row_owners: &mut Vec<(Option<ToolCallId>, bool)>,
) {
    let theme = &state.theme;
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
        row_owners.push((None, false));
    }
    for tool in &state.turn.active_tools {
        let elapsed_ms = state.elapsed_ms.saturating_sub(tool.started_ms);
        let dur = format_duration_tenths(elapsed_ms);
        let call_id = ToolCallId::new(tool.call_id.clone()).ok();
        let expanded = state.is_fullscreen()
            && call_id
                .as_ref()
                .is_some_and(|cid| state.fullscreen.expanded_live_tools.contains(cid));

        let mut header_spans = Vec::new();
        if state.is_fullscreen() {
            header_spans.push(Span::styled(if expanded { "▾ " } else { "▸ " }, theme.dim));
        }
        header_spans.push(Span::styled(format!("{spinner} "), theme.tool_running));
        header_spans.push(Span::styled(
            escape_untrusted_text(&tool.header),
            theme.bold,
        ));
        header_spans.push(Span::styled(format!("  [{dur}]"), theme.tool_meta));
        lines.push(Line::from(header_spans));
        row_owners.push((call_id.clone(), true));

        // 单个活跃工具展开时：先展示格式化后的命令（上限 8 行），再展示受控上限的最近进度行（最多 24 行）
        if expanded && let Some(input) = &tool.input {
            let cmd_lines: Vec<String> =
                if matches!(tool.tool_name.as_str(), "shell_exec" | "shell_bg_start") {
                    input
                        .get("command")
                        .and_then(Value::as_str)
                        .map(format_shell_command_lines)
                        .unwrap_or_default()
                } else if tool.tool_name == "spawn_subagent" {
                    input
                        .get("prompt")
                        .or_else(|| input.get("task"))
                        .and_then(Value::as_str)
                        .map(|p| p.lines().map(str::to_owned).collect())
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
            if !cmd_lines.is_empty() {
                if cmd_lines.len() <= MAX_LIVE_TOOL_PEEK_CMD_LINES {
                    for (idx, line) in cmd_lines.iter().enumerate() {
                        let pfx = if idx == 0 { "  │ $ " } else { "  │   " };
                        lines.push(Line::from(vec![
                            Span::styled(pfx, theme.dim),
                            Span::styled(escape_untrusted_text(line), theme.shell_accent),
                        ]));
                        row_owners.push((call_id.clone(), false));
                    }
                } else {
                    let head_n = MAX_LIVE_TOOL_PEEK_CMD_LINES.saturating_sub(2);
                    let omitted = cmd_lines.len().saturating_sub(head_n + 2);
                    for (idx, line) in cmd_lines.iter().take(head_n).enumerate() {
                        let pfx = if idx == 0 { "  │ $ " } else { "  │   " };
                        lines.push(Line::from(vec![
                            Span::styled(pfx, theme.dim),
                            Span::styled(escape_untrusted_text(line), theme.shell_accent),
                        ]));
                        row_owners.push((call_id.clone(), false));
                    }
                    lines.push(Line::from(Span::styled(
                        format!("  │ … +{omitted} more cmd line(s)"),
                        theme.dim,
                    )));
                    row_owners.push((call_id.clone(), false));
                    for line in cmd_lines.iter().skip(cmd_lines.len().saturating_sub(2)) {
                        lines.push(Line::from(vec![
                            Span::styled("  │   ", theme.dim),
                            Span::styled(escape_untrusted_text(line), theme.shell_accent),
                        ]));
                        row_owners.push((call_id.clone(), false));
                    }
                }
            }
        }

        if !tool.progress_lines.is_empty() {
            let max_prog = if expanded {
                MAX_LIVE_TOOL_PEEK_PROGRESS_LINES
            } else {
                MAX_INLINE_TOOL_PROGRESS_LINES
            };
            let shown_skip = tool.progress_lines.len().saturating_sub(max_prog);
            let shown_len = tool.progress_lines.len().saturating_sub(shown_skip);
            if tool.total_progress_lines > shown_len {
                let omitted = tool.total_progress_lines.saturating_sub(shown_len);
                let hint = if state.is_fullscreen() && !expanded {
                    " (click or Alt+E to peek)"
                } else {
                    ""
                };
                lines.push(Line::from(Span::styled(
                    format!("    … +{omitted} earlier line(s){hint}"),
                    theme.dim,
                )));
                row_owners.push((call_id.clone(), false));
            }
            for (idx, prog) in tool.progress_lines.iter().skip(shown_skip).enumerate() {
                let pfx = if idx == 0 { "  ⎿ " } else { "    " };
                lines.push(Line::from(vec![
                    Span::styled(pfx, theme.dim),
                    Span::styled(escape_untrusted_text(prog), theme.dim),
                ]));
                row_owners.push((call_id.clone(), false));
            }
        } else if let Some(prog) = &tool.progress {
            lines.push(Line::from(vec![
                Span::styled("  ⎿ ", theme.dim),
                Span::styled(escape_untrusted_text(prog), theme.dim),
            ]));
            row_owners.push((call_id.clone(), false));
        }
    }
}

fn streaming_tail_line_count(state: &TuiState, width: u16) -> usize {
    let mut meta_lines = Vec::new();
    push_streaming_thinking_lines(state, &mut meta_lines);
    push_streaming_tool_call_lines(state, &mut meta_lines);
    push_streaming_tools_lines(state, &mut meta_lines);
    let md_count =
        state
            .turn
            .markdown
            .active_tail_line_count_with_opts(width, &state.theme, state.md_opts());
    meta_lines.len().saturating_add(md_count)
}

pub(crate) fn build_streaming_tail_lines(state: &TuiState, width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let theme = &state.theme;

    push_streaming_thinking_lines(state, &mut lines);

    let md_tail = state
        .turn
        .markdown
        .active_tail_lines_with_opts(width, theme, state.md_opts());
    lines.extend(md_tail);

    push_streaming_tool_call_lines(state, &mut lines);
    push_streaming_tools_lines(state, &mut lines);

    lines
}

/// 当存在活跃 Turn、压缩、或后台同步活动时返回 `true`。
pub(crate) const fn has_status_strip(state: &TuiState) -> bool {
    state.is_busy() || state.compacting || state.bg_activity.is_some()
}

/// 当会话存在未完成的任务（`Pending` 或 `InProgress`）时返回 `true`。
pub(crate) fn has_active_todos(state: &TuiState) -> bool {
    state
        .todos
        .iter()
        .any(|t| matches!(t.status, TodoStatus::Pending | TodoStatus::InProgress))
}

/// 在状态条上方渲染紧凑的单行实时任务进度条（全部完成后自动隐藏）。
pub(crate) fn render_todo_strip(state: &TuiState, area: Rect, buf: &mut Buffer) {
    let theme = &state.theme;
    let total = state.todos.len();
    let done = state
        .todos
        .iter()
        .filter(|t| t.status == TodoStatus::Completed)
        .count();
    let active = state
        .todos
        .iter()
        .find(|t| t.status == TodoStatus::InProgress)
        .or_else(|| state.todos.iter().find(|t| t.status == TodoStatus::Pending));
    let mut spans = vec![
        Span::styled("  ☑ ", theme.accent),
        Span::styled(format!("Tasks {done}/{total}"), theme.bold),
    ];
    if let Some(item) = active {
        let icon = if item.status == TodoStatus::InProgress {
            "▸"
        } else {
            "○"
        };
        let safe_content = escape_untrusted_text(&item.content);
        let label =
            truncate_str_to_width(&safe_content, usize::from(area.width).saturating_sub(28));
        spans.push(Span::styled(" · ", theme.dim));
        spans.push(Span::styled(format!("{icon} {label}"), theme.normal));
    }
    spans.push(Span::styled("  /todos", theme.dim));
    truncate_line_to_width(&Line::from(spans), area.width).render(area, buf);
}

/// 在输入区上方渲染独立的待发送排队消息条（不挤占主活跃状态行）。
pub(crate) fn render_queue_strip(state: &TuiState, area: Rect, buf: &mut Buffer) {
    if state.follow_up_queue.is_empty() {
        return;
    }
    let theme = &state.theme;
    let count = state.follow_up_queue.len();
    let preview = state
        .follow_up_queue
        .front()
        .map_or("", |s| s.lines().next().unwrap_or(""));
    let safe_preview = escape_untrusted_text(preview);
    let prefix = if count == 1 {
        "  ↳ Queued: ".to_owned()
    } else {
        format!("  ↳ Queued ({count}): ")
    };
    let budget = usize::from(area.width)
        .saturating_sub(crate::wrap::display_width(&prefix))
        .max(8);
    let clipped = truncate_str_to_width(&safe_preview, budget);
    let spans = vec![
        Span::styled(prefix, theme.warn),
        Span::styled(clipped, theme.dim),
    ];
    truncate_line_to_width(&Line::from(spans), area.width).render(area, buf);
}

pub(crate) fn render_status_strip(state: &TuiState, area: Rect, buf: &mut Buffer) {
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
        spans.push(Span::styled(format!("  {spinner} "), theme.info));
        spans.push(Span::styled("Compacting context", theme.bold));
        spans.push(Span::styled(format!("  ({dur} · "), theme.dim));
        spans.push(Span::styled("Esc", theme.key_hint));
        spans.push(Span::styled(" cancel)", theme.dim));
    } else if state.is_busy() {
        if let Some(ref retry_msg) = state.turn.retry_status {
            spans.push(Span::styled(format!("  {spinner} "), theme.warn));
            spans.push(Span::styled(escape_untrusted_text(retry_msg), theme.warn));
            spans.push(Span::styled("  (", theme.dim));
            spans.push(Span::styled("Esc", theme.key_hint));
            spans.push(Span::styled(" interrupt)", theme.dim));
        } else {
            let elapsed_ms = state.elapsed_ms.saturating_sub(state.turn.started_ms);
            let dur = format_duration_tenths(elapsed_ms);
            let (verb, detail) = match state.turn.phase(state.turn_pending) {
                TurnPhase::Connecting | TurnPhase::Idle => ("Waiting for model".to_owned(), dur),
                TurnPhase::Thinking => {
                    let lines = state.turn.thinking_buf.lines().count().max(1);
                    ("Thinking".to_owned(), format!("{dur} · {lines} lines"))
                }
                TurnPhase::Streaming => {
                    let sz = format_bytes_compact(state.turn.text_bytes);
                    ("Streaming".to_owned(), format!("{dur} · {sz}"))
                }
                TurnPhase::PreparingTool => {
                    let total_b: usize = state
                        .turn
                        .streaming_tool_calls
                        .iter()
                        .map(|c| c.args_bytes)
                        .sum();
                    (
                        "Preparing tool".to_owned(),
                        format!("{dur} · {}", format_bytes_compact(total_b)),
                    )
                }
                TurnPhase::RunningTools => {
                    let n = state.turn.active_tools.len();
                    let label = if n <= 1 {
                        "Running tool".to_owned()
                    } else {
                        format!("Running {n} tools")
                    };
                    (label, dur)
                }
            };
            spans.push(Span::styled(format!("  {spinner} "), theme.info));
            spans.push(Span::styled(verb, theme.bold));
            spans.push(Span::styled(format!("  ({detail} · "), theme.dim));
            spans.push(Span::styled("Esc", theme.key_hint));
            spans.push(Span::styled(" interrupt)", theme.dim));
        }
    } else if let Some(ref bg) = state.bg_activity {
        spans.push(Span::styled(format!("  {spinner} "), theme.info));
        spans.push(Span::styled(bg.clone(), theme.dim));
    }

    if state.steer_sent_count > 0 {
        spans.push(Span::styled(
            format!("  · ↳ steer ×{}", state.steer_sent_count),
            theme.accent,
        ));
    }

    truncate_line_to_width(&Line::from(spans), area.width).render(area, buf);
}

pub(crate) fn render_active_area(
    state: &TuiState,
    area: Rect,
    comp_max: u16,
    scroll_below: Option<usize>,
    buf: &mut Buffer,
) -> Option<(u16, u16)> {
    let comp_h = if state.overlay.is_some() {
        0
    } else {
        state
            .composer
            .desired_height(area.width, comp_max.min(area.height))
    };
    render_active_area_with_height(state, area, comp_h, comp_max, scroll_below, buf)
}

pub(crate) fn render_active_area_with_height(
    state: &TuiState,
    area: Rect,
    precomputed_comp_h: u16,
    _comp_max: u16,
    scroll_below: Option<usize>,
    buf: &mut Buffer,
) -> Option<(u16, u16)> {
    let theme = &state.theme;
    if let Some(overlay) = &state.overlay {
        return render_overlay_area(state, overlay, area, buf);
    }

    let comp_h = precomputed_comp_h.min(area.height);
    let raw_pop = state
        .autocomplete
        .desired_height()
        .min(area.height.saturating_sub(comp_h));
    let pop_h = if raw_pop >= 3 { raw_pop } else { 0 };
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
            policy_mode: state.session.policy_mode,
            inline_hint: hint.as_deref(),
            copy_notice: state.active_copy_notice(),
            scroll_below,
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
        ActiveOverlay::Approval(app) => {
            let locked = state.tick_count < app.hotkeys_armed_after_tick;
            app.render_with_lock(area, buf, theme, state.config.read_only, locked)
        }
        ActiveOverlay::UserQuestion(q) => q.render(area, buf, theme),
        ActiveOverlay::ModelPicker(mp) => {
            let hint = if mp.discovered.is_some() {
                " Enter select · Tab all ready · Ctrl+K login · F5 sync "
            } else if mp.has_any_ready() {
                " Enter select · Ctrl+K login · F5 sync · Esc close "
            } else {
                " Enter/Ctrl+K login · F5 sync · Esc close "
            };
            let empty_msg = if mp.picker.filter.trim().is_empty() && !mp.has_any_ready() {
                "No configured models — press Enter or Ctrl+K to /login"
            } else {
                "(no matching configured models)"
            };
            let inner_w = usize::from(area.width).saturating_sub(4);
            let label_budget = inner_w
                .saturating_sub(18)
                .max((inner_w * 58 / 100).max(20))
                .min(inner_w)
                .saturating_sub(4);
            render_picker_box_with_empty(
                &mp.picker,
                area,
                buf,
                theme,
                |m| {
                    let ready = if m.auth_ready { "●" } else { "○" };
                    let meta = format!("{ready} {}  {}k", m.provider_id, m.context_window / 1000);
                    let active = m.model_id == state.session.model_id
                        && m.provider_id == state.session.provider_id;
                    (
                        compact_model_display(&m.model_id, label_budget),
                        meta,
                        active,
                    )
                },
                hint,
                empty_msg,
            )
        }
        ActiveOverlay::SessionPicker(sp) => render_session_picker_overlay(sp, area, buf, theme),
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
        ActiveOverlay::StatusBar(sb) => {
            let view = status_bar_view_from_state(state);
            sb.render(&view, area, buf, theme)
        }
        ActiveOverlay::Doctor(doctor) => doctor.render(area, buf, theme),
        ActiveOverlay::ToolInspector(insp) => insp.render(&state.transcript, area, buf, theme),
        ActiveOverlay::QuickSelect(q) => q.render(area, buf, theme),
        ActiveOverlay::Help { scroll } => {
            render_help_overlay(*scroll, &state.commands, area, buf, theme);
            None
        }
    }
}

fn render_session_picker_overlay(
    sp: &crate::popup::SessionPickerState,
    area: Rect,
    buf: &mut Buffer,
    theme: &crate::theme::ThemePalette,
) -> Option<(u16, u16)> {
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
            let model_display = compact_model_display(&s.model, 24);
            let label = s
                .title
                .clone()
                .unwrap_or_else(|| format!("{short} ({model_display})"));
            let meta = format!("{short} · {model_display} · {} entries", s.entry_count);
            (label, meta, s.is_current)
        },
        &hint,
    )
}

fn render_footer(state: &TuiState, area: Rect, buf: &mut Buffer) {
    let view = status_bar_view_from_state(state);
    render_status_bar(&state.status_bar, &view, area, buf, &state.theme);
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
    use crate::state::{ActiveToolState, TuiConfig, TuiSessionInfo};
    use crate::status_bar::StatusBarConfig;
    use medal_core::ThinkingMode;
    use medal_protocol::WireProtocol;
    use medal_protocol::{PolicyMode, SessionId, TokenUsage};

    #[test]
    fn inline_short_viewport_guards_pop_h_and_fullscreen_expands_live_tools() {
        let cfg = TuiConfig {
            version: "0.0.3".to_owned(),
            workspace_name: "medal".to_owned(),
            workspace_path: "/tmp/medal".to_owned(),
            sandbox_enabled: true,
            read_only: false,
            use_color: true,
            initial_fullscreen: true,
            mouse_scroll: true,
            markdown_line_numbers: true,
            status_bar: StatusBarConfig::default(),
            memory_count: 0,
            builtin_command_count: 32,
            custom_command_count: 0,
            skill_count: 0,
        };
        let session = TuiSessionInfo {
            session_id: SessionId::new(),
            model_id: "claude-sonnet-5-6".to_owned(),
            provider_id: "anthropic".to_owned(),
            provider_ready: true,
            api_key_status: "auth.json".to_owned(),
            protocol: WireProtocol::AnthropicMessages,
            thinking: ThinkingMode::Disabled,
            effort: None,
            policy_mode: PolicyMode::Standard,
            context_utilization_percent: 0,
            context_estimated_tokens: 0,
            context_window: 200_000,
            cumulative_usage: TokenUsage::default(),
            estimated_cost_usd: None,
            pricing: None,
            git_branch: None,
        };
        let mut st = TuiState::new(cfg, session, Vec::new(), Vec::new(), 80);
        st.handle_key(
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char('/'),
                crossterm::event::KeyModifiers::NONE,
            ),
            80,
            7,
        );
        let h = desired_viewport_height(&st, 80, 7);
        assert!(h <= 7);

        let area = Rect::new(0, 0, 40, 4);
        let mut buf = Buffer::empty(area);
        let cur = render_inline_viewport(&st, area, 7, &mut buf);
        assert!(cur.is_some());

        st.turn.active_tools.push(ActiveToolState {
            call_id: "c1".to_owned(),
            tool_name: "shell_exec".to_owned(),
            header: "Bash(seq 1 5)".to_owned(),
            input: Some(serde_json::json!({"command": "seq 1 5 && echo done"})),
            started_tick: 0,
            started_ms: 0,
            progress: None,
            progress_lines: (1..=5).map(|i| format!("l{i}")).collect(),
            total_progress_lines: 5,
        });
        let cid = ToolCallId::new("c1").unwrap();
        st.fullscreen.expanded_live_tools.clear();
        let mut compact = Vec::new();
        push_streaming_tools_lines(&st, &mut compact);
        assert!(!compact.iter().any(|l| {
            let s: String = l.spans.iter().map(|sp| sp.content.as_ref()).collect();
            s.contains("l1")
        }));

        st.fullscreen.expanded_live_tools.insert(cid);
        let mut expanded = Vec::new();
        push_streaming_tools_lines(&st, &mut expanded);
        let text: Vec<String> = expanded
            .iter()
            .map(|l| l.spans.iter().map(|sp| sp.content.as_ref()).collect())
            .collect();
        assert!(text.iter().any(|l| l.contains("$ seq 1 5 &&")), "{text:?}");
        assert!(text.iter().any(|l| l.contains("echo done")), "{text:?}");
        assert!(text.iter().any(|l| l.contains("l1")), "{text:?}");
        assert!(text.iter().any(|l| l.contains("l5")), "{text:?}");
    }

    #[test]
    fn queue_strip_renders_and_short_viewport_always_preserves_composer() {
        let cfg = TuiConfig {
            version: "0.0.4".to_owned(),
            workspace_name: "medal".to_owned(),
            workspace_path: "/tmp/medal".to_owned(),
            sandbox_enabled: true,
            read_only: false,
            use_color: true,
            initial_fullscreen: false,
            mouse_scroll: true,
            markdown_line_numbers: true,
            status_bar: StatusBarConfig::default(),
            memory_count: 0,
            builtin_command_count: 32,
            custom_command_count: 0,
            skill_count: 0,
        };
        let session = TuiSessionInfo {
            session_id: SessionId::new(),
            model_id: "claude-sonnet-5-6".to_owned(),
            provider_id: "anthropic".to_owned(),
            provider_ready: true,
            api_key_status: "auth.json".to_owned(),
            protocol: WireProtocol::AnthropicMessages,
            thinking: ThinkingMode::Disabled,
            effort: None,
            policy_mode: PolicyMode::Standard,
            context_utilization_percent: 20,
            context_estimated_tokens: 40_000,
            context_window: 200_000,
            cumulative_usage: TokenUsage::default(),
            estimated_cost_usd: None,
            pricing: None,
            git_branch: None,
        };
        let mut st = TuiState::new(cfg, session, Vec::new(), Vec::new(), 80);
        st.turn_pending = true;
        st.todos.push(medal_protocol::TodoItem {
            id: "1".to_owned(),
            content: "Audit layout".to_owned(),
            status: TodoStatus::InProgress,
        });
        st.follow_up_queue
            .push_back("next \x1b[31mtask\x1b[0m\nsecond line".to_owned());
        st.follow_up_queue.push_back("another task".to_owned());

        let q_area = Rect::new(0, 0, 50, 1);
        let mut q_buf = Buffer::empty(q_area);
        render_queue_strip(&st, q_area, &mut q_buf);
        let q_row: String = (0..50)
            .map(|x| q_buf.cell((x, 0)).unwrap().symbol())
            .collect();
        assert!(q_row.contains("Queued (2):"), "{q_row}");
        assert!(!q_row.contains('\x1b'), "{q_row:?}");

        // Even at height 4 with footer + todo + status + queue all active, composer still renders and gets cursor
        let tiny_area = Rect::new(0, 0, 48, 4);
        let mut tiny_buf = Buffer::empty(tiny_area);
        let cur = render_inline_viewport(&st, tiny_area, 4, &mut tiny_buf);
        assert!(
            cur.is_some(),
            "composer must not be starved on short viewport"
        );

        // Even at height 2 with TwoLine status bar (footer_h = 2), composer keeps 1 row and cursor
        st.status_bar.layout = crate::status_bar::StatusBarLayout::TwoLine;
        let ultra_tiny = Rect::new(0, 0, 48, 2);
        let mut ultra_buf = Buffer::empty(ultra_tiny);
        let cur2 = render_inline_viewport(&st, ultra_tiny, 2, &mut ultra_buf);
        assert!(
            cur2.is_some(),
            "composer must not be starved when area.height <= footer_h"
        );
    }
}
