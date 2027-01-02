//! Right-hand collapsible workspace inspector.

pub mod changes_tab;
pub mod context_tab;
pub mod git_tab;
mod pty;
pub mod terminal_tab;

use std::fmt;

use gpui::{
    App, BoxShadow, ClipboardItem, Context, Div, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, hsla, point, px,
};

use crate::runtime::protocol::{GhAvailability, UiCommand};
use crate::state::SessionViewModel;
use crate::state::types::{ConfirmAction, InspectorTab};
use crate::theme::{MedalTheme, metrics};

use crate::ui::inspector::git_tab::{
    GitDiffSelection, GitReviewScopeChoice, GitSubSection, GitTabState, PrFormMode,
};
use crate::ui::inspector::terminal_tab::TerminalTabState;
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, TextEditor, TextEditorEvent, chrome,
};

/// Events emitted by [`InspectorView`] for the root workbench shell to handle or dispatch.
#[derive(Debug, Clone)]
pub enum InspectorEvent {
    /// Forward a [`UiCommand`] to the active session's background bridge actor.
    SendCommand(UiCommand),
    /// Open the confirmation modal for a destructive or file-mutating action.
    RequestConfirm(ConfirmAction),
    /// Notify the shell that the user switched the active inspector drawer tab.
    TabChanged(InspectorTab),
    /// Notify the shell that the user dismissed the inspector drawer via its close button.
    Close,
    /// Toggle between split and full workspace width.
    Expand(bool),
}

/// Right-hand collapsible workspace inspector.
pub struct InspectorView {
    session: Entity<SessionViewModel>,
    active_tab: InspectorTab,
    width: f32,
    expanded: bool,

    confirming_forget_restore: bool,
    git_state: GitTabState,
    terminal_state: TerminalTabState,
    session_subscription: Subscription,
    _editor_subscriptions: Vec<Subscription>,
}

impl fmt::Debug for InspectorView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InspectorView")
            .field("active_tab", &self.active_tab)
            .field("width", &self.width)
            .field("confirming_forget_restore", &self.confirming_forget_restore)
            .field("git_sub_section", &self.git_state.sub_section)
            .field("git_review_scope", &self.git_state.review_scope)
            .field("bg_jobs_expanded", &self.terminal_state.bg_jobs_expanded)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<InspectorEvent> for InspectorView {}

impl InspectorView {
    /// Construct a new [`InspectorView`] bound to `session` and initialized to `active_tab`.
    pub fn new(
        session: Entity<SessionViewModel>,
        active_tab: InspectorTab,
        cx: &mut Context<Self>,
    ) -> Self {
        let git_state = GitTabState::new(cx);
        let terminal_state = TerminalTabState::default();

        let session_subscription = Self::observe_session(&session, cx);

        let branch_sub = cx.subscribe(
            &git_state.branch_input,
            |this, input, event, cx| match event {
                TextEditorEvent::Change(_) => cx.notify(),
                TextEditorEvent::Submit => {
                    let name = input.read(cx).text().trim().to_owned();
                    let create = this
                        .session
                        .read(cx)
                        .model
                        .git_overview
                        .as_ref()
                        .is_some_and(|ov| !ov.branches.contains(&name));
                    this.switch_branch(name, create, cx);
                }
                _ => {}
            },
        );

        let pr_title_sub =
            cx.subscribe(
                &git_state.pr_title_input,
                |this, _editor, event, cx| match event {
                    TextEditorEvent::Submit => this.submit_create_pr(cx),
                    TextEditorEvent::Change(_) => cx.notify(),
                    _ => {}
                },
            );

        let pr_base_sub = cx.subscribe(&git_state.pr_base_input, |this, _editor, event, cx| {
            if matches!(event, TextEditorEvent::Submit) {
                this.submit_create_pr(cx);
            }
        });

        let pr_body_sub = cx.subscribe(&git_state.pr_body_input, |_this, editor, event, cx| {
            if matches!(event, TextEditorEvent::Submit) {
                editor.update(cx, |ed, cx| ed.insert_text("\n", cx));
            }
        });

        let review_base_sub =
            cx.subscribe(&git_state.review_base_input, |this, _editor, event, cx| {
                if matches!(event, TextEditorEvent::Submit) {
                    this.trigger_code_review(cx);
                }
            });

        Self {
            session,
            active_tab,
            width: metrics::INSPECTOR_DEFAULT_WIDTH,
            expanded: false,

            confirming_forget_restore: false,
            git_state,
            terminal_state,
            session_subscription,
            _editor_subscriptions: vec![
                branch_sub,
                pr_title_sub,
                pr_base_sub,
                pr_body_sub,
                review_base_sub,
            ],
        }
    }

