//! Interactive PTY and collapsible Background Jobs inspector tab.

use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    Window, div, px,
};

use crate::runtime::protocol::{BgJobView, UiCommand};
use crate::runtime::pty::{DEFAULT_PTY_COLS, DEFAULT_PTY_ROWS, Shell};
use crate::state::types::InspectorTab;
use crate::theme::MedalTheme;
use crate::ui::inspector::{
    InspectorEvent, InspectorView, disabled_icon_label_button, icon_label_button,
};
use crate::ui::primitives::{BadgeTone, ButtonSize, ButtonVariant, IconName, chrome, icons};

/// Maximum trailing bytes requested per stream when peeking a background job's output.
pub const BG_JOB_PEEK_MAX_BYTES: usize = 16_384;

#[derive(Default)]
pub(super) struct TerminalTabState {
    pub(super) shell: Option<Entity<super::pty::Terminal>>,
    pub(super) shell_error: Option<String>,
    pub(super) bg_jobs_expanded: bool,
    spawn_task: Option<gpui::Task<()>>,
    spawn_root: Option<PathBuf>,
    spawn_generation: u64,
}

impl TerminalTabState {
    pub(super) fn has_composing_editor(&self, cx: &App) -> bool {
        self.shell
            .as_ref()
            .is_some_and(|t| t.read(cx).is_composing())
    }

    pub(super) fn is_focused(&self, window: &Window, cx: &App) -> bool {
        self.shell
            .as_ref()
            .is_some_and(|t| t.read(cx).is_focused(window))
    }

    pub(super) fn set_visible(&self, visible: bool, cx: &App) {
        if let Some(shell) = &self.shell {
            shell.read(cx).set_visible(visible);
        }
    }

    #[allow(dead_code)]
    pub(super) fn title(&self, cx: &App) -> Option<String> {
        self.shell
            .as_ref()
            .and_then(|t| t.read(cx).title().map(str::to_owned))
    }

    #[allow(dead_code)]
    pub(super) fn clear(&mut self, cx: &mut Context<InspectorView>) {
        if let Some(shell) = &self.shell {
            shell.update(cx, super::pty::Terminal::clear);
        }
    }

    pub(super) fn close(&mut self, cx: &mut Context<InspectorView>) {
        self.spawn_generation = self.spawn_generation.wrapping_add(1);
        self.spawn_task = None;
        self.spawn_root = None;
        if let Some(shell) = self.shell.take() {
            shell.update(cx, |term, _cx| term.shutdown());
        }
        self.shell_error = None;
    }

    pub(super) fn restart(
        &mut self,
        root: PathBuf,
        window: &mut Window,
        cx: &mut Context<InspectorView>,
    ) {
        self.close(cx);
        self.start_shell_async(root, window, cx);
        cx.notify();
    }

    fn start_shell_async(
        &mut self,
        root: PathBuf,
        window: &mut Window,
        cx: &mut Context<InspectorView>,
    ) {
        self.spawn_generation = self.spawn_generation.wrapping_add(1);
        let spawn_gen = self.spawn_generation;
        self.spawn_root = Some(root.clone());
        self.shell_error = None;

        let rx = Shell::start_async(root, DEFAULT_PTY_ROWS, DEFAULT_PTY_COLS);
        let owner = cx.weak_entity();
        self.spawn_task = Some(cx.spawn_in(window, async move |weak, cx| {
            let result = match rx.recv().await {
                Ok(res) => res,
                Err(_) => Err("shell startup cancelled".to_owned()),
            };
            let _ = weak.update_in(cx, |this, window, cx| {
                let is_terminal_visible =
                    this.is_drawer_visible() && this.active_tab() == InspectorTab::Terminal;
                let state = &mut this.terminal_state;
                if state.spawn_generation != spawn_gen {
                    if let Ok((mut shell, _)) = result {
                        shell.reap();
                    }
                    return;
                }
                state.spawn_task = None;
                match result {
                    Ok((shell, output)) => {
                        let terminal =
                            cx.new(|cx| super::pty::Terminal::new(shell, output, owner, cx));
                        if is_terminal_visible {
                            terminal.read(cx).focus(window);
                        } else {
                            terminal.read(cx).set_visible(false);
                        }
                        state.shell = Some(terminal);
                    }
                    Err(err) => {
                        state.shell_error = Some(err);
                    }
                }
                cx.notify();
            });
        }));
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

fn format_workspace_short_name(root: &Path) -> String {
    root.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
        .map_or_else(|| root.display().to_string(), str::to_owned)
}

fn format_bg_job_copy_payload(stdout: &str, stderr: &str) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (false, true) => stdout.to_owned(),
        (true, false) => stderr.to_owned(),
        (false, false) => format!("{stdout}\n--- stderr ---\n{stderr}"),
        (true, true) => String::new(),
    }
}

