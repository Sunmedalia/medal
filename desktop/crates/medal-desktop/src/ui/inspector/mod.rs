//! Right-hand collapsible workspace inspector.

pub mod changes_tab;
pub mod context_tab;
pub mod git_tab;
mod pty;
pub mod terminal_tab;

use std::fmt;

use gpui::{
    App, BoxShadow, Context, Div, ElementId, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, hsla, point, px,
};

use crate::runtime::protocol::UiCommand;
use crate::state::SessionViewModel;
use crate::state::types::{ConfirmAction, InspectorTab, SessionRevisions};
use crate::theme::{MedalTheme, metrics};

use crate::ui::inspector::git_tab::{
    GitDiffSelection, GitReviewScopeChoice, GitSubSection, GitTabState, PrFormMode,
};
use crate::ui::inspector::terminal_tab::TerminalTabState;
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, IconName, TextEditor, TextEditorEvent, chrome, icons,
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
#[allow(clippy::struct_excessive_bools)]
pub struct InspectorView {
    session: Entity<SessionViewModel>,
    active_tab: InspectorTab,
    drawer_visible: bool,
    width: f32,
    expanded: bool,

    confirming_forget_restore: bool,
    changes_diff_expanded: bool,
    last_hydration_generation: u64,
    last_revisions: SessionRevisions,
    last_is_busy: bool,
    git_state: GitTabState,
    terminal_state: TerminalTabState,
    session_subscription: Subscription,
    _editor_subscriptions: Vec<Subscription>,
}

