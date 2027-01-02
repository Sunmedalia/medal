//! Right-hand collapsible five-tab inspector drawer (`Changes`, `Git`, `Terminal`, `Context`,
//! `Timeline`).

pub mod changes_tab;
pub mod context_tab;
pub mod git_tab;
pub mod terminal_tab;
pub mod timeline_tab;

use std::fmt;

use gpui::{
    App, AppContext as _, BoxShadow, ClipboardItem, Context, Div, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, SharedString,
    Stateful, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, hsla, point,
    px,
};

use crate::runtime::protocol::{GhAvailability, UiCommand};
use crate::state::SessionViewModel;
use crate::state::types::{ConfirmAction, InspectorTab};
use crate::theme::{MedalTheme, metrics};
use crate::ui::inspector::context_tab::TodoProgressSummary;
use crate::ui::inspector::git_tab::{
    GitDiffSelection, GitReviewScopeChoice, GitSubSection, GitTabState, PrFormMode,
};
use crate::ui::inspector::terminal_tab::{
    TerminalTabState, navigate_history_next, navigate_history_prev,
};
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
}

/// Right-hand collapsible five-tab inspector drawer (`Changes`, `Git`, `Terminal`, `Context`,
/// `Timeline`).
pub struct InspectorView {
    session: Entity<SessionViewModel>,
    active_tab: InspectorTab,
    width: f32,
    compact_input: Entity<TextEditor>,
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
        let compact_input =
            cx.new(|cx| TextEditor::single_line("Optional focus instructions...", cx));
        let git_state = GitTabState::new(cx);
        let terminal_state = TerminalTabState::new(cx);

        let session_subscription = Self::observe_session(&session, cx);

        let compact_sub = cx.subscribe(&compact_input, |this, _editor, event, cx| {
            if matches!(event, TextEditorEvent::Submit) {
                this.trigger_compact(cx);
            }
        });

