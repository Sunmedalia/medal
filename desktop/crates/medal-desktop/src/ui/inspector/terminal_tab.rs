//! Workspace Terminal runner and collapsible Background Jobs inspector tab.

use std::collections::VecDeque;

use gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, div, px,
};

use crate::runtime::protocol::{BgJobView, TerminalOutputChunk, UiCommand};
use crate::theme::MedalTheme;
use crate::ui::inspector::{InspectorEvent, InspectorView, disabled_button};
use crate::ui::primitives::{BadgeTone, ButtonSize, ButtonVariant, TextEditor, chrome};

/// Maximum trailing output lines rendered in the interactive workspace terminal log.
pub const MAX_TERMINAL_RENDER_LINES: usize = 800;

/// Maximum trailing bytes requested per stream when peeking a background job's output.
pub const BG_JOB_PEEK_MAX_BYTES: usize = 16_384;

/// A single display line coalesced from streaming [`TerminalOutputChunk`] entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalRenderLine {
    /// `true` when this line originated from standard error.
    pub is_stderr: bool,
    /// ANSI-stripped UTF-8 line text (without trailing newline).
    pub text: String,
}

/// Local UI state owned by [`InspectorView`] for the Terminal tab.
pub(super) struct TerminalTabState {
    pub(super) command_input: Entity<TextEditor>,
    pub(super) output_scroll: ScrollHandle,
    pub(super) history_cursor: Option<usize>,
    pub(super) history_draft: String,
    pub(super) applying_history_nav: bool,
    pub(super) bg_jobs_expanded: bool,
    pub(super) last_output_chunk_count: usize,
}

impl TerminalTabState {
    pub(super) fn new(cx: &mut Context<InspectorView>) -> Self {
        let command_input = cx.new(|cx| {
            TextEditor::single_line("Run command in workspace...", cx).with_borderless(true)
        });
        Self {
            command_input,
            output_scroll: ScrollHandle::new(),
            history_cursor: None,
            history_draft: String::new(),
            applying_history_nav: false,
            bg_jobs_expanded: true,
            last_output_chunk_count: 0,
        }
    }

    pub(super) fn has_composing_editor(&self, cx: &App) -> bool {
        self.command_input.read(cx).is_composing()
    }

    pub(super) fn reset_history_nav(&mut self) {
        self.history_cursor = None;
        self.history_draft.clear();
    }

    pub(super) fn reset_for_session(&mut self, cx: &mut Context<InspectorView>) {
        self.reset_history_nav();
        self.last_output_chunk_count = 0;
        self.applying_history_nav = true;
        self.command_input.update(cx, TextEditor::clear);
        self.applying_history_nav = false;
    }
}

/// Step backward (`Up`) through `history`, capturing `current_input` into `draft` on first entry.
pub fn navigate_history_prev(
    history: &VecDeque<String>,
    cursor: &mut Option<usize>,
    draft: &mut String,
    current_input: &str,
) -> Option<String> {
    if history.is_empty() {
        *cursor = None;
        return None;
    }
    let next_idx = match *cursor {
        None => {
            draft.clear();
            draft.push_str(current_input);
            history.len() - 1
        }
        Some(idx) => idx.min(history.len() - 1).saturating_sub(1),
    };
    *cursor = Some(next_idx);
    history.get(next_idx).cloned()
}

/// Step forward (`Down`) through `history`, restoring `draft` when moving past the newest entry.
pub fn navigate_history_next(
    history: &VecDeque<String>,
    cursor: &mut Option<usize>,
    draft: &mut String,
) -> Option<String> {
    let idx = (*cursor)?;
    if history.is_empty() {
        *cursor = None;
        return Some(std::mem::take(draft));
    }
    let next_idx = idx.saturating_add(1);
    if next_idx >= history.len() {
        *cursor = None;
        Some(std::mem::take(draft))
    } else {
        *cursor = Some(next_idx);
        history.get(next_idx).cloned()
    }
}