    fn observe_session(session: &Entity<SessionViewModel>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(session, |this, session, cx| {
            let (
                has_pending_restore,
                pr_result_outcome,
                is_busy,
                bridge_closed,
                branch_pending,
                branch_error_is_none,
                error_seq,
            ) = {
                let model = &session.read(cx).model;
                (
                    model.changes.has_pending_restore,
                    model.last_pr_result.as_ref().map(Result::is_ok),
                    model.is_busy,
                    model.bridge_closed,
                    model.branch_pending,
                    model.branch_error.is_none(),
                    model.error_seq,
                )
            };

            if this.git_state.review_submitting
                && (is_busy
                    || bridge_closed
                    || branch_pending
                    || error_seq != this.git_state.review_error_seq)
            {
                this.git_state.review_submitting = false;
            }
            if this.git_state.switch_requested && !branch_pending {
                this.git_state.switch_requested = false;
                if branch_error_is_none {
                    this.git_state.selected_diff = None;
                    this.git_state.branch_input.update(cx, TextEditor::clear);
                }
            }

            if !has_pending_restore {
                this.confirming_forget_restore = false;
            }

            if this.git_state.pr_form_mode == PrFormMode::Submitting {
                if let Some(succeeded) = pr_result_outcome {
                    if succeeded {
                        this.git_state.close_and_clear_pr_form(cx);
                    } else {
                        this.git_state.pr_form_mode = PrFormMode::Open;
                    }
                } else if bridge_closed
                    || branch_pending
                    || error_seq != this.git_state.pr_submit_error_seq
                {
                    this.git_state.pr_form_mode = PrFormMode::Open;
                }
            }

            cx.notify();
        })
    }

    /// Re-bind this inspector drawer to a different active workspace tab's [`SessionViewModel`].
    pub fn set_session(&mut self, session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        self.confirming_forget_restore = false;
        self.git_state.reset_for_session(cx);
        if self.session.read(cx).model.workspace_root != session.read(cx).model.workspace_root {
            self.close_terminal(cx);
        }

        self.session_subscription = Self::observe_session(&session, cx);
        self.session = session;
        cx.notify();
    }

    /// Programmatically switch the active inspector drawer tab without re-emitting
    /// [`InspectorEvent::TabChanged`].
    pub fn set_tab(&mut self, tab: InspectorTab, cx: &mut Context<Self>) {
        if self.active_tab != tab {
            self.active_tab = tab;
            self.confirming_forget_restore = false;
            cx.notify();
        }
    }

    pub(crate) fn close_terminal(&mut self, cx: &mut Context<Self>) {
        if let Some(shell) = self.terminal_state.shell.take() {
            shell.update(cx, |term, _cx| term.shutdown());
        }
        self.terminal_state.shell_error = None;
    }

    pub(crate) fn focus_terminal(&self, window: &mut Window, cx: &App) {
        if let Some(shell) = &self.terminal_state.shell {
            shell.read(cx).focus(window);
        }
    }

    /// Return `true` if any editor input inside the inspector currently holds window focus.
    pub fn has_focused_editor(&self, window: &Window, cx: &App) -> bool {
        self.git_state.has_focused_editor(window, cx)
    }

    pub(crate) fn collapse(&mut self, cx: &mut Context<Self>) {
        self.expanded = false;
        cx.notify();
    }

    /// Currently active inspector tab.
    pub const fn active_tab(&self) -> InspectorTab {
        self.active_tab
    }

    /// Current drawer width in logical pixels.
    pub const fn width(&self) -> f32 {
        self.width
    }