/// Render the Terminal & Background Jobs inspector tab for [`InspectorView`].
pub(super) fn render_terminal_tab(
    view: &mut InspectorView,
    theme: &MedalTheme,
    window: &mut Window,
    cx: &mut Context<InspectorView>,
) -> AnyElement {
    let drawer_visible = view.is_drawer_visible();
    let root = view.session().read(cx).model.workspace_root.clone();
    let state = &mut view.terminal_state;

    // Kick off non-blocking shell startup off the UI thread whenever no shell is active or the
    // workspace root changed while a prior startup was still pending.
    if state.shell.is_none()
        && state.shell_error.is_none()
        && (state.spawn_task.is_none() || state.spawn_root.as_deref() != Some(root.as_path()))
    {
        state.start_shell_async(root.clone(), window, cx);
    }
    if let Some(shell) = &state.shell {
        shell.read(cx).set_visible(drawer_visible);
    }

    let terminal = state.shell.clone();
    let is_starting =
        terminal.is_none() && state.shell_error.is_none() && state.spawn_task.is_some();
    let error = state.shell_error.clone();
    let (exited, osc_title, scroll_offset) = terminal.as_ref().map_or((false, None, 0), |t| {
        let term = t.read(cx);
        (
            term.exited,
            term.title().map(str::to_owned),
            term.scroll_offset(),
        )
    });
    let show_new_shell = error.is_some() || exited;
    let is_running = terminal.is_some() && !exited && error.is_none();

    let header_bar = render_terminal_header(
        &root,
        osc_title.as_deref(),
        scroll_offset,
        is_running,
        show_new_shell,
        theme,
        cx,
    );

    let mut surface = div()
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_hidden()
        .children(terminal);

    if is_starting {
        surface = surface.child(
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child("Starting local shell…"),
        );
    }
    if let Some(err) = error {
        surface = surface.child(
            div()
                .p(px(12.0))
                .text_size(MedalTheme::text_xs())
                .text_color(theme.danger)
                .child(err),
        );
    }

    let mut panel = div()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(header_bar)
        .child(surface);

    // Borrow `bg_jobs` and `bg_job_output` directly from `SessionModel` without cloning per frame.
    let model = &view.session().read(cx).model;
    if !model.bg_jobs.is_empty() || model.bg_job_output.is_some() {
        panel = panel.child(render_bg_jobs_section(
            view,
            &model.bg_jobs,
            model.bg_job_output.as_ref(),
            theme,
            cx,
        ));
    }
    panel.into_any_element()
}