        let terminal_sub = cx.subscribe(
            &terminal_state.command_input,
            |this, _editor, event, cx| match event {
                TextEditorEvent::Submit => this.run_terminal_command(cx),
                TextEditorEvent::Change(_) => {
                    if !this.terminal_state.applying_history_nav {
                        this.terminal_state.reset_history_nav();
                    }
                    cx.notify();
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
            compact_input,
            confirming_forget_restore: false,
            git_state,
            terminal_state,
            session_subscription,
            _editor_subscriptions: vec![
                compact_sub,
                terminal_sub,
                pr_title_sub,
                pr_base_sub,
                review_base_sub,
            ],
        }
    }

    fn observe_session(session: &Entity<SessionViewModel>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(session, |this, session, cx| {
            let (has_pending_restore, pr_result_outcome, output_len) = {
                let vm = session.read(cx);
                let outcome = vm.model.last_pr_result.as_ref().map(Result::is_ok);
                (
                    vm.model.changes.has_pending_restore,
                    outcome,
                    vm.model.terminal_output.len(),
                )
            };

            if !has_pending_restore {
                this.confirming_forget_restore = false;
            }

            if this.git_state.pr_form_mode == PrFormMode::Submitting
                && let Some(succeeded) = pr_result_outcome
            {
                if succeeded {
                    this.git_state.close_and_clear_pr_form(cx);
                } else {
                    this.git_state.pr_form_mode = PrFormMode::Open;
                }
            }

            if output_len != this.terminal_state.last_output_chunk_count {
                if output_len > this.terminal_state.last_output_chunk_count {
                    this.terminal_state.output_scroll.scroll_to_bottom();
                }
                this.terminal_state.last_output_chunk_count = output_len;
            }

            cx.notify();
        })
    }

    /// Re-bind this inspector drawer to a different active workspace tab's [`SessionViewModel`].
    pub fn set_session(&mut self, session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        self.confirming_forget_restore = false;
        self.git_state.reset_for_session(cx);
        self.terminal_state.reset_for_session(cx);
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

    /// Borrow the embedded manual-compaction [`TextEditor`] entity.
    pub const fn compact_editor(&self) -> &Entity<TextEditor> {
        &self.compact_input
    }

    /// Return `true` if any embedded [`TextEditor`] inside [`InspectorView`] (compaction input,
    /// terminal command input, PR title/base/body inputs, or AI review base input) currently has
    /// an active OS IME composition session.
    pub fn has_composing_editor(&self, cx: &App) -> bool {
        self.compact_input.read(cx).is_composing()
            || self.terminal_state.has_composing_editor(cx)
            || self.git_state.has_composing_editor(cx)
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

    pub(super) fn trigger_compact(&mut self, cx: &mut Context<Self>) {
        if self.session.read(cx).model.is_busy {
            return;
        }
        let trimmed = self.compact_input.read(cx).text().trim().to_owned();
        let instructions = (!trimmed.is_empty()).then_some(trimmed);
        cx.emit(InspectorEvent::SendCommand(UiCommand::Compact {
            instructions,
        }));
        self.compact_input.update(cx, TextEditor::clear);
        cx.notify();
    }

    // --- Git tab actions ---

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
            cx.notify();
        }
    }

    pub(super) fn toggle_pr_form(&mut self, cx: &mut Context<Self>) {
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
        let (is_busy, pr_base_ref) = {
            let vm = self.session.read(cx);
            let pr_base = vm
                .model
                .git_overview
                .as_ref()
                .and_then(|ov| match &ov.pr_state {
                    GhAvailability::Ready(pr) => Some(pr.base_ref.clone()),
                    _ => None,
                });
            (vm.model.is_busy, pr_base)
        };
        if is_busy {
            return;
        }

        let base_override = self.git_state.review_base_input.read(cx).text().to_owned();
        let scope = self
            .git_state
            .review_scope
            .to_review_scope(&base_override, pr_base_ref.as_deref());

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
        cx.emit(InspectorEvent::SendCommand(UiCommand::LoadGitFileDiff {
            path,
            staged,
        }));
        cx.notify();
    }

    pub(super) fn select_git_commit_diff(&mut self, sha: String, cx: &mut Context<Self>) {
        self.git_state.selected_diff = Some(GitDiffSelection::Commit(sha.clone()));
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

    pub(super) fn run_terminal_command(&mut self, cx: &mut Context<Self>) {
        if self.session.read(cx).model.terminal_running {
            return;
        }
        let command = self
            .terminal_state
            .command_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        if command.is_empty() {
            return;
        }
        self.terminal_state.reset_history_nav();
        self.terminal_state.applying_history_nav = true;
        self.terminal_state
            .command_input
            .update(cx, TextEditor::clear);
        self.terminal_state.applying_history_nav = false;
        cx.emit(InspectorEvent::SendCommand(UiCommand::RunTerminalCommand {
            command,
        }));
        cx.notify();
    }

    pub(super) fn clear_terminal_output(&mut self, cx: &mut Context<Self>) {
        self.terminal_state.last_output_chunk_count = 0;
        self.session
            .update(cx, SessionViewModel::clear_terminal_output);
        cx.notify();
    }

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

    pub(super) fn browse_terminal_history_prev(&mut self, cx: &mut Context<Self>) -> bool {
        let history = self.session.read(cx).model.terminal_history.clone();
        let current = self.terminal_state.command_input.read(cx).text().to_owned();
        let Some(next_text) = navigate_history_prev(
            &history,
            &mut self.terminal_state.history_cursor,
            &mut self.terminal_state.history_draft,
            &current,
        ) else {
            return false;
        };
        self.apply_terminal_history_text(next_text, cx);
        true
    }

    pub(super) fn browse_terminal_history_next(&mut self, cx: &mut Context<Self>) -> bool {
        let history = self.session.read(cx).model.terminal_history.clone();
        let Some(next_text) = navigate_history_next(
            &history,
            &mut self.terminal_state.history_cursor,
            &mut self.terminal_state.history_draft,
        ) else {
            return false;
        };
        self.apply_terminal_history_text(next_text, cx);
        true
    }

    fn apply_terminal_history_text(&mut self, text: String, cx: &mut Context<Self>) {
        self.terminal_state.applying_history_nav = true;
        self.terminal_state
            .command_input
            .update(cx, |editor, cx| editor.set_text(text, cx));
        self.terminal_state.applying_history_nav = false;
        cx.notify();
    }

    pub(super) fn on_terminal_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.terminal_state.command_input.read(cx).is_composing() {
            return;
        }
        let mods = event.keystroke.modifiers;
        if mods.platform || mods.control || mods.alt || mods.shift {
            return;
        }
        match event.keystroke.key.as_str() {
            "up" if self.browse_terminal_history_prev(cx) => {
                cx.stop_propagation();
            }
            "down" if self.browse_terminal_history_next(cx) => {
                cx.stop_propagation();
            }
            _ => {}
        }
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
            InspectorTab::Changes | InspectorTab::Context | InspectorTab::Timeline => {}
        }
        cx.notify();
    }