    /// Update the drawer width, clamped to `[INSPECTOR_MIN_WIDTH, INSPECTOR_MAX_WIDTH]`.
    pub fn set_width(&mut self, width: f32, cx: &mut Context<Self>) {
        let clamped = clamp_inspector_width(width);
        if (self.width - clamped).abs() > f32::EPSILON {
            self.width = clamped;
            cx.notify();
        }
    }

    /// Return `true` if any terminal or Git input currently has
    /// an active OS IME composition session.
    pub fn has_composing_editor(&self, cx: &App) -> bool {
        self.terminal_state.has_composing_editor(cx) || self.git_state.has_composing_editor(cx)
    }

    pub(super) fn session(&self) -> &Entity<SessionViewModel> {
        &self.session
    }

    const fn git_state(&self) -> &GitTabState {
        &self.git_state
    }

    const fn terminal_state(&self) -> &TerminalTabState {
        &self.terminal_state
    }

    pub(super) const fn is_confirming_forget_restore(&self) -> bool {
        self.confirming_forget_restore
    }

    pub(super) fn set_confirming_forget_restore(
        &mut self,
        confirming: bool,
        cx: &mut Context<Self>,
    ) {
        if self.confirming_forget_restore != confirming {
            self.confirming_forget_restore = confirming;
            cx.notify();
        }
    }

    // --- Git tab actions ---

    fn switch_branch(&mut self, name: String, create: bool, cx: &mut Context<Self>) {
        let model = &self.session.read(cx).model;
        let Some(overview) = &model.git_overview else {
            return;
        };
        if model.is_busy
            || model.branch_pending
            || name.is_empty()
            || overview.branch.as_ref() == Some(&name)
            || overview.branches.contains(&name) == create
        {
            return;
        }
        self.git_state.switch_requested = true;
        self.session.update(cx, |vm, cx| {
            vm.model.branch_pending = true;
            vm.model.branch_error = None;
            cx.notify();
        });
        cx.emit(InspectorEvent::SendCommand(UiCommand::SwitchGitBranch {
            name,
            create,
        }));
    }

    pub(super) fn set_git_sub_section(&mut self, sub: GitSubSection, cx: &mut Context<Self>) {
        if self.git_state.sub_section != sub {
            self.git_state.sub_section = sub;
            cx.notify();
        }
    }

    pub(super) fn set_git_review_scope(
        &mut self,
        scope: GitReviewScopeChoice,
        cx: &mut Context<Self>,
    ) {
        if self.git_state.review_scope != scope {
            self.git_state.review_scope = scope;
            self.git_state.review_submitting = false;
            cx.notify();
        }
    }

    pub(super) fn toggle_pr_form(&mut self, cx: &mut Context<Self>) {
        if self.git_state.pr_form_mode == PrFormMode::Submitting {
            return;
        }
        if self.git_state.pr_form_mode == PrFormMode::Closed {
            self.git_state.pr_form_mode = PrFormMode::Open;
        } else {
            self.git_state.pr_form_mode = PrFormMode::Closed;
        }
        cx.notify();
    }

    pub(super) fn toggle_pr_draft(&mut self, cx: &mut Context<Self>) {
        self.git_state.pr_draft = !self.git_state.pr_draft;
        cx.notify();
    }

    pub(super) fn submit_create_pr(&mut self, cx: &mut Context<Self>) {
        if self.git_state.pr_form_mode == PrFormMode::Submitting {
            return;
        }
        let title = self
            .git_state
            .pr_title_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        if title.is_empty() {
            return;
        }
        let body = self
            .git_state
            .pr_body_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        let base_raw = self
            .git_state
            .pr_base_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        let base = (!base_raw.is_empty()).then_some(base_raw);
        let draft = self.git_state.pr_draft;

        self.git_state.pr_form_mode = PrFormMode::Submitting;
        self.git_state.pr_submit_error_seq = self.session.read(cx).model.error_seq;
        self.session.update(cx, |vm, cx| {
            vm.model.last_pr_result = None;
            cx.notify();
        });

        cx.emit(InspectorEvent::SendCommand(UiCommand::CreateGitHubPr {
            title,
            body,
            base,
            draft,
        }));
        cx.notify();
    }