/// Coalesce streaming [`TerminalOutputChunk`] entries into display lines capped to the last
/// `max_lines` lines while keeping stdout and stderr cleanly separated.
pub fn coalesce_terminal_lines(
    chunks: &[TerminalOutputChunk],
    max_lines: usize,
) -> Vec<TerminalRenderLine> {
    if max_lines == 0 || chunks.is_empty() {
        return Vec::new();
    }

    let mut lines: Vec<TerminalRenderLine> = Vec::new();
    let mut line_open = false;

    for chunk in chunks {
        if chunk.text.is_empty() {
            continue;
        }
        let mut remainder = chunk.text.as_str();
        let mut first_in_chunk = true;

        while !remainder.is_empty() {
            let (segment, had_newline, rest) = match remainder.find('\n') {
                Some(nl) => (&remainder[..nl], true, &remainder[nl + 1..]),
                None => (remainder, false, ""),
            };

            let append_to_last = first_in_chunk
                && line_open
                && lines
                    .last()
                    .is_some_and(|last| last.is_stderr == chunk.is_stderr);

            if append_to_last {
                if let Some(last) = lines.last_mut() {
                    last.text.push_str(segment);
                }
            } else {
                lines.push(TerminalRenderLine {
                    is_stderr: chunk.is_stderr,
                    text: segment.to_owned(),
                });
            }

            line_open = !had_newline;
            first_in_chunk = false;
            remainder = rest;
        }
    }

    if lines.len() > max_lines {
        let drop_count = lines.len().saturating_sub(max_lines);
        lines.drain(..drop_count);
    }
    lines
}

/// Format an elapsed millisecond duration compactly (`"42ms"`, `"1.4s"`, `"2m 5s"`).
#[allow(clippy::cast_precision_loss)]
pub fn format_elapsed_ms(elapsed_ms: u64) -> String {
    if elapsed_ms < 1_000 {
        format!("{elapsed_ms}ms")
    } else if elapsed_ms < 60_000 {
        format!("{:.1}s", (elapsed_ms as f64) / 1_000.0)
    } else {
        let total_secs = elapsed_ms / 1_000;
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        format!("{mins}m {secs}s")
    }
}

/// Format the exit status and elapsed duration pill for the most recent terminal command.
pub fn format_terminal_exit_badge(
    exit_code: Option<i32>,
    elapsed_ms: u64,
    cancelled: bool,
) -> (String, BadgeTone) {
    let elapsed = format_elapsed_ms(elapsed_ms);
    if cancelled {
        return (format!("Stopped · {elapsed}"), BadgeTone::Warning);
    }
    match exit_code {
        Some(0) => (format!("exit 0 · {elapsed}"), BadgeTone::Success),
        Some(code) => (format!("exit {code} · {elapsed}"), BadgeTone::Danger),
        None => (format!("exited · {elapsed}"), BadgeTone::Warning),
    }
}

/// Format a background job's status badge label and semantic tone.
pub fn bg_job_status_badge(job: &BgJobView) -> (String, BadgeTone) {
    if job.running {
        return ("Running".to_owned(), BadgeTone::Success);
    }
    if job.status == "exited(0)" {
        return ("Exited".to_owned(), BadgeTone::Neutral);
    }
    if job.status.starts_with("exited(") {
        return (job.status.clone(), BadgeTone::Danger);
    }
    (job.status.clone(), BadgeTone::Neutral)
}