impl fmt::Debug for InspectorView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InspectorView")
            .field("active_tab", &self.active_tab)
            .field("drawer_visible", &self.drawer_visible)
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
        let (last_hydration_generation, last_revisions, last_is_busy) = {
            let vm = session.read(cx);
            (
                vm.model.hydration_generation,
                vm.revisions(),
                vm.model.is_busy,
            )
        };

        let session_subscription = Self::observe_session(&session, cx);
        let editor_subscriptions = Self::subscribe_git_editors(&git_state, cx);

        Self {
            session,
            active_tab,
            drawer_visible: true,
            width: metrics::INSPECTOR_DEFAULT_WIDTH,
            expanded: false,

            confirming_forget_restore: false,
            changes_diff_expanded: false,
            last_hydration_generation,
            last_revisions,
            last_is_busy,
            git_state,
            terminal_state,
            session_subscription,
            _editor_subscriptions: editor_subscriptions,
        }
    }

    fn subscribe_git_editors(git_state: &GitTabState, cx: &mut Context<Self>) -> Vec<Subscription> {
        let branch_sub = cx.subscribe(
            &git_state.branch_input,
            |this, input, event, cx| match event {
                TextEditorEvent::Change(_) => cx.notify(),
                TextEditorEvent::Cancel => {
                    this.git_state.branch_dropdown_open = false;
                    cx.notify();
                }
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

        let commit_msg_sub = cx.subscribe(
            &git_state.commit_message_input,
            |this, _editor, event, cx| match event {
                TextEditorEvent::Change(_) => cx.notify(),
                TextEditorEvent::Submit => this.submit_git_commit(cx),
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

        let pr_base_sub =
            cx.subscribe(
                &git_state.pr_base_input,
                |this, _editor, event, cx| match event {
                    TextEditorEvent::Submit => this.submit_create_pr(cx),
                    TextEditorEvent::Change(_) => cx.notify(),
                    _ => {}
                },
            );

        let pr_body_sub = cx.subscribe(&git_state.pr_body_input, |_this, editor, event, cx| {
            if matches!(event, TextEditorEvent::Submit) {
                editor.update(cx, |ed, cx| ed.insert_text("\n", cx));
            }
        });

        let review_base_sub = cx.subscribe(
            &git_state.review_base_input,
            |this, _editor, event, cx| match event {
                TextEditorEvent::Submit => this.trigger_code_review(cx),
                TextEditorEvent::Change(_) => cx.notify(),
                _ => {}
            },
        );

        let review_instructions_sub = cx.subscribe(
            &git_state.review_instructions_input,
            |this, _editor, event, cx| match event {
                TextEditorEvent::Submit => this.trigger_code_review(cx),
                TextEditorEvent::Change(_) => cx.notify(),
                _ => {}
            },
        );

        vec![
            branch_sub,
            commit_msg_sub,
            pr_title_sub,
            pr_base_sub,
            pr_body_sub,
            review_base_sub,
            review_instructions_sub,
        ]
    }

    fn observe_session(session: &Entity<SessionViewModel>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(session, |this, session, cx| {
            let (
                hydration_gen,
                revs,
                is_busy,
                bridge_closed,
                error_seq,
                has_pending_restore,
                pr_result_outcome,
                branch_pending,
                branch_error_none,
                git_action_pending,
                git_action_error_none,
                loaded_change_diff_none,
                loaded_git_diff_none,
            ) = {
                let vm = session.read(cx);
                let model = &vm.model;
                (
                    model.hydration_generation,
                    vm.revisions(),
                    model.is_busy,
                    model.bridge_closed,
                    model.error_seq,
                    model.changes.has_pending_restore,
                    model.last_pr_result.as_ref().map(Result::is_ok),
                    model.branch_pending,
                    model.branch_error.is_none(),
                    model.git_action_pending,
                    model.git_action_error.is_none(),
                    model.loaded_change_diff.is_none(),
                    model.loaded_git_diff.is_none(),
                )
            };

            let hydration_changed = hydration_gen != this.last_hydration_generation;
            if hydration_changed {
                this.last_hydration_generation = hydration_gen;
                this.confirming_forget_restore = false;
                this.changes_diff_expanded = false;
                this.git_state.reset_for_session(cx);
            }

            if this.git_state.switch_requested && !branch_pending {
                this.git_state.switch_requested = false;
                if branch_error_none {
                    this.git_state.selected_diff = None;
                    this.git_state.diff_expanded = false;
                    this.git_state.branch_dropdown_open = false;
                    this.git_state.confirming_discard_path = None;
                    this.git_state.branch_input.update(cx, TextEditor::clear);
                }
            }

            if this.git_state.commit_requested && !git_action_pending {
                this.git_state.commit_requested = false;
                if git_action_error_none {
                    this.git_state
                        .commit_message_input
                        .update(cx, TextEditor::clear);
                }
            }

            if !has_pending_restore {
                this.confirming_forget_restore = false;
            }
            if loaded_change_diff_none {
                this.changes_diff_expanded = false;
            }
            if loaded_git_diff_none {
                this.git_state.diff_expanded = false;
            }

            let mut pr_form_changed = false;
            if this.git_state.pr_form_mode == PrFormMode::Submitting {
                if let Some(succeeded) = pr_result_outcome {
                    if succeeded {
                        this.git_state.close_and_clear_pr_form(cx);
                    } else {
                        this.git_state.pr_form_mode = PrFormMode::Open;
                    }
                    pr_form_changed = true;
                } else if bridge_closed
                    || branch_pending
                    || error_seq != this.git_state.pr_submit_error_seq
                {
                    this.git_state.pr_form_mode = PrFormMode::Open;
                    pr_form_changed = true;
                }
            }

            let prev = this.last_revisions;
            let busy_changed = this.last_is_busy != is_busy;
            this.last_revisions = revs;
            this.last_is_busy = is_busy;

            let relevant_rev_changed = match this.active_tab {
                InspectorTab::Changes => revs.changes != prev.changes,
                InspectorTab::Git => revs.git != prev.git || pr_form_changed,
                InspectorTab::Terminal => revs.terminal != prev.terminal,
            } || revs.header != prev.header
                || revs.context != prev.context
                || busy_changed;

            if this.drawer_visible && (hydration_changed || relevant_rev_changed) {
                cx.notify();
            }
        })
    }

    /// Re-bind this inspector drawer to a different active workspace tab's [`SessionViewModel`].
    pub fn set_session(&mut self, session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        self.confirming_forget_restore = false;
        self.changes_diff_expanded = false;
        self.git_state.reset_for_session(cx);
        if self.session.read(cx).model.workspace_root != session.read(cx).model.workspace_root {
            self.close_terminal(cx);
        }

        let (hydration_gen, revs, is_busy) = {
            let vm = session.read(cx);
            (
                vm.model.hydration_generation,
                vm.revisions(),
                vm.model.is_busy,
            )
        };
        self.last_hydration_generation = hydration_gen;
        self.last_revisions = revs;
        self.last_is_busy = is_busy;
        self.session_subscription = Self::observe_session(&session, cx);
        self.session = session;
        self.sync_terminal_visibility(cx);
        cx.notify();
    }

    /// Notify the inspector whether its enclosing drawer is currently visible so hidden
    /// terminals pause PTY UI redraws and session observation skips off-screen notifications.
    pub fn set_drawer_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.drawer_visible == visible {
            return;
        }
        self.drawer_visible = visible;
        self.sync_terminal_visibility(cx);
        if visible {
            let vm = self.session.read(cx);
            self.last_revisions = vm.revisions();
            self.last_is_busy = vm.model.is_busy;
            cx.notify();
        }
    }

    /// Return whether the inspector drawer is currently visible.
    pub(super) const fn is_drawer_visible(&self) -> bool {
        self.drawer_visible
    }

    fn sync_terminal_visibility(&self, cx: &App) {
        self.terminal_state.set_visible(
            self.drawer_visible && self.active_tab == InspectorTab::Terminal,
            cx,
        );
    }

    /// Programmatically switch the active inspector drawer tab without re-emitting
    /// [`InspectorEvent::TabChanged`].
    pub fn set_tab(&mut self, tab: InspectorTab, cx: &mut Context<Self>) {
        if self.active_tab != tab {
            self.active_tab = tab;
            self.confirming_forget_restore = false;
            self.sync_terminal_visibility(cx);
            cx.notify();
        }
    }

    pub(crate) fn close_terminal(&mut self, cx: &mut Context<Self>) {
        self.terminal_state.close(cx);
    }

    pub(crate) fn focus_terminal(&self, window: &mut Window, cx: &App) {
        if let Some(shell) = &self.terminal_state.shell {
            shell.read(cx).focus(window);
        }
    }

    /// Return `true` if any editor input or embedded terminal inside the inspector currently holds
    /// window focus.
    pub fn has_focused_editor(&self, window: &Window, cx: &App) -> bool {
        self.terminal_state.is_focused(window, cx) || self.git_state.has_focused_editor(window, cx)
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

    // --- Changes tab actions ---

    pub(super) const fn is_changes_diff_expanded(&self) -> bool {
        self.changes_diff_expanded
    }

    pub(super) fn expand_changes_diff(&mut self, cx: &mut Context<Self>) {
        if !self.changes_diff_expanded {
            self.changes_diff_expanded = true;
            cx.notify();
        }
    }

    pub(super) fn select_change_diff(
        &mut self,
        from_turn: usize,
        row_index: usize,
        cx: &mut Context<Self>,
    ) {
        self.changes_diff_expanded = false;
        let request_id = self.session.update(cx, |vm, cx| {
            let id = vm.model.begin_change_diff_load();
            vm.set_selected_change(Some(row_index), cx);
            id
        });
        cx.emit(InspectorEvent::SendCommand(
            UiCommand::PreviewChangeDiffWithId {
                request_id,
                from_turn: from_turn.max(1),
                index: row_index,
            },
        ));
        cx.notify();
    }

    pub(super) fn refresh_changes_from_turn(&mut self, from_turn: usize, cx: &mut Context<Self>) {
        self.changes_diff_expanded = false;
        cx.emit(InspectorEvent::SendCommand(UiCommand::RefreshChanges {
            from_turn: from_turn.max(1),
        }));
    }

    // --- Git tab actions ---

    pub(super) fn toggle_branch_dropdown(&mut self, cx: &mut Context<Self>) {
        self.git_state.branch_dropdown_open = !self.git_state.branch_dropdown_open;
        if !self.git_state.branch_dropdown_open {
            self.git_state.branch_input.update(cx, TextEditor::clear);
        }
        cx.notify();
    }

    pub(super) fn force_refresh_git_overview(cx: &mut Context<Self>) {
        cx.emit(InspectorEvent::SendCommand(
            UiCommand::RefreshGitOverviewForce,
        ));
    }

    pub(super) fn switch_branch(&mut self, name: String, create: bool, cx: &mut Context<Self>) {
        let model = &self.session.read(cx).model;
        let Some(overview) = &model.git_overview else {
            return;
        };
        if model.is_busy
            || model.branch_pending
            || model.git_action_pending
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
            vm.model.revisions.bump_git();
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
            self.git_state.confirming_discard_path = None;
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
            vm.model.revisions.bump_git();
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

    pub(super) fn open_pr_url(url: &str, cx: &mut Context<Self>) {
        let trimmed = url.trim();
        if !trimmed.is_empty() {
            cx.open_url(trimmed);
        }
    }

    fn optional_review_instructions(&self, cx: &App) -> Option<String> {
        let trimmed = self
            .git_state
            .review_instructions_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        (!trimmed.is_empty()).then_some(trimmed)
    }

    pub(super) fn trigger_code_review(&mut self, cx: &mut Context<Self>) {
        let (blocked, default_base) = {
            let model = &self.session.read(cx).model;
            (
                model.is_busy || model.review_submitting,
                model.effective_default_base_branch().to_owned(),
            )
        };
        if blocked {
            return;
        }

        let base_override = self.git_state.review_base_input.read(cx).text().to_owned();
        let scope = self
            .git_state
            .review_scope
            .to_review_scope(&base_override, Some(&default_base));
        let instructions = self.optional_review_instructions(cx);

        let request_seq = self.session.update(cx, |vm, cx| {
            let seq = vm.model.begin_code_review();
            cx.notify();
            seq
        });

        cx.emit(InspectorEvent::SendCommand(
            UiCommand::RunCodeReviewWithSeq {
                scope,
                instructions,
                request_seq,
            },
        ));
        cx.notify();
    }

    pub(super) fn trigger_commit_review(&mut self, sha: String, cx: &mut Context<Self>) {
        let blocked = {
            let model = &self.session.read(cx).model;
            model.is_busy || model.review_submitting
        };
        if blocked || sha.trim().is_empty() {
            return;
        }
        let instructions = self.optional_review_instructions(cx);
        let request_seq = self.session.update(cx, |vm, cx| {
            let seq = vm.model.begin_code_review();
            cx.notify();
            seq
        });
        cx.emit(InspectorEvent::SendCommand(UiCommand::ReviewCommit {
            sha,
            instructions,
            request_seq,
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
        self.git_state.diff_expanded = false;
        let request_id = self.session.update(cx, |vm, cx| {
            let id = vm.model.begin_git_diff_load();
            cx.notify();
            id
        });
        cx.emit(InspectorEvent::SendCommand(
            UiCommand::LoadGitFileDiffWithId {
                request_id,
                path,
                staged,
            },
        ));
        cx.notify();
    }

    pub(super) fn select_git_commit_diff(&mut self, sha: String, cx: &mut Context<Self>) {
        self.git_state.selected_diff = Some(GitDiffSelection::Commit(sha.clone()));
        self.git_state.diff_expanded = false;
        let request_id = self.session.update(cx, |vm, cx| {
            let id = vm.model.begin_git_diff_load();
            cx.notify();
            id
        });
        cx.emit(InspectorEvent::SendCommand(
            UiCommand::LoadGitCommitDiffWithId { request_id, sha },
        ));
        cx.notify();
    }

    pub(super) fn select_git_branch_diff(&mut self, base_ref: &str, cx: &mut Context<Self>) {
        let trimmed = base_ref.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        self.git_state.selected_diff = Some(GitDiffSelection::Branch(trimmed.clone()));
        self.git_state.diff_expanded = false;
        let request_id = self.session.update(cx, |vm, cx| {
            let id = vm.model.begin_git_diff_load();
            cx.notify();
            id
        });
        cx.emit(InspectorEvent::SendCommand(UiCommand::LoadGitBranchDiff {
            request_id,
            base_ref: trimmed,
        }));
        cx.notify();
    }

    pub(super) fn retry_selected_git_diff(&mut self, cx: &mut Context<Self>) {
        let Some(selected) = self.git_state.selected_diff.clone() else {
            return;
        };
        match selected {
            GitDiffSelection::File { path, staged } => self.select_git_file_diff(path, staged, cx),
            GitDiffSelection::Commit(sha) => self.select_git_commit_diff(sha, cx),
            GitDiffSelection::Branch(base_ref) => self.select_git_branch_diff(&base_ref, cx),
        }
    }

    pub(super) fn clear_git_diff_preview(&mut self, cx: &mut Context<Self>) {
        self.git_state.selected_diff = None;
        self.git_state.diff_expanded = false;
        self.session.update(cx, |vm, cx| {
            vm.model.git_diff_request_id = vm.model.git_diff_request_id.wrapping_add(1).max(1);
            vm.model.loaded_git_diff = None;
            vm.model.loaded_git_diff_staged = None;
            vm.model.git_diff_loading = false;
            vm.model.git_diff_error = None;
            vm.model.revisions.bump_git();
            cx.notify();
        });
        cx.notify();
    }

    pub(super) fn expand_git_diff(&mut self, cx: &mut Context<Self>) {
        if !self.git_state.diff_expanded {
            self.git_state.diff_expanded = true;
            cx.notify();
        }
    }

    fn can_run_git_action(&self, cx: &App) -> bool {
        let model = &self.session.read(cx).model;
        !model.is_busy && !model.git_action_pending && !model.branch_pending
    }

    fn dispatch_git_action(&mut self, cmd: UiCommand, cx: &mut Context<Self>) {
        if !self.can_run_git_action(cx) {
            return;
        }
        self.git_state.confirming_discard_path = None;
        self.session.update(cx, |vm, cx| {
            vm.model.begin_git_action();
            cx.notify();
        });
        cx.emit(InspectorEvent::SendCommand(cmd));
    }

    pub(super) fn stage_git_file(&mut self, path: String, cx: &mut Context<Self>) {
        self.dispatch_git_action(UiCommand::GitStageFile { path }, cx);
    }

    pub(super) fn unstage_git_file(&mut self, path: String, cx: &mut Context<Self>) {
        self.dispatch_git_action(UiCommand::GitUnstageFile { path }, cx);
    }

    pub(super) fn stage_all_git_files(&mut self, cx: &mut Context<Self>) {
        self.dispatch_git_action(UiCommand::GitStageAll, cx);
    }

    pub(super) fn unstage_all_git_files(&mut self, cx: &mut Context<Self>) {
        self.dispatch_git_action(UiCommand::GitUnstageAll, cx);
    }

    pub(super) fn request_discard_git_file(&mut self, path: String, cx: &mut Context<Self>) {
        if !self.can_run_git_action(cx) {
            return;
        }
        self.git_state.confirming_discard_path = Some(path);
        cx.notify();
    }

    pub(super) fn cancel_discard_git_file(&mut self, cx: &mut Context<Self>) {
        if self.git_state.confirming_discard_path.take().is_some() {
            cx.notify();
        }
    }

    pub(super) fn confirm_discard_git_file(&mut self, path: String, cx: &mut Context<Self>) {
        self.dispatch_git_action(UiCommand::GitDiscardFile { path }, cx);
    }

    pub(super) fn submit_git_commit(&mut self, cx: &mut Context<Self>) {
        if !self.can_run_git_action(cx) {
            return;
        }
        let has_staged = self
            .session
            .read(cx)
            .model
            .git_overview
            .as_ref()
            .is_some_and(|ov| ov.files.iter().any(|f| f.staged));
        let message = self
            .git_state
            .commit_message_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        if !has_staged || message.is_empty() {
            return;
        }
        self.git_state.commit_requested = true;
        self.dispatch_git_action(UiCommand::GitCommit { message }, cx);
    }

    pub(super) fn push_git_branch(&mut self, cx: &mut Context<Self>) {
        self.dispatch_git_action(UiCommand::GitPush, cx);
    }

    pub(super) fn dismiss_git_action_error(&mut self, cx: &mut Context<Self>) {
        self.session.update(cx, |vm, cx| {
            if vm.model.git_action_error.take().is_some() {
                vm.model.revisions.bump_git();
                cx.notify();
            }
        });
    }

    // --- Terminal tab actions ---

    pub(super) fn toggle_bg_jobs_expanded(&mut self, cx: &mut Context<Self>) {
        self.terminal_state.bg_jobs_expanded = !self.terminal_state.bg_jobs_expanded;
        cx.notify();
    }

    pub(super) fn clear_bg_job_output(&mut self, cx: &mut Context<Self>) {
        self.session.update(cx, |vm, cx| {
            vm.model.bg_job_output = None;
            vm.model.revisions.bump_terminal();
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
        self.sync_terminal_visibility(cx);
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
                (bg_running > 0).then(|| bg_running.to_string()),
                BadgeTone::Success,
            ),
        ]
    }

    fn render_header(&self, theme: &MedalTheme, cx: &Context<Self>) -> Div {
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

        let expand_btn = chrome::svg_icon_button(
            "inspector-expand",
            if self.expanded {
                IconName::Minimize2
            } else {
                IconName::Expand
            },
            ButtonVariant::Ghost,
            theme,
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.expanded = !this.expanded;
            cx.emit(InspectorEvent::Expand(this.expanded));
            cx.notify();
        }));

        let close_btn = chrome::svg_icon_button(
            "inspector-close-btn",
            IconName::X,
            ButtonVariant::Ghost,
            theme,
        )
        .on_click(cx.listener(|_this, _ev, _window, cx| {
            cx.emit(InspectorEvent::Close);
        }));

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
            .child(expand_btn)
            .child(close_btn)
    }

    fn render_tab_segment(
        &self,
        id: &'static str,
        tab: InspectorTab,
        badge_text: Option<&str>,
        badge_tone: BadgeTone,
        theme: &MedalTheme,
        cx: &Context<Self>,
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
        let tab_icon = match tab {
            InspectorTab::Changes => IconName::FileDiff,
            InspectorTab::Git => IconName::GitBranch,
            InspectorTab::Terminal => IconName::Terminal,
        };

        let mut segment = div()
            .id(id)
            .flex_auto()
            .min_w_0()
            .h(px(26.0))
            .px(px(5.0))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(4.0))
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
            .child(icons::icon_xs(tab_icon, text_color))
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

/// Interactive button with a leading crisp Lucide SVG icon and label matching [`chrome::button`].
pub(super) fn icon_label_button(
    id: impl Into<ElementId>,
    icon_name: IconName,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    size: ButtonSize,
    theme: &MedalTheme,
) -> Stateful<Div> {
    let icon_color = match variant {
        ButtonVariant::Primary | ButtonVariant::Danger => theme.text_inverse,
        ButtonVariant::Secondary => theme.text_primary,
        ButtonVariant::Ghost => theme.text_secondary,
    };
    let (height, pad_x, text_size, radius, icon_size) = match size {
        ButtonSize::Sm => (
            px(24.0),
            px(7.0),
            MedalTheme::text_xs(),
            MedalTheme::radius_sm(),
            px(icons::ICON_SIZE_XS),
        ),
        ButtonSize::Md => (
            px(30.0),
            MedalTheme::space_3(),
            MedalTheme::text_sm(),
            MedalTheme::radius_md(),
            px(icons::ICON_SIZE_SM),
        ),
        ButtonSize::Lg => (
            px(36.0),
            MedalTheme::space_4(),
            MedalTheme::text_md(),
            MedalTheme::radius_md(),
            px(icons::ICON_SIZE_MD),
        ),
    };
    let (bg, border, hover_bg, hover_text, hover_border, active_bg, weight) = match variant {
        ButtonVariant::Primary => (
            theme.accent,
            theme.accent,
            theme.accent_hover,
            theme.text_inverse,
            theme.accent_hover,
            theme.accent.opacity(0.86),
            FontWeight::SEMIBOLD,
        ),
        ButtonVariant::Secondary => (
            theme.bg_elevated,
            theme.border,
            theme.bg_surface_hover,
            theme.text_primary,
            theme.border_strong,
            theme.bg_surface_active,
            FontWeight::MEDIUM,
        ),
        ButtonVariant::Ghost => {
            let transparent = theme.bg_canvas.opacity(0.0);
            (
                transparent,
                transparent,
                theme.bg_surface_hover,
                theme.text_primary,
                transparent,
                theme.bg_surface_active,
                FontWeight::MEDIUM,
            )
        }
        ButtonVariant::Danger => (
            theme.danger,
            theme.danger,
            theme.danger.opacity(0.90),
            theme.text_inverse,
            theme.danger.opacity(0.90),
            theme.danger.opacity(0.80),
            FontWeight::SEMIBOLD,
        ),
    };
    let focus_border = theme.border_focus;

    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .h(height)
        .px(pad_x)
        .rounded(radius)
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_color(icon_color)
        .text_size(text_size)
        .font_weight(weight)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |s| {
            s.bg(hover_bg)
                .text_color(hover_text)
                .border_color(hover_border)
        })
        .active(move |s| s.bg(active_bg))
        .focus(move |s| s.border_color(focus_border))
        .child(icons::icon(icon_name, icon_size, icon_color))
        .child(label.into())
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

/// Disabled icon+label button matching [`icon_label_button`] dimensions.
pub(super) fn disabled_icon_label_button(
    icon_name: IconName,
    label: impl Into<SharedString>,
    size: ButtonSize,
    theme: &MedalTheme,
) -> Div {
    let (height, pad_x, text_size, radius, icon_size) = match size {
        ButtonSize::Sm => (
            px(24.0),
            px(7.0),
            MedalTheme::text_xs(),
            MedalTheme::radius_sm(),
            px(icons::ICON_SIZE_XS),
        ),
        ButtonSize::Md => (
            px(30.0),
            MedalTheme::space_3(),
            MedalTheme::text_sm(),
            MedalTheme::radius_md(),
            px(icons::ICON_SIZE_SM),
        ),
        ButtonSize::Lg => (
            px(36.0),
            MedalTheme::space_4(),
            MedalTheme::text_md(),
            MedalTheme::radius_md(),
            px(icons::ICON_SIZE_MD),
        ),
    };

    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap(px(4.0))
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
        .child(icons::icon(icon_name, icon_size, theme.text_muted))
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
    use medal_protocol::{PolicyMode, SessionId, ThinkingConfig, TurnId};

    use super::*;
    use crate::runtime::protocol::BridgeEvent;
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
                view.git_state().commit_message_input.clone(),
                view.git_state().pr_title_input.clone(),
                view.git_state().pr_base_input.clone(),
                view.git_state().pr_body_input.clone(),
                view.git_state().review_base_input.clone(),
                view.git_state().review_instructions_input.clone(),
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

    #[gpui::test]
    fn observe_session_gates_streaming_notifications_and_resets_on_hydration_generation(
        cx: &mut TestAppContext,
    ) {
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/ws"), cx));
        let inspector = cx.new(|cx| InspectorView::new(session.clone(), InspectorTab::Git, cx));

        let notify_count = Rc::new(RefCell::new(0usize));
        let counter = Rc::clone(&notify_count);
        let _obs = cx.update(|cx| {
            cx.observe(&inspector, move |_entity, _cx| {
                *counter.borrow_mut() += 1;
            })
        });

        // Prime active turn so subsequent streaming batches ONLY bump `revisions.streaming`.
        let turn_id = TurnId::new();
        cx.update(|cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::Agent(medal_protocol::AgentEvent::TurnStarted { turn_id }),
                    cx,
                );
            });
        });
        cx.run_until_parked();
        let after_turn_start = *notify_count.borrow();
        assert!(after_turn_start >= 1);

        // Emit 5 consecutive streaming chunks: InspectorView must NOT re-notify!
        for i in 0..5 {
            cx.update(|cx| {
                session.update(cx, |vm, cx| {
                    let _ = vm.apply_event(
                        BridgeEvent::StreamBatch {
                            turn_id,
                            text_delta: format!("chunk {i} "),
                            thinking_delta: String::new(),
                        },
                        cx,
                    );
                });
            });
        }
        cx.run_until_parked();
        assert_eq!(
            *notify_count.borrow(),
            after_turn_start,
            "streaming chunks must not trigger inspector redraws"
        );

        // Hide drawer: even Git updates should skip notify until drawer becomes visible again.
        cx.update(|cx| {
            inspector.update(cx, |view, cx| {
                view.set_drawer_visible(false, cx);
                view.toggle_branch_dropdown(cx);
                view.toggle_pr_form(cx);
                view.set_confirming_forget_restore(true, cx);
            });
        });
        cx.run_until_parked();
        let count_while_hidden = *notify_count.borrow();
        cx.update(|cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(BridgeEvent::GitBaseBranchDetected(Some("main".into())), cx);
            });
        });
        cx.run_until_parked();
        assert_eq!(
            *notify_count.borrow(),
            count_while_hidden,
            "hidden inspector drawer must suppress session notifications"
        );

        // Opening a new session in the same workspace bumps `hydration_generation` and resets
        // all local inspector state even while hidden.
        cx.update(|cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::SessionOpened {
                        session_id: SessionId::new(),
                        workspace_root: PathBuf::from("/tmp/ws"),
                        git_branch: Some("main".into()),
                        model_id: "claude-sonnet-5-6".into(),
                        provider_id: "anthropic".into(),
                        policy_mode: PolicyMode::Standard,
                        thinking: ThinkingConfig::disabled(),
                        sandbox_enabled: true,
                        provider_ready: true,
                        entries: Vec::new(),
                        pricing: None,
                        warnings: Vec::new(),
                    },
                    cx,
                );
            });
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let view = inspector.read(cx);
            assert!(!view.is_confirming_forget_restore());
            assert!(!view.git_state().branch_dropdown_open);
            assert_eq!(view.git_state().pr_form_mode, PrFormMode::Closed);
            assert!(view.git_state().selected_diff.is_none());
        });
    }

    fn seed_rich_inspector_session(session: &Entity<SessionViewModel>, cx: &mut App) {
        use crate::runtime::protocol::{
            BgJobView, GhAvailability, GitCommitEntry, GitFileChangeKind, GitFileEntry,
            GitOverviewView, PullRequestView,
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
    fn branch_dropdown_switches_closes_and_creates_new_branches(cx: &mut TestAppContext) {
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

        // Branch list starts collapsed to reclaim vertical space; clicking header opens it.
        assert!(vcx.debug_bounds("git-branch-dropdown-panel").is_none());
        let review_top_closed = vcx
            .debug_bounds("inspector-git-review-strip")
            .unwrap()
            .top();
        let toggle = vcx.debug_bounds("git-branch-dropdown-toggle").unwrap();
        vcx.simulate_click(toggle.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("git-branch-dropdown-panel").is_some());
        let review_top_open = vcx
            .debug_bounds("inspector-git-review-strip")
            .unwrap()
            .top();
        assert!(
            review_top_open > review_top_closed + px(80.0),
            "opening branch dropdown should shift content down ({review_top_closed:?} -> {review_top_open:?})"
        );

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

        // Switching closes the dropdown and reclaims vertical space; reopen to create a new branch.
        vcx.update(|_, cx| {
            let vm = session.read(cx);
            assert!(!vm.model.branch_pending);
            assert!(vm.model.branch_error.is_none());
            let view = inspector.read(cx);
            assert!(!view.git_state.switch_requested);
            assert!(!view.git_state.branch_dropdown_open);
        });
        let review_top_after_switch = vcx
            .debug_bounds("inspector-git-review-strip")
            .unwrap()
            .top();
        assert_eq!(
            review_top_after_switch, review_top_closed,
            "closing branch dropdown should restore vertical layout"
        );
        let toggle = vcx.debug_bounds("git-branch-dropdown-toggle").unwrap();
        vcx.simulate_click(toggle.center(), gpui::Modifiers::default());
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
                    ov.pr_state = crate::runtime::protocol::GhAvailability::NoPr;
                }
                vm.model.revisions.bump_git();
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