    pub(super) fn copy_pr_url(&mut self, url: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(url.clone()));
        self.git_state.copied_pr_url = Some(url);
        cx.notify();
    }

    pub(super) fn trigger_code_review(&mut self, cx: &mut Context<Self>) {
        if self.git_state.review_submitting {
            return;
        }
        let (is_busy, error_seq, pr_base_ref) = {
            let vm = self.session.read(cx);
            let pr_base = vm
                .model
                .git_overview
                .as_ref()
                .and_then(|ov| match &ov.pr_state {
                    GhAvailability::Ready(pr) => Some(pr.base_ref.clone()),
                    _ => None,
                });
            (vm.model.is_busy, vm.model.error_seq, pr_base)
        };
        if is_busy {
            return;
        }

        let base_override = self.git_state.review_base_input.read(cx).text().to_owned();
        let scope = self
            .git_state
            .review_scope
            .to_review_scope(&base_override, pr_base_ref.as_deref());

        self.git_state.review_submitting = true;
        self.git_state.review_error_seq = error_seq;

        cx.emit(InspectorEvent::SendCommand(UiCommand::RunCodeReview {
            scope,
            instructions: None,
        }));
        cx.notify();
    }

    pub(super) fn select_git_file_diff(
        &mut self,
        path: String,
        staged: bool,
        cx: &mut Context<Self>,
    ) {
        self.git_state.selected_diff = Some(GitDiffSelection::File {
            path: path.clone(),
            staged,
        });
        self.session.update(cx, |vm, cx| {
            vm.model.loaded_git_diff = None;
            cx.notify();
        });
        cx.emit(InspectorEvent::SendCommand(UiCommand::LoadGitFileDiff {
            path,
            staged,
        }));
        cx.notify();
    }

    pub(super) fn select_git_commit_diff(&mut self, sha: String, cx: &mut Context<Self>) {
        self.git_state.selected_diff = Some(GitDiffSelection::Commit(sha.clone()));
        self.session.update(cx, |vm, cx| {
            vm.model.loaded_git_diff = None;
            cx.notify();
        });
        cx.emit(InspectorEvent::SendCommand(UiCommand::LoadGitCommitDiff {
            sha,
        }));
        cx.notify();
    }

    pub(super) fn clear_git_diff_preview(&mut self, cx: &mut Context<Self>) {
        self.git_state.selected_diff = None;
        self.session.update(cx, |vm, cx| {
            vm.model.loaded_git_diff = None;
            cx.notify();
        });
        cx.notify();
    }

    // --- Terminal tab actions ---

    pub(super) fn toggle_bg_jobs_expanded(&mut self, cx: &mut Context<Self>) {
        self.terminal_state.bg_jobs_expanded = !self.terminal_state.bg_jobs_expanded;
        cx.notify();
    }

    pub(super) fn clear_bg_job_output(&mut self, cx: &mut Context<Self>) {
        self.session.update(cx, |vm, cx| {
            vm.model.bg_job_output = None;
            cx.notify();
        });
        cx.notify();
    }

    fn select_tab_from_ui(&mut self, tab: InspectorTab, cx: &mut Context<Self>) {
        if self.active_tab == tab {
            return;
        }
        self.active_tab = tab;
        self.confirming_forget_restore = false;
        self.session
            .update(cx, |session, cx| session.set_inspector_tab(tab, cx));
        cx.emit(InspectorEvent::TabChanged(tab));
        match tab {
            InspectorTab::Git => {
                cx.emit(InspectorEvent::SendCommand(UiCommand::RefreshGitOverview));
            }
            InspectorTab::Terminal => {
                cx.emit(InspectorEvent::SendCommand(UiCommand::RefreshBgJobs));
            }
            InspectorTab::Changes => {}
        }
        cx.notify();
    }

    fn collect_tab_badges(&self, cx: &Context<Self>) -> [(Option<String>, BadgeTone); 3] {
        let vm = self.session.read(cx);
        let changes_count = vm.model.changes.rows.len();
        let git_dirty_count = vm
            .model
            .git_overview
            .as_ref()
            .map_or(0, |ov| ov.files.len());
        let bg_running = vm.model.bg_jobs.iter().filter(|j| j.running).count();
        let terminal_active = bg_running;
        [
            (
                (changes_count > 0).then(|| changes_count.to_string()),
                BadgeTone::Accent,
            ),
            (
                (git_dirty_count > 0).then(|| git_dirty_count.to_string()),
                BadgeTone::Accent,
            ),
            (
                (terminal_active > 0).then(|| terminal_active.to_string()),
                BadgeTone::Success,
            ),
        ]
    }

    fn render_header(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> Div {
        let badges = self.collect_tab_badges(cx);
        let tab_specs = [
            ("inspector-tab-changes", InspectorTab::Changes),
            ("inspector-tab-git", InspectorTab::Git),
            ("inspector-tab-terminal", InspectorTab::Terminal),
        ];

        let mut tabs_track = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(2.0))
            .p(px(2.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_canvas)
            .border_1()
            .border_color(theme.border_subtle);

        for ((id, tab), (badge, tone)) in tab_specs.into_iter().zip(badges.iter()) {
            tabs_track = tabs_track.child(self.render_tab_segment(
                id,
                tab,
                badge.as_deref(),
                *tone,
                theme,
                cx,
            ));
        }

        let close_btn =
            chrome::icon_button("inspector-close-btn", "×", ButtonVariant::Ghost, theme).on_click(
                cx.listener(|_this, _ev, _window, cx| {
                    cx.emit(InspectorEvent::Close);
                }),
            );

        div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.0))
            .px(px(6.0))
            .py(px(6.0))
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(tabs_track)
            .child(
                chrome::icon_button(
                    "inspector-expand",
                    if self.expanded { "↙" } else { "⛶" },
                    ButtonVariant::Ghost,
                    theme,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.expanded = !this.expanded;
                    cx.emit(InspectorEvent::Expand(this.expanded));
                    cx.notify();
                })),
            )
            .child(close_btn)
    }

    fn render_tab_segment(
        &self,
        id: &'static str,
        tab: InspectorTab,
        badge_text: Option<&str>,
        badge_tone: BadgeTone,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let active = self.active_tab == tab;
        let bg = if active {
            theme.bg_elevated
        } else {
            theme.bg_canvas.opacity(0.0)
        };
        let border = if active {
            theme.border
        } else {
            theme.bg_canvas.opacity(0.0)
        };
        let text_color = if active {
            theme.text_primary
        } else {
            theme.text_secondary
        };
        let hover_bg = if active {
            theme.bg_elevated
        } else {
            theme.bg_surface_hover
        };
        let hover_text = theme.text_primary;
        let active_bg = theme.bg_surface_active;

        let mut segment = div()
            .id(id)
            .flex_auto()
            .min_w_0()
            .h(px(26.0))
            .px(px(4.0))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(3.0))
            .overflow_hidden()
            .rounded(MedalTheme::radius_sm())
            .bg(bg)
            .border_1()
            .border_color(border)
            .text_color(text_color)
            .text_size(MedalTheme::text_xs())
            .font_weight(if active {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(hover_text))
            .active(move |s| s.bg(active_bg))
            .on_click(cx.listener(move |this, _ev, window, cx| {
                this.select_tab_from_ui(tab, cx);
                if tab == InspectorTab::Terminal {
                    this.focus_terminal(window, cx);
                }
            }))
            .child(tab.label());

        if active {
            segment = segment.shadow(vec![BoxShadow {
                color: if theme.is_dark {
                    hsla(0.0, 0.0, 0.0, 0.24)
                } else {
                    hsla(0.0, 0.0, 0.0, 0.07)
                },
                offset: point(px(0.0), px(1.0)),
                blur_radius: px(2.0),
                spread_radius: px(0.0),
            }]);
        }

        if let Some(count) = badge_text {
            let effective_tone = if active {
                badge_tone
            } else {
                BadgeTone::Neutral
            };
            segment = segment.child(render_compact_tab_badge(count, effective_tone, theme));
        }

        segment
    }
}