fn render_terminal_header(
    root: &Path,
    osc_title: Option<&str>,
    scroll_offset: usize,
    is_running: bool,
    show_new_shell: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let cwd_name = format_workspace_short_name(root);
    let mut left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.0))
        .overflow_hidden()
        .child(icons::icon_xs(IconName::Terminal, theme.text_muted));

    if let Some(title) = osc_title {
        left = left
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .font_family(MedalTheme::mono_font())
                    .text_size(MedalTheme::text_xs())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_primary)
                    .child(SharedString::from(title.to_owned())),
            )
            .child(chrome::badge(cwd_name, BadgeTone::Neutral, theme));
    } else {
        left = left
            .child(chrome::badge(cwd_name, BadgeTone::Neutral, theme))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .child("Local host shell · unsandboxed"),
            );
    }

    let actions =
        render_terminal_header_actions(root, scroll_offset, is_running, show_new_shell, theme, cx);

    div()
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
        .child(left)
        .child(actions)
}

fn render_scroll_offset_controls(
    scroll_offset: usize,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(3.0))
                .px(px(6.0))
                .py(px(2.0))
                .rounded(MedalTheme::radius_sm())
                .bg(theme.accent_subtle)
                .border_1()
                .border_color(theme.accent_border)
                .text_color(theme.accent)
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::MEDIUM)
                .whitespace_nowrap()
                .child(icons::icon_xs(IconName::ArrowUp, theme.accent))
                .child(SharedString::from(scroll_offset.to_string())),
        )
        .child(
            icon_label_button(
                "shell-scroll-bottom",
                IconName::ArrowDown,
                "Bottom",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(|this, _, window, cx| {
                if let Some(shell) = this.terminal_state.shell.clone() {
                    shell.update(cx, super::pty::Terminal::scroll_to_bottom);
                    shell.read(cx).focus(window);
                }
            })),
        )
}

fn render_terminal_header_actions(
    root: &Path,
    scroll_offset: usize,
    is_running: bool,
    show_new_shell: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let mut actions = div().flex_shrink_0().flex().items_center().gap(px(4.0));

    if scroll_offset > 0 {
        actions = actions.child(render_scroll_offset_controls(scroll_offset, theme, cx));
    }

    if is_running {
        let root_for_restart = root.to_path_buf();
        actions = actions
            .child(
                icon_label_button(
                    "shell-clear",
                    IconName::Trash2,
                    "Clear",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    theme,
                )
                .on_click(cx.listener(|this, _, window, cx| {
                    if let Some(shell) = this.terminal_state.shell.clone() {
                        shell.update(cx, super::pty::Terminal::clear);
                        shell.read(cx).focus(window);
                    }
                })),
            )
            .child(
                icon_label_button(
                    "shell-restart",
                    IconName::RotateCcw,
                    "Restart",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    theme,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.terminal_state
                        .restart(root_for_restart.clone(), window, cx);
                })),
            )
            .child(
                icon_label_button(
                    "shell-kill",
                    IconName::Square,
                    "Kill",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    theme,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(shell) = this.terminal_state.shell.clone() {
                        shell.update(cx, super::pty::Terminal::kill);
                    }
                    cx.notify();
                })),
            );
    } else if show_new_shell {
        let root_for_new = root.to_path_buf();
        actions = actions.child(
            icon_label_button(
                "shell-new",
                IconName::Play,
                "New shell",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.terminal_state
                    .restart(root_for_new.clone(), window, cx);
            })),
        );
    }

    actions
}