/// Render the Terminal & Background Jobs inspector tab for [`InspectorView`].
pub(super) fn render_terminal_tab(
    view: &InspectorView,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> AnyElement {
    let (
        terminal_running,
        terminal_command,
        terminal_output,
        terminal_last_exit,
        bg_jobs,
        bg_job_output,
    ) = {
        let vm = view.session().read(cx);
        (
            vm.model.terminal_running,
            vm.model.terminal_command.clone(),
            vm.model.terminal_output.clone(),
            vm.model.terminal_last_exit,
            vm.model.bg_jobs.clone(),
            vm.model.bg_job_output.clone(),
        )
    };

    let has_clearable_output = !terminal_output.is_empty() || terminal_last_exit.is_some();

    div()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(render_command_input_row(
            view,
            terminal_running,
            has_clearable_output,
            theme,
            cx,
        ))
        .child(render_terminal_output_pane(
            view,
            terminal_running,
            terminal_command.as_deref(),
            &terminal_output,
            terminal_last_exit,
            theme,
        ))
        .child(chrome::divider(theme))
        .child(render_bg_jobs_section(
            view,
            &bg_jobs,
            bg_job_output.as_ref(),
            theme,
            cx,
        ))
        .into_any_element()
}

fn render_command_input_row(
    view: &InspectorView,
    terminal_running: bool,
    has_clearable_output: bool,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let term = view.terminal_state();
    let input_empty = term.command_input.read(cx).text().trim().is_empty();

    let input_shell = div()
        .id("inspector-terminal-input-shell")
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.0))
        .px(MedalTheme::space_2())
        .py(px(3.0))
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_input)
        .border_1()
        .border_color(theme.border)
        .capture_key_down(cx.listener(InspectorView::on_terminal_capture_key_down))
        .child(
            div()
                .flex_shrink_0()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_sm())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.accent)
                .child("$"),
        )
        .child(div().flex_1().min_w_0().child(term.command_input.clone()));

    let primary_btn: AnyElement = if terminal_running {
        chrome::button(
            "inspector-terminal-stop",
            "Stop",
            ButtonVariant::Danger,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(|_this, _ev, _window, cx| {
            cx.emit(InspectorEvent::SendCommand(UiCommand::StopTerminalCommand));
        }))
        .into_any_element()
    } else if input_empty {
        disabled_button("Run", ButtonSize::Sm, theme).into_any_element()
    } else {
        chrome::button(
            "inspector-terminal-run",
            "Run",
            ButtonVariant::Primary,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.run_terminal_command(cx);
        }))
        .into_any_element()
    };

    let clear_btn: AnyElement = if has_clearable_output {
        chrome::button(
            "inspector-terminal-clear",
            "Clear",
            ButtonVariant::Ghost,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.clear_terminal_output(cx);
        }))
        .into_any_element()
    } else {
        disabled_button("Clear", ButtonSize::Sm, theme).into_any_element()
    };

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(6.0))
        .p(MedalTheme::space_2())
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(input_shell)
        .child(primary_btn)
        .child(clear_btn)
}

fn render_terminal_output_pane(
    view: &InspectorView,
    terminal_running: bool,
    terminal_command: Option<&str>,
    terminal_output: &[TerminalOutputChunk],
    terminal_last_exit: Option<(Option<i32>, u64, bool)>,
    theme: &MedalTheme,
) -> Div {
    let lines = coalesce_terminal_lines(terminal_output, MAX_TERMINAL_RENDER_LINES);

    let mut container = div()
        .flex_1()
        .min_h(px(120.0))
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .p(MedalTheme::space_2())
        .overflow_hidden();

    if terminal_running || terminal_command.is_some() || terminal_last_exit.is_some() {
        container = container.child(render_terminal_status_strip(
            terminal_running,
            terminal_command,
            terminal_last_exit,
            theme,
        ));
    }

    let mut output_surface = div()
        .id("inspector-terminal-output")
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .track_scroll(&view.terminal_state().output_scroll)
        .flex()
        .flex_col()
        .gap(px(1.0))
        .p(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_code)
        .border_1()
        .border_color(theme.border_subtle)
        .font_family(MedalTheme::mono_font())
        .text_size(MedalTheme::text_xs());

    if lines.is_empty() {
        let placeholder = if terminal_running {
            "Running…"
        } else {
            "Output appears here."
        };
        output_surface =
            output_surface.child(div().text_color(theme.text_muted).child(placeholder));
    } else {
        for line in lines {
            let color = if line.is_stderr {
                theme.danger
            } else {
                theme.text_primary
            };
            let display = if line.text.is_empty() {
                " ".to_owned()
            } else {
                line.text
            };
            output_surface = output_surface.child(
                div()
                    .w_full()
                    .min_h(px(16.0))
                    .text_color(color)
                    .child(SharedString::from(display)),
            );
        }
    }

    container.child(output_surface)
}