impl Render for InspectorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
        let header = self.render_header(&theme, cx);
        let body = match self.active_tab {
            InspectorTab::Changes => changes_tab::render_changes_tab(self, &theme, cx),
            InspectorTab::Git => git_tab::render_git_tab(self, &theme, cx),
            InspectorTab::Terminal => terminal_tab::render_terminal_tab(self, &theme, window, cx),
        };

        let drawer = div()
            .id("inspector-drawer")
            .debug_selector(|| "inspector-drawer".into());
        let drawer = if self.expanded {
            drawer.flex_1().min_w_0()
        } else {
            drawer
                .w(px(self.width))
                .min_w(px(metrics::INSPECTOR_MIN_WIDTH))
                .max_w(px(metrics::INSPECTOR_MAX_WIDTH))
        };
        drawer
            .flex()
            .flex_col()
            .h_full()
            .bg(theme.bg_sidebar)
            .border_l_1()
            .border_color(theme.border)
            .text_color(theme.text_primary)
            .font_family(MedalTheme::ui_font())
            .overflow_hidden()
            .child(header)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(body),
            )
    }
}

/// Render a visually muted, non-interactive disabled button matching [`chrome::button`] sizing.
pub(super) fn disabled_button(
    label: impl Into<SharedString>,
    size: ButtonSize,
    theme: &MedalTheme,
) -> Div {
    let (height, pad_x, text_size, radius) = match size {
        ButtonSize::Sm => (
            px(24.0),
            px(8.0),
            MedalTheme::text_xs(),
            MedalTheme::radius_sm(),
        ),
        ButtonSize::Md => (
            px(30.0),
            MedalTheme::space_3(),
            MedalTheme::text_sm(),
            MedalTheme::radius_md(),
        ),
        ButtonSize::Lg => (
            px(36.0),
            MedalTheme::space_4(),
            MedalTheme::text_md(),
            MedalTheme::radius_md(),
        ),
    };

    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .h(height)
        .px(pad_x)
        .rounded(radius)
        .bg(theme.bg_elevated.opacity(0.55))
        .border_1()
        .border_color(theme.border_subtle)
        .text_color(theme.text_muted)
        .text_size(text_size)
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .opacity(0.6)
        .child(label.into())
}

