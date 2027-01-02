//! Interactive PTY and collapsible Background Jobs inspector tab.

use gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    div, px,
};

use crate::runtime::protocol::{BgJobView, UiCommand};
use crate::theme::MedalTheme;
use crate::ui::inspector::{InspectorEvent, InspectorView, disabled_button};
use crate::ui::primitives::{BadgeTone, ButtonSize, ButtonVariant, chrome};

/// Maximum trailing bytes requested per stream when peeking a background job's output.
pub const BG_JOB_PEEK_MAX_BYTES: usize = 16_384;

#[derive(Default)]
pub(super) struct TerminalTabState {
    pub(super) shell: Option<Entity<super::pty::Terminal>>,
    pub(super) shell_error: Option<String>,
    pub(super) bg_jobs_expanded: bool,
}
impl TerminalTabState {
    pub(super) fn has_composing_editor(&self, cx: &App) -> bool {
        self.shell
            .as_ref()
            .is_some_and(|t| t.read(cx).is_composing())
    }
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
    view: &mut InspectorView,
    theme: &MedalTheme,
    window: &mut gpui::Window,
    cx: &mut Context<InspectorView>,
) -> AnyElement {
    let root = view.session().read(cx).model.workspace_root.clone();
    let state = &mut view.terminal_state;

    if state.shell.is_none() && state.shell_error.is_none() {
        let owner = cx.weak_entity();
        match crate::runtime::pty::Shell::start(&root) {
            Ok((shell, output)) => {
                let terminal = cx.new(|cx| super::pty::Terminal::new(shell, output, owner, cx));
                terminal.read(cx).focus(window);
                state.shell = Some(terminal);
            }
            Err(e) => state.shell_error = Some(e),
        }
    }
    let restart =
        state.shell_error.is_some() || state.shell.as_ref().is_some_and(|t| t.read(cx).exited);
    let mut panel = div().size_full().flex().flex_col().overflow_hidden();
    let mut header_bar = div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(MedalTheme::space_2())
        .px(MedalTheme::space_3())
        .py(px(4.0))
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child("Local host shell · runs outside Medal OS sandbox"),
        );
    if restart {
        header_bar = header_bar.child(
            chrome::button(
                "shell-new",
                "New shell",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.close_terminal(cx);
                cx.notify();
            })),
        );
    }
    panel = panel.child(header_bar);
    let terminal = state.shell.clone();
    let error = state.shell_error.clone();
    let model = &view.session().read(cx).model;
    let (jobs, output) = (model.bg_jobs.clone(), model.bg_job_output.clone());
    panel = panel.child(
        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .children(terminal)
            .children(error.map(|e| div().p(px(12.)).text_color(theme.danger).child(e))),
    );
    if !jobs.is_empty() || output.is_some() {
        panel = panel.child(render_bg_jobs_section(
            view,
            &jobs,
            output.as_ref(),
            theme,
            cx,
        ));
    }
    panel.into_any_element()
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
    use super::*;
    #[test]
    fn formats_elapsed_and_bg_job_badges() {
        assert_eq!(format_elapsed_ms(1500), "1.5s");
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
}