fn render_terminal_status_strip(
    terminal_running: bool,
    terminal_command: Option<&str>,
    terminal_last_exit: Option<(Option<i32>, u64, bool)>,
    theme: &MedalTheme,
) -> Div {
    let (status_pill_label, status_tone) = if terminal_running {
        ("Running".to_owned(), BadgeTone::Accent)
    } else if let Some((code, elapsed_ms, cancelled)) = terminal_last_exit {
        format_terminal_exit_badge(code, elapsed_ms, cancelled)
    } else {
        ("Idle".to_owned(), BadgeTone::Neutral)
    };

    let cmd_text = terminal_command.map_or_else(String::new, |cmd| format!("$ {cmd}"));

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(6.0))
                .overflow_hidden()
                .child(chrome::status_dot(status_tone, theme))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .font_family(MedalTheme::mono_font())
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.text_secondary)
                        .child(SharedString::from(cmd_text)),
                ),
        )
        .child(chrome::pill(status_pill_label, status_tone, theme))
}

fn render_bg_jobs_section(
    view: &InspectorView,
    bg_jobs: &[BgJobView],
    bg_job_output: Option<&(String, String, String)>,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let expanded = view.terminal_state().bg_jobs_expanded;
    let running_count = bg_jobs.iter().filter(|j| j.running).count();
    let header = render_bg_jobs_header(expanded, running_count, bg_jobs.len(), theme, cx);

    let mut section = div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .child(header);

    if !expanded {
        return section;
    }

    let mut body = div()
        .id("inspector-bg-jobs-body")
        .w_full()
        .max_h(px(260.0))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .px(MedalTheme::space_2())
        .pb(MedalTheme::space_2());

    if bg_jobs.is_empty() {
        body = body.child(
            div()
                .w_full()
                .px(MedalTheme::space_2())
                .py(px(6.0))
                .rounded(MedalTheme::radius_md())
                .bg(theme.bg_elevated)
                .border_1()
                .border_color(theme.border_subtle)
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child("No background jobs."),
        );
    } else {
        for (idx, job) in bg_jobs.iter().enumerate() {
            body = body.child(render_bg_job_row(idx, job, theme, cx));
        }
    }

    if let Some((job_id, stdout, stderr)) = bg_job_output {
        body = body.child(render_bg_job_output_card(job_id, stdout, stderr, theme, cx));
    }

    section = section.child(body);
    section
}

fn render_bg_jobs_header(
    expanded: bool,
    running_count: usize,
    total_count: usize,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let mut toggle_left = div()
        .id("inspector-bg-jobs-toggle")
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.0))
        .cursor_pointer()
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.toggle_bg_jobs_expanded(cx);
        }))
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(if expanded { "▾" } else { "▸" }),
        )
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_muted)
                .child("BACKGROUND JOBS"),
        );

    if running_count > 0 {
        toggle_left = toggle_left.child(chrome::badge(
            running_count.to_string(),
            BadgeTone::Success,
            theme,
        ));
    } else if total_count > 0 {
        toggle_left = toggle_left.child(chrome::badge(
            total_count.to_string(),
            BadgeTone::Neutral,
            theme,
        ));
    }

    let refresh_btn = chrome::icon_button(
        "inspector-bg-jobs-refresh",
        "↻",
        ButtonVariant::Ghost,
        theme,
    )
    .on_click(cx.listener(|_this, _ev, _window, cx| {
        cx.emit(InspectorEvent::SendCommand(UiCommand::RefreshBgJobs));
    }));

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .px(MedalTheme::space_3())
        .py(px(6.0))
        .child(toggle_left)
        .child(refresh_btn)
}