fn render_compact_tab_badge(text: &str, tone: BadgeTone, theme: &MedalTheme) -> Div {
    let (bg, fg) = match tone {
        BadgeTone::Accent => (theme.accent_subtle, theme.accent),
        BadgeTone::Success => (theme.success_subtle, theme.success),
        BadgeTone::Warning => (theme.warning_subtle, theme.warning),
        BadgeTone::Danger => (theme.danger_subtle, theme.danger),
        BadgeTone::Info => (theme.info_subtle, theme.info),
        BadgeTone::Neutral => (theme.bg_surface_active, theme.text_muted),
    };
    div()
        .flex_shrink_0()
        .px(px(4.0))
        .py(px(1.0))
        .rounded_full()
        .bg(bg)
        .text_color(fg)
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .child(SharedString::from(text.to_owned()))
}

/// Clamp an inspector drawer width into the allowed layout bounds.
pub fn clamp_inspector_width(width: f32) -> f32 {
    if !width.is_finite() {
        return metrics::INSPECTOR_DEFAULT_WIDTH;
    }
    width.clamp(metrics::INSPECTOR_MIN_WIDTH, metrics::INSPECTOR_MAX_WIDTH)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    use gpui::{AppContext as _, EntityInputHandler as _, TestAppContext};

    use super::*;
    use crate::state::types::TabId;

    #[test]
    fn clamp_inspector_width_bounds_and_handles_non_finite() {
        assert!((clamp_inspector_width(420.0) - 420.0).abs() < f32::EPSILON);
        assert!((clamp_inspector_width(100.0) - metrics::INSPECTOR_MIN_WIDTH).abs() < f32::EPSILON);
        assert!((clamp_inspector_width(900.0) - metrics::INSPECTOR_MAX_WIDTH).abs() < f32::EPSILON);
        assert!(
            (clamp_inspector_width(f32::NAN) - metrics::INSPECTOR_DEFAULT_WIDTH).abs()
                < f32::EPSILON
        );
    }

    #[gpui::test]
    fn three_tab_ui_switching_auto_refreshes_git_and_terminal(cx: &mut TestAppContext) {
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/ws"), cx));
        let inspector = cx.new(|cx| InspectorView::new(session.clone(), InspectorTab::Changes, cx));

        let emitted: Rc<RefCell<Vec<InspectorEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_clone = Rc::clone(&emitted);
        let _sub = cx.update(|cx| {
            cx.subscribe(&inspector, move |_entity, event: &InspectorEvent, _cx| {
                emitted_clone.borrow_mut().push(event.clone());
            })
        });

        cx.update(|cx| {
            inspector.update(cx, |view, cx| {
                view.select_tab_from_ui(InspectorTab::Git, cx);
                view.select_tab_from_ui(InspectorTab::Terminal, cx);
                view.select_tab_from_ui(InspectorTab::Changes, cx);
            });
            assert_eq!(inspector.read(cx).active_tab(), InspectorTab::Changes);
            assert_eq!(session.read(cx).inspector_tab, InspectorTab::Changes);
        });

        let events = emitted.borrow();
        assert_eq!(events.len(), 5);
        assert!(matches!(
            events[0],
            InspectorEvent::TabChanged(InspectorTab::Git)
        ));
        assert!(matches!(
            events[1],
            InspectorEvent::SendCommand(UiCommand::RefreshGitOverview)
        ));
        assert!(matches!(
            events[2],
            InspectorEvent::TabChanged(InspectorTab::Terminal)
        ));
        assert!(matches!(
            events[3],
            InspectorEvent::SendCommand(UiCommand::RefreshBgJobs)
        ));
        assert!(matches!(
            events[4],
            InspectorEvent::TabChanged(InspectorTab::Changes)
        ));
    }

    #[gpui::test]
    fn has_composing_editor_tracks_all_inspector_editors(cx: &mut TestAppContext) {
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/ws"), cx));
        let (inspector, vcx) = cx
            .add_window_view(|_window, cx| InspectorView::new(session, InspectorTab::Changes, cx));

        let editors = vcx.update(|_window, cx| {
            assert!(!inspector.read(cx).has_composing_editor(cx));
            let view = inspector.read(cx);
            vec![
                view.git_state().branch_input.clone(),
                view.git_state().pr_title_input.clone(),
                view.git_state().pr_base_input.clone(),
                view.git_state().pr_body_input.clone(),
                view.git_state().review_base_input.clone(),
            ]
        });

        for editor in editors {
            vcx.update(|window, cx| {
                editor.update(cx, |ed, cx| {
                    ed.replace_and_mark_text_in_range(None, "ni", None, window, cx);
                });
                assert!(inspector.read(cx).has_composing_editor(cx));
                editor.update(cx, |ed, cx| {
                    ed.unmark_text(window, cx);
                });
                assert!(!inspector.read(cx).has_composing_editor(cx));
            });
        }
    }

    fn seed_rich_inspector_session(session: &Entity<SessionViewModel>, cx: &mut App) {
        use crate::runtime::protocol::{
            BgJobView, BridgeEvent, GhAvailability, GitCommitEntry, GitFileChangeKind,
            GitFileEntry, GitOverviewView, PullRequestView,
        };

        session.update(cx, |vm, cx| {
            let _ = vm.apply_event(
                BridgeEvent::GitOverviewUpdated(GitOverviewView {
                    is_git_repo: true,
                    branches: vec!["feat/inspector".into(), "main".into()],
                    branch: Some("feat/inspector".to_owned()),
                    upstream: Some("origin/feat/inspector".to_owned()),
                    ahead: 2,
                    behind: 1,
                    files: vec![GitFileEntry {
                        path: "src/lib.rs".to_owned(),
                        code: "M ".to_owned(),
                        kind: GitFileChangeKind::Modified,
                        staged: true,
                        untracked: false,
                    }],
                    commits: vec![GitCommitEntry {
                        sha: "0123456789abcdef".to_owned(),
                        short_sha: "0123456".to_owned(),
                        subject: "feat: inspector v2".to_owned(),
                        author: "Dev".to_owned(),
                        relative_time: "5m ago".to_owned(),
                    }],
                    pr_state: GhAvailability::Ready(PullRequestView {
                        number: 7,
                        title: "Inspector v2".to_owned(),
                        state: "OPEN".to_owned(),
                        url: "https://github.com/medal/medal/pull/7".to_owned(),
                        head_ref: "feat/inspector".to_owned(),
                        base_ref: "main".to_owned(),
                        is_draft: false,
                        review_decision: Some("APPROVED".to_owned()),
                        checks_passed: 2,
                        checks_failed: 0,
                        checks_pending: 0,
                    }),
                }),
                cx,
            );
            let _ = vm.apply_event(
                BridgeEvent::GitDiffLoaded {
                    title: "src/lib.rs".to_owned(),
                    diff_text: "--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,1 +1,1 @@\n-old\n+new\n"
                        .to_owned(),
                },
                cx,
            );
            let _ = vm.apply_event(
                BridgeEvent::BgJobsUpdated(vec![BgJobView {
                    id: "bg_1".to_owned(),
                    command: "cargo test".to_owned(),
                    cwd: ".".to_owned(),
                    status: "running".to_owned(),
                    running: true,
                    elapsed_ms: 1200,
                }]),
                cx,
            );
            let _ = vm.apply_event(
                BridgeEvent::BgJobOutputLoaded {
                    job_id: "bg_1".to_owned(),
                    stdout: "running 10 tests\n".to_owned(),
                    stderr: "warning: unused\n".to_owned(),
                },
                cx,
            );
        });
    }

    #[gpui::test]
    fn branch_rows_switch_and_new_names_offer_creation(cx: &mut TestAppContext) {
        use crate::runtime::protocol::BridgeEvent;
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/ws"), cx));
        let (inspector, vcx) =
            cx.add_window_view(|_, cx| InspectorView::new(session.clone(), InspectorTab::Git, cx));
        let events = Rc::new(RefCell::new(Vec::new()));
        let captured = events.clone();
        let _sub = vcx.update(|_, cx| {
            seed_rich_inspector_session(&session, cx);
            cx.subscribe(&inspector, move |_, event: &InspectorEvent, _| {
                if let InspectorEvent::SendCommand(UiCommand::SwitchGitBranch { name, create }) =
                    event
                {
                    captured.borrow_mut().push((name.clone(), *create));
                }
            })
        });
        vcx.run_until_parked();
        let main = vcx.debug_bounds("git-switch-main").unwrap();
        vcx.simulate_click(main.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(&*events.borrow(), &[("main".to_owned(), false)]);
        vcx.update(|_, cx| {
            session.update(cx, |vm, cx| {
                let mut overview = vm.model.git_overview.clone().unwrap();
                overview.branch = Some("main".into());
                let _ = vm.apply_event(BridgeEvent::GitBranchFinished(Ok(overview)), cx);
                assert!(vm.model.loaded_git_diff.is_none());
                assert_eq!(vm.model.git_branch.as_deref(), Some("main"));
            });
        });
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            let input = inspector.read(cx).git_state.branch_input.clone();
            input.update(cx, |ed, cx| ed.set_text("feature/new", cx));
        });
        vcx.run_until_parked();
        let create = vcx.debug_bounds("git-create-branch").unwrap();
        vcx.simulate_click(create.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert_eq!(
            events.borrow().last(),
            Some(&("feature/new".to_owned(), true))
        );
    }

    #[gpui::test]
    fn renders_all_inspector_tabs_cleanly_in_window(cx: &mut TestAppContext) {
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/ws"), cx));
        let (inspector, vcx) = cx.add_window_view(|_window, cx| {
            InspectorView::new(session.clone(), InspectorTab::Changes, cx)
        });

        vcx.update(|_window, cx| seed_rich_inspector_session(&session, cx));

        for tab in InspectorTab::ALL {
            vcx.update(|_window, cx| {
                inspector.update(cx, |view, cx| view.set_tab(tab, cx));
            });
            vcx.run_until_parked();
        }

        // Exercise Commits view, Base review scope, and NoPr inline form states.
        vcx.update(|_window, cx| {
            session.update(cx, |vm, cx| {
                if let Some(ov) = vm.model.git_overview.as_mut() {
                    ov.pr_state = GhAvailability::NoPr;
                }
                cx.notify();
            });
            inspector.update(cx, |view, cx| {
                view.set_tab(InspectorTab::Git, cx);
                view.set_git_sub_section(GitSubSection::Commits, cx);
                view.set_git_review_scope(GitReviewScopeChoice::Base, cx);
                view.toggle_pr_form(cx);
            });
        });
        vcx.run_until_parked();
    }
}