fn render_bg_jobs_section(
    view: &InspectorView,
    bg_jobs: &[BgJobView],
    bg_job_output: Option<&(String, String, String)>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let expanded = view.terminal_state().bg_jobs_expanded;
    let running_count = bg_jobs.iter().filter(|j| j.running).count();
    let header = render_bg_jobs_header(expanded, running_count, bg_jobs.len(), theme, cx);

    let mut section = div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .border_t_1()
        .border_color(theme.border_subtle)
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
    cx: &Context<InspectorView>,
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
        .child(icons::icon_xs(
            if expanded {
                IconName::ChevronDown
            } else {
                IconName::ChevronRight
            },
            theme.text_muted,
        ))
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_muted)
                .child("BACKGROUND JOBS"),
        );

    if running_count > 0 {
        toggle_left = toggle_left.child(chrome::badge(
            format!("{running_count} running"),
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

    let refresh_btn = chrome::svg_icon_button(
        "inspector-bg-jobs-refresh",
        IconName::RefreshCw,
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

fn render_bg_job_meta(job: &BgJobView, theme: &MedalTheme) -> Div {
    let (status_label, status_tone) = bg_job_status_badge(job);
    let mut meta = div()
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
        );

    let cwd_trimmed = job.cwd.trim();
    if !cwd_trimmed.is_empty() && cwd_trimmed != "." {
        meta = meta.child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .font_family(MedalTheme::mono_font())
                .text_size(px(10.5))
                .text_color(theme.text_muted)
                .child(SharedString::from(cwd_trimmed.to_owned())),
        );
    }
    meta
}

fn render_bg_job_row(
    idx: usize,
    job: &BgJobView,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let peek_job_id = job.id.clone();
    let stop_job_id = job.id.clone();

    let peek_btn = icon_label_button(
        ("inspector-bg-job-peek", idx),
        IconName::Eye,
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
        icon_label_button(
            ("inspector-bg-job-stop", idx),
            IconName::Square,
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
        disabled_icon_label_button(IconName::Square, "Stop", ButtonSize::Sm, theme)
            .into_any_element()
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
                .child(render_bg_job_meta(job, theme))
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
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

fn render_bg_job_output_body(
    stdout: &str,
    stderr: &str,
    theme: &MedalTheme,
) -> gpui::Stateful<Div> {
    let has_output = !stdout.is_empty() || !stderr.is_empty();
    let mut content = div()
        .id("inspector-bg-job-output-scroll")
        .w_full()
        .max_h(px(140.0))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .p(MedalTheme::space_2())
        .rounded(MedalTheme::radius_sm())
        .bg(theme.bg_code)
        .font_family(MedalTheme::mono_font())
        .text_size(MedalTheme::text_xs());

    if has_output {
        if !stdout.is_empty() {
            content = content.child(
                div()
                    .w_full()
                    .text_color(theme.text_primary)
                    .child(SharedString::from(stdout.trim_end_matches('\n').to_owned())),
            );
        }
        if !stderr.is_empty() {
            content = content.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.danger)
                            .child("STDERR"),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_color(theme.danger)
                            .child(SharedString::from(stderr.trim_end_matches('\n').to_owned())),
                    ),
            );
        }
    } else {
        content = content.child(div().text_color(theme.text_muted).child("No output yet."));
    }
    content
}

fn render_bg_job_output_card(
    job_id: &str,
    stdout: &str,
    stderr: &str,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let has_output = !stdout.is_empty() || !stderr.is_empty();
    let close_btn = chrome::svg_icon_button(
        "inspector-bg-job-output-close",
        IconName::X,
        ButtonVariant::Ghost,
        theme,
    )
    .on_click(cx.listener(|this, _ev, _window, cx| {
        this.clear_bg_job_output(cx);
    }));

    let mut header_actions = div().flex().items_center().gap(px(4.0));
    if has_output {
        let copy_payload = format_bg_job_copy_payload(stdout, stderr);
        header_actions = header_actions.child(chrome::copy_button_with_feedback(
            "inspector-bg-job-output-copy",
            "Copy",
            copy_payload,
            theme,
            cx,
        ));
    }
    header_actions = header_actions.child(close_btn);

    let content = render_bg_job_output_body(stdout, stderr, theme);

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
                .child(header_actions),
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

    #[test]
    fn formats_bg_job_copy_payload_cleanly() {
        assert_eq!(format_bg_job_copy_payload("ok\n", ""), "ok\n");
        assert_eq!(format_bg_job_copy_payload("", "err\n"), "err\n");
        assert_eq!(
            format_bg_job_copy_payload("out", "err"),
            "out\n--- stderr ---\nerr"
        );
        assert_eq!(format_bg_job_copy_payload("", ""), "");
    }
}