fn render_bg_job_row(
    idx: usize,
    job: &BgJobView,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let (status_label, status_tone) = bg_job_status_badge(job);
    let peek_job_id = job.id.clone();
    let stop_job_id = job.id.clone();

    let peek_btn = chrome::button(
        ("inspector-bg-job-peek", idx),
        "Peek",
        ButtonVariant::Secondary,
        ButtonSize::Sm,
        theme,
    )
    .on_click(cx.listener(move |_this, _ev, _window, cx| {
        cx.emit(InspectorEvent::SendCommand(UiCommand::PeekBgJob {
            job_id: peek_job_id.clone(),
            max_bytes: BG_JOB_PEEK_MAX_BYTES,
        }));
    }));

    let stop_btn: AnyElement = if job.running {
        chrome::button(
            ("inspector-bg-job-stop", idx),
            "Stop",
            ButtonVariant::Danger,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(move |_this, _ev, _window, cx| {
            cx.emit(InspectorEvent::SendCommand(UiCommand::StopBgJob {
                job_id: stop_job_id.clone(),
            }));
        }))
        .into_any_element()
    } else {
        disabled_button("Stop", ButtonSize::Sm, theme).into_any_element()
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .p(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(
                            div()
                                .font_family(MedalTheme::mono_font())
                                .text_size(MedalTheme::text_xs())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text_primary)
                                .child(SharedString::from(job.id.clone())),
                        )
                        .child(chrome::badge(status_label, status_tone, theme))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(theme.text_muted)
                                .child(SharedString::from(format_elapsed_ms(job.elapsed_ms))),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(peek_btn)
                        .child(stop_btn),
                ),
        )
        .child(
            div()
                .w_full()
                .overflow_hidden()
                .whitespace_nowrap()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_secondary)
                .child(SharedString::from(job.command.clone())),
        )
}