    fn collect_tab_badges(&self, cx: &Context<Self>) -> [(Option<String>, BadgeTone); 5] {
        let vm = self.session.read(cx);
        let changes_count = vm.model.changes.rows.len();
        let git_dirty_count = vm
            .model
            .git_overview
            .as_ref()
            .map_or(0, |ov| ov.files.len());
        let bg_running = vm.model.bg_jobs.iter().filter(|j| j.running).count();
        let terminal_active = usize::from(vm.model.terminal_running).saturating_add(bg_running);
        let todo_summary = TodoProgressSummary::from_todos(&vm.model.todos);
        let active_todos = todo_summary
            .pending
            .saturating_add(todo_summary.in_progress);
        let rewind_count = vm.model.rewind_points.len();

        let context_tone = if todo_summary.in_progress > 0 {
            BadgeTone::Accent
        } else {
            BadgeTone::Neutral
        };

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
            (
                (active_todos > 0).then(|| active_todos.to_string()),
                context_tone,
            ),
            (
                (rewind_count > 0).then(|| rewind_count.to_string()),
                BadgeTone::Neutral,
            ),
        ]
    }

    fn render_header(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> Div {
        let badges = self.collect_tab_badges(cx);
        let tab_specs = [
            ("inspector-tab-changes", InspectorTab::Changes),
            ("inspector-tab-git", InspectorTab::Git),
            ("inspector-tab-terminal", InspectorTab::Terminal),
            ("inspector-tab-context", InspectorTab::Context),
            ("inspector-tab-timeline", InspectorTab::Timeline),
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
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                this.select_tab_from_ui(tab, cx);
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
        let header = self.render_header(&theme, cx);
        let body = match self.active_tab {
            InspectorTab::Changes => changes_tab::render_changes_tab(self, &theme, cx),
            InspectorTab::Git => git_tab::render_git_tab(self, &theme, cx),
            InspectorTab::Terminal => terminal_tab::render_terminal_tab(self, &theme, cx),
            InspectorTab::Context => context_tab::render_context_tab(self, &theme, cx),
            InspectorTab::Timeline => timeline_tab::render_timeline_tab(self, &theme, cx),
        };

        div()
            .id("inspector-drawer")
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w(px(self.width))
            .min_w(px(metrics::INSPECTOR_MIN_WIDTH))
            .max_w(px(metrics::INSPECTOR_MAX_WIDTH))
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

    use gpui::{EntityInputHandler as _, TestAppContext};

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
    fn inspector_view_lifecycle_tab_switch_and_compaction_events(cx: &mut TestAppContext) {
        let session_a =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/a"), cx));
        let session_b =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/b"), cx));

        let inspector =
            cx.new(|cx| InspectorView::new(session_a.clone(), InspectorTab::Changes, cx));
        let emitted: Rc<RefCell<Vec<InspectorEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_clone = Rc::clone(&emitted);

        let _sub = cx.update(|cx| {
            cx.subscribe(&inspector, move |_entity, event: &InspectorEvent, _cx| {
                emitted_clone.borrow_mut().push(event.clone());
            })
        });

        cx.update(|cx| {
            assert_eq!(inspector.read(cx).active_tab(), InspectorTab::Changes);
            assert!(
                (inspector.read(cx).width() - metrics::INSPECTOR_DEFAULT_WIDTH).abs()
                    < f32::EPSILON
            );

            inspector.update(cx, |view, cx| {
                view.set_tab(InspectorTab::Context, cx);
                view.set_width(460.0, cx);
            });
            assert_eq!(inspector.read(cx).active_tab(), InspectorTab::Context);
            assert!((inspector.read(cx).width() - 460.0).abs() < f32::EPSILON);

            // Enter compaction focus text and trigger compact while idle.
            let editor = inspector.read(cx).compact_editor().clone();
            editor.update(cx, |ed, cx| ed.set_text("  preserve API types  ", cx));
            inspector.update(cx, InspectorView::trigger_compact);
            assert_eq!(editor.read(cx).text(), "");
        });

        {
            let events = emitted.borrow();
            assert_eq!(events.len(), 1);
            assert!(matches!(
                &events[0],
                InspectorEvent::SendCommand(UiCommand::Compact {
                    instructions: Some(text),
                }) if text == "preserve API types"
            ));
        }

        // While busy, trigger_compact must be a no-op and preserve input text.
        cx.update(|cx| {
            session_b.update(cx, |vm, cx| {
                vm.model.is_busy = true;
                cx.notify();
            });
            inspector.update(cx, |view, cx| view.set_session(session_b.clone(), cx));
            let editor = inspector.read(cx).compact_editor().clone();
            editor.update(cx, |ed, cx| ed.set_text("wait until idle", cx));
            inspector.update(cx, InspectorView::trigger_compact);
            assert_eq!(editor.read(cx).text(), "wait until idle");
        });

        assert_eq!(emitted.borrow().len(), 1);
    }

    #[gpui::test]
    fn five_tab_ui_switching_auto_refreshes_git_and_terminal(cx: &mut TestAppContext) {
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
                view.select_tab_from_ui(InspectorTab::Context, cx);
                view.select_tab_from_ui(InspectorTab::Timeline, cx);
                view.select_tab_from_ui(InspectorTab::Changes, cx);
            });
            assert_eq!(inspector.read(cx).active_tab(), InspectorTab::Changes);
            assert_eq!(session.read(cx).inspector_tab, InspectorTab::Changes);
        });

        let events = emitted.borrow();
        assert_eq!(events.len(), 7);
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
            InspectorEvent::TabChanged(InspectorTab::Context)
        ));
        assert!(matches!(
            events[5],
            InspectorEvent::TabChanged(InspectorTab::Timeline)
        ));
        assert!(matches!(
            events[6],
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
                view.compact_editor().clone(),
                view.terminal_state().command_input.clone(),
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
            GitFileEntry, GitOverviewView, PullRequestView, TerminalOutputChunk,
        };

        session.update(cx, |vm, cx| {
            let _ = vm.apply_event(
                BridgeEvent::GitOverviewUpdated(GitOverviewView {
                    is_git_repo: true,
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
            let _ = vm.apply_event(
                BridgeEvent::TerminalStarted {
                    command: "echo hi".to_owned(),
                },
                cx,
            );
            let _ = vm.apply_event(
                BridgeEvent::TerminalOutput(TerminalOutputChunk {
                    is_stderr: false,
                    text: "hi\n".to_owned(),
                }),
                cx,
            );
            let _ = vm.apply_event(
                BridgeEvent::TerminalFinished {
                    exit_code: Some(0),
                    elapsed_ms: 12,
                    cancelled: false,
                },
                cx,
            );
        });
    }

    #[gpui::test]
    fn renders_all_five_inspector_tabs_cleanly_in_window(cx: &mut TestAppContext) {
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