fn render_bg_job_output_card(
    job_id: &str,
    stdout: &str,
    stderr: &str,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let close_btn = chrome::icon_button(
        "inspector-bg-job-output-close",
        "×",
        ButtonVariant::Ghost,
        theme,
    )
    .on_click(cx.listener(|this, _ev, _window, cx| {
        this.clear_bg_job_output(cx);
    }));

    let mut content = div()
        .id("inspector-bg-job-output-scroll")
        .w_full()
        .max_h(px(140.0))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .p(MedalTheme::space_2())
        .rounded(MedalTheme::radius_sm())
        .bg(theme.bg_code)
        .font_family(MedalTheme::mono_font())
        .text_size(MedalTheme::text_xs());

    if stdout.is_empty() && stderr.is_empty() {
        content = content.child(div().text_color(theme.text_muted).child("No output yet."));
    } else {
        if !stdout.is_empty() {
            for line in stdout.lines() {
                content = content.child(
                    div()
                        .text_color(theme.text_primary)
                        .child(SharedString::from(line.to_owned())),
                );
            }
        }
        if !stderr.is_empty() {
            for line in stderr.lines() {
                content = content.child(
                    div()
                        .text_color(theme.danger)
                        .child(SharedString::from(line.to_owned())),
                );
            }
        }
    }

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .p(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(
                    div()
                        .font_family(MedalTheme::mono_font())
                        .text_size(MedalTheme::text_xs())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_secondary)
                        .child(SharedString::from(format!("Output · {job_id}"))),
                )
                .child(close_btn),
        )
        .child(content)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    use gpui::TestAppContext;

    use super::*;
    use crate::runtime::protocol::BridgeEvent;
    use crate::state::SessionViewModel;
    use crate::state::types::{InspectorTab, TabId};

    #[test]
    fn coalesces_terminal_chunks_across_newlines_and_streams() {
        let chunks = vec![
            TerminalOutputChunk {
                is_stderr: false,
                text: "hello ".to_owned(),
            },
            TerminalOutputChunk {
                is_stderr: false,
                text: "world\n\nline3\n".to_owned(),
            },
            TerminalOutputChunk {
                is_stderr: true,
                text: "warn: oops\n".to_owned(),
            },
            TerminalOutputChunk {
                is_stderr: false,
                text: "partial".to_owned(),
            },
        ];

        let lines = coalesce_terminal_lines(&chunks, 50);
        assert_eq!(
            lines,
            vec![
                TerminalRenderLine {
                    is_stderr: false,
                    text: "hello world".to_owned(),
                },
                TerminalRenderLine {
                    is_stderr: false,
                    text: String::new(),
                },
                TerminalRenderLine {
                    is_stderr: false,
                    text: "line3".to_owned(),
                },
                TerminalRenderLine {
                    is_stderr: true,
                    text: "warn: oops".to_owned(),
                },
                TerminalRenderLine {
                    is_stderr: false,
                    text: "partial".to_owned(),
                },
            ]
        );

        let capped = coalesce_terminal_lines(&chunks, 2);
        assert_eq!(capped.len(), 2);
        assert_eq!(capped[0].text, "warn: oops");
        assert_eq!(capped[1].text, "partial");
    }

    #[test]
    fn history_navigation_preserves_draft_and_clamps_bounds() {
        let history = VecDeque::from(["git status".to_owned(), "cargo test".to_owned()]);
        let mut cursor = None;
        let mut draft = String::new();

        assert_eq!(
            navigate_history_prev(&history, &mut cursor, &mut draft, "ec").as_deref(),
            Some("cargo test")
        );
        assert_eq!(draft, "ec");
        assert_eq!(
            navigate_history_prev(&history, &mut cursor, &mut draft, "cargo test").as_deref(),
            Some("git status")
        );
        // Clamp at oldest entry.
        assert_eq!(
            navigate_history_prev(&history, &mut cursor, &mut draft, "git status").as_deref(),
            Some("git status")
        );
        assert_eq!(
            navigate_history_next(&history, &mut cursor, &mut draft).as_deref(),
            Some("cargo test")
        );
        // Moving past newest restores draft.
        assert_eq!(
            navigate_history_next(&history, &mut cursor, &mut draft).as_deref(),
            Some("ec")
        );
        assert_eq!(cursor, None);
        assert_eq!(
            navigate_history_next(&history, &mut cursor, &mut draft),
            None
        );
    }

    #[test]
    fn formats_elapsed_exit_and_bg_job_badges() {
        assert_eq!(format_elapsed_ms(42), "42ms");
        assert_eq!(format_elapsed_ms(1_500), "1.5s");
        assert_eq!(format_elapsed_ms(125_000), "2m 5s");

        assert_eq!(
            format_terminal_exit_badge(Some(0), 25, false),
            ("exit 0 · 25ms".to_owned(), BadgeTone::Success)
        );
        assert_eq!(
            format_terminal_exit_badge(Some(1), 1_200, false),
            ("exit 1 · 1.2s".to_owned(), BadgeTone::Danger)
        );
        assert_eq!(
            format_terminal_exit_badge(None, 300, true),
            ("Stopped · 300ms".to_owned(), BadgeTone::Warning)
        );

        let running_job = BgJobView {
            id: "bg_1".to_owned(),
            command: "cargo watch".to_owned(),
            cwd: ".".to_owned(),
            status: "running".to_owned(),
            running: true,
            elapsed_ms: 5_000,
        };
        assert_eq!(
            bg_job_status_badge(&running_job),
            ("Running".to_owned(), BadgeTone::Success)
        );

        let failed_job = BgJobView {
            status: "exited(2)".to_owned(),
            running: false,
            ..running_job
        };
        assert_eq!(
            bg_job_status_badge(&failed_job),
            ("exited(2)".to_owned(), BadgeTone::Danger)
        );
    }

    #[gpui::test]
    fn terminal_tab_runs_commands_navigates_history_and_clears_output(cx: &mut TestAppContext) {
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/ws"), cx));
        let inspector =
            cx.new(|cx| InspectorView::new(session.clone(), InspectorTab::Terminal, cx));

        let emitted: Rc<RefCell<Vec<InspectorEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_clone = Rc::clone(&emitted);
        let _sub = cx.update(|cx| {
            cx.subscribe(&inspector, move |_view, event: &InspectorEvent, _cx| {
                emitted_clone.borrow_mut().push(event.clone());
            })
        });

        cx.update(|cx| {
            // Populate history & output via bridge events.
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::TerminalStarted {
                        command: "echo first".to_owned(),
                    },
                    cx,
                );
                let _ = vm.apply_event(
                    BridgeEvent::TerminalOutput(TerminalOutputChunk {
                        is_stderr: false,
                        text: "first\n".to_owned(),
                    }),
                    cx,
                );
                let _ = vm.apply_event(
                    BridgeEvent::TerminalFinished {
                        exit_code: Some(0),
                        elapsed_ms: 15,
                        cancelled: false,
                    },
                    cx,
                );
                let _ = vm.apply_event(
                    BridgeEvent::TerminalStarted {
                        command: "cargo check".to_owned(),
                    },
                    cx,
                );
                let _ = vm.apply_event(
                    BridgeEvent::TerminalFinished {
                        exit_code: Some(0),
                        elapsed_ms: 90,
                        cancelled: false,
                    },
                    cx,
                );
            });

            // Browse history with Up/Down while preserving draft.
            inspector.update(cx, |view, cx| {
                view.terminal_state()
                    .command_input
                    .update(cx, |ed, cx| ed.set_text("draft", cx));
                assert!(view.browse_terminal_history_prev(cx));
                assert_eq!(
                    view.terminal_state().command_input.read(cx).text(),
                    "cargo check"
                );
                assert!(view.browse_terminal_history_prev(cx));
                assert_eq!(
                    view.terminal_state().command_input.read(cx).text(),
                    "echo first"
                );
                assert!(view.browse_terminal_history_next(cx));
                assert_eq!(
                    view.terminal_state().command_input.read(cx).text(),
                    "cargo check"
                );
                assert!(view.browse_terminal_history_next(cx));
                assert_eq!(view.terminal_state().command_input.read(cx).text(), "draft");

                // Submit command.
                view.terminal_state()
                    .command_input
                    .update(cx, |ed, cx| ed.set_text("  ls -la  ", cx));
                view.run_terminal_command(cx);
                assert_eq!(view.terminal_state().command_input.read(cx).text(), "");

                // Clear terminal output.
                view.clear_terminal_output(cx);
            });

            assert!(session.read(cx).model.terminal_output.is_empty());
            assert!(session.read(cx).model.terminal_last_exit.is_none());
        });

        let events = emitted.borrow();
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            InspectorEvent::SendCommand(UiCommand::RunTerminalCommand { command })
                if command == "ls -la"
        ));
    }

    #[gpui::test]
    fn terminal_key_capture_yields_during_ime_composition(cx: &mut TestAppContext) {
        use gpui::{EntityInputHandler as _, KeyDownEvent, Keystroke};

        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/ws"), cx));
        let (inspector, vcx) = cx.add_window_view(|_window, cx| {
            InspectorView::new(session.clone(), InspectorTab::Terminal, cx)
        });

        vcx.update(|window, cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::TerminalStarted {
                        command: "git status".to_owned(),
                    },
                    cx,
                );
            });
            let cmd_editor = inspector.read(cx).terminal_state().command_input.clone();
            cmd_editor.update(cx, |ed, cx| {
                ed.replace_and_mark_text_in_range(None, "nihao", None, window, cx);
            });

            let up_event = KeyDownEvent {
                keystroke: Keystroke::parse("up").expect("parse up keystroke"),
                is_held: false,
            };
            inspector.update(cx, |view, cx| {
                view.on_terminal_capture_key_down(&up_event, window, cx);
            });
            // IME composing state must prevent history recall from overwriting preedit text.
            assert_eq!(cmd_editor.read(cx).text(), "nihao");

            cmd_editor.update(cx, |ed, cx| ed.unmark_text(window, cx));
            inspector.update(cx, |view, cx| {
                view.on_terminal_capture_key_down(&up_event, window, cx);
            });
            assert_eq!(cmd_editor.read(cx).text(), "git status");
        });
    }
}
