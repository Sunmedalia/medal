//! Right-hand collapsible workspace inspector.

pub mod changes_tab;
pub mod context_tab;
mod file_tab;
pub mod git_tab;
mod pty;
pub mod terminal_tab;

use std::fmt;
use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, Context, Div, ElementId, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Render, ScrollHandle,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    div, px,
};

use crate::runtime::file_manager::{load_file_preview_blocking, normalize_posix_relative};
use crate::runtime::protocol::UiCommand;
use crate::state::SessionViewModel;
use crate::state::types::{ConfirmAction, InspectorTab, SessionRevisions};
use crate::theme::{MedalTheme, metrics};
use crate::ui::inspector::file_tab::FilePreviewTabState;
use crate::ui::sidebar_files::icon_for_file_path;
use crate::ui::titlebar::truncate_label;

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
    /// Insert an `@relative/path` mention into the chat composer from a File Preview tab.
    ReferencePathInChat {
        /// Absolute file path.
        path: PathBuf,
        /// Workspace-relative POSIX path.
        relative_path: String,
    },
    /// Attach a workspace file (such as an image) directly to the chat composer.
    AttachFile(PathBuf),
    /// Reveal a file in the operating system's native file manager.
    RevealInFileManager(PathBuf),
}

/// Kind of dynamic tab open inside the Codex-style right inspector drawer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorPaneKind {
    /// Empty "New Tab" launcher showing selectable Changes, Git, and Terminal cards.
    Launcher,
    /// Workspace file changes & unified diff preview / restore.
    Changes,
    /// Git working-tree status, commit history, GitHub PR status/creation, and AI code review.
    Git,
    /// Interactive PTY shell and session background shell jobs.
    Terminal,
    /// Read-only syntax-highlighted file preview opened from the sidebar file manager.
    FilePreview,
}

impl InspectorPaneKind {
    /// Convert a concrete pane kind to its matching [`InspectorTab`], returning `None` for the
    /// launcher and read-only file preview tabs.
    pub const fn as_inspector_tab(self) -> Option<InspectorTab> {
        match self {
            Self::Launcher | Self::FilePreview => None,
            Self::Changes => Some(InspectorTab::Changes),
            Self::Git => Some(InspectorTab::Git),
            Self::Terminal => Some(InspectorTab::Terminal),
        }
    }

    /// Map an [`InspectorTab`] to its matching [`InspectorPaneKind`].
    pub const fn from_inspector_tab(tab: InspectorTab) -> Self {
        match tab {
            InspectorTab::Changes => Self::Changes,
            InspectorTab::Git => Self::Git,
            InspectorTab::Terminal => Self::Terminal,
        }
    }
}

struct InspectorPaneTab {
    id: u64,
    kind: InspectorPaneKind,
    terminal_state: Option<TerminalTabState>,
    file_preview: Option<FilePreviewTabState>,
}

/// Right-hand collapsible workspace inspector.
#[allow(clippy::struct_excessive_bools)]
pub struct InspectorView {
    session: Entity<SessionViewModel>,
    active_tab: InspectorTab,
    tabs: Vec<InspectorPaneTab>,
    active_pane_id: u64,
    next_pane_id: u64,
    tabs_scroll: ScrollHandle,
    drawer_visible: bool,
    width: f32,
    expanded: bool,

    confirming_forget_restore: bool,
    changes_diff_expanded: bool,
    bg_jobs_expanded: bool,
    file_previews_stale: bool,
    last_hydration_generation: u64,
    last_revisions: SessionRevisions,
    last_is_busy: bool,
    git_state: GitTabState,
    session_subscription: Subscription,
    _editor_subscriptions: Vec<Subscription>,
}

impl fmt::Debug for InspectorView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InspectorView")
            .field("active_tab", &self.active_tab)
            .field("active_pane_id", &self.active_pane_id)
            .field("tab_count", &self.tabs.len())
            .field("drawer_visible", &self.drawer_visible)
            .field("width", &self.width)
            .field("confirming_forget_restore", &self.confirming_forget_restore)
            .field("git_sub_section", &self.git_state.sub_section)
            .field("git_review_scope", &self.git_state.review_scope)
            .field("bg_jobs_expanded", &self.bg_jobs_expanded)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<InspectorEvent> for InspectorView {}

impl InspectorView {
    /// Construct a new [`InspectorView`] bound to `session` and initialized with one concrete tab.
    pub fn new(
        session: Entity<SessionViewModel>,
        active_tab: InspectorTab,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_initial_kind(
            session,
            InspectorPaneKind::from_inspector_tab(active_tab),
            active_tab,
            cx,
        )
    }

    /// Construct a new [`InspectorView`] starting on a clean Codex-style "New Tab" launcher so
    /// Changes, Git, and Terminal are opened on demand rather than permanently mounted.
    pub fn new_launcher(session: Entity<SessionViewModel>, cx: &mut Context<Self>) -> Self {
        Self::new_with_initial_kind(
            session,
            InspectorPaneKind::Launcher,
            InspectorTab::Changes,
            cx,
        )
    }

    fn new_with_initial_kind(
        session: Entity<SessionViewModel>,
        initial_kind: InspectorPaneKind,
        active_tab: InspectorTab,
        cx: &mut Context<Self>,
    ) -> Self {
        let git_state = GitTabState::new(cx);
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
        let initial_tab = InspectorPaneTab {
            id: 1,
            kind: initial_kind,
            terminal_state: (initial_kind == InspectorPaneKind::Terminal)
                .then(TerminalTabState::default),
            file_preview: None,
        };

        Self {
            session,
            active_tab,
            tabs: vec![initial_tab],
            active_pane_id: 1,
            next_pane_id: 2,
            tabs_scroll: ScrollHandle::new(),
            drawer_visible: true,
            width: metrics::INSPECTOR_DEFAULT_WIDTH,
            expanded: false,

            confirming_forget_restore: false,
            changes_diff_expanded: false,
            bg_jobs_expanded: false,
            file_previews_stale: false,
            last_hydration_generation,
            last_revisions,
            last_is_busy,
            git_state,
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

    #[allow(clippy::too_many_lines)]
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

            let relevant_rev_changed = match this.active_pane_kind() {
                InspectorPaneKind::Launcher => {
                    revs.changes != prev.changes
                        || revs.git != prev.git
                        || revs.terminal != prev.terminal
                        || revs.header != prev.header
                        || revs.context != prev.context
                        || busy_changed
                }
                InspectorPaneKind::Changes => {
                    revs.changes != prev.changes
                        || revs.header != prev.header
                        || revs.context != prev.context
                        || busy_changed
                }
                InspectorPaneKind::Git => {
                    revs.git != prev.git
                        || pr_form_changed
                        || revs.header != prev.header
                        || revs.context != prev.context
                        || busy_changed
                }
                InspectorPaneKind::Terminal => {
                    revs.terminal != prev.terminal
                        || revs.header != prev.header
                        || revs.context != prev.context
                        || busy_changed
                }
                InspectorPaneKind::FilePreview => false,
            };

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
            self.close_all_file_previews();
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
            if std::mem::take(&mut self.file_previews_stale) {
                self.reload_open_file_previews(cx);
            }
            cx.notify();
        }
    }

    /// Return whether the inspector drawer is currently visible.
    pub(super) const fn is_drawer_visible(&self) -> bool {
        self.drawer_visible
    }

    fn sync_terminal_visibility(&self, cx: &App) {
        for tab in &self.tabs {
            if let Some(ts) = &tab.terminal_state {
                ts.set_visible(self.drawer_visible && tab.id == self.active_pane_id, cx);
            }
        }
    }

    fn alloc_pane_id(&mut self) -> u64 {
        let id = self.next_pane_id;
        self.next_pane_id = self.next_pane_id.saturating_add(1);
        id
    }

    /// Identifier of the currently active pane tab.
    const fn active_pane_id(&self) -> u64 {
        self.active_pane_id
    }

    /// Kind of the currently active pane tab (including [`InspectorPaneKind::Launcher`]).
    pub fn active_pane_kind(&self) -> InspectorPaneKind {
        self.tabs
            .iter()
            .find(|tab| tab.id == self.active_pane_id)
            .map_or(InspectorPaneKind::Launcher, |tab| tab.kind)
    }

    /// Number of open tabs in the inspector tab strip.
    pub fn open_tab_count(&self) -> usize {
        self.tabs.len()
    }

    fn terminal_state_mut(&mut self, pane_id: u64) -> Option<&mut TerminalTabState> {
        self.tabs
            .iter_mut()
            .find(|tab| tab.id == pane_id)
            .and_then(|tab| tab.terminal_state.as_mut())
    }

    const fn is_bg_jobs_expanded(&self) -> bool {
        self.bg_jobs_expanded
    }

    /// Open a fresh "New Tab" launcher tab (or activate an already-open launcher tab).
    pub fn open_new_tab(&mut self, cx: &mut Context<Self>) {
        if let Some(existing) = self
            .tabs
            .iter()
            .find(|tab| tab.kind == InspectorPaneKind::Launcher)
        {
            self.active_pane_id = existing.id;
            self.sync_terminal_visibility(cx);
            cx.notify();
            return;
        }
        let id = self.alloc_pane_id();
        self.tabs.push(InspectorPaneTab {
            id,
            kind: InspectorPaneKind::Launcher,
            terminal_state: None,
            file_preview: None,
        });
        self.active_pane_id = id;
        self.confirming_forget_restore = false;
        self.sync_terminal_visibility(cx);
        self.scroll_active_tab_into_view();
        cx.notify();
    }

    fn scroll_active_tab_into_view(&self) {
        let mut child_idx = 0usize;
        let tab_count = self.tabs.len();
        for (idx, tab) in self.tabs.iter().enumerate() {
            let active = tab.id == self.active_pane_id;
            if active {
                self.tabs_scroll.scroll_to_item(child_idx);
                return;
            }
            child_idx += 1;
            let next_active = self
                .tabs
                .get(idx + 1)
                .is_some_and(|next| next.id == self.active_pane_id);
            if idx + 1 < tab_count && !next_active {
                child_idx += 1;
            }
        }
    }

    fn activate_tab_side_effects(
        &self,
        tab: InspectorTab,
        emit_tab_changed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.session
            .update(cx, |session, cx| session.set_inspector_tab(tab, cx));
        if emit_tab_changed {
            cx.emit(InspectorEvent::TabChanged(tab));
        }
        match tab {
            InspectorTab::Git => {
                cx.emit(InspectorEvent::SendCommand(UiCommand::RefreshGitOverview));
            }
            InspectorTab::Terminal => {
                cx.emit(InspectorEvent::SendCommand(UiCommand::RefreshBgJobs));
                self.focus_terminal(window, cx);
            }
            InspectorTab::Changes => {}
        }
    }

    /// Activate or open a concrete [`InspectorTab`] pane, returning whether the active tab changed.
    fn activate_or_open_kind(&mut self, tab: InspectorTab, allow_new_terminal: bool) -> bool {
        let target_kind = InspectorPaneKind::from_inspector_tab(tab);
        let prev_active_id = self.active_pane_id;
        let prev_kind = self.active_pane_kind();

        if prev_kind == InspectorPaneKind::Launcher {
            // For Changes/Git, deduplicate against an already-open tab of the same kind.
            if !matches!(target_kind, InspectorPaneKind::Terminal)
                && let Some(existing_id) = self
                    .tabs
                    .iter()
                    .find(|t| t.kind == target_kind)
                    .map(|t| t.id)
            {
                self.tabs.retain(|t| t.id != prev_active_id);
                self.active_pane_id = existing_id;
            } else if let Some(active) = self.tabs.iter_mut().find(|t| t.id == prev_active_id) {
                active.kind = target_kind;
                active.terminal_state =
                    (target_kind == InspectorPaneKind::Terminal).then(TerminalTabState::default);
                active.file_preview = None;
            }
        } else if !allow_new_terminal
            && let Some(existing_id) = self
                .tabs
                .iter()
                .find(|t| t.kind == target_kind)
                .map(|t| t.id)
        {
            self.active_pane_id = existing_id;
        } else {
            let id = self.alloc_pane_id();
            self.tabs.push(InspectorPaneTab {
                id,
                kind: target_kind,
                terminal_state: (target_kind == InspectorPaneKind::Terminal)
                    .then(TerminalTabState::default),
                file_preview: None,
            });
            self.active_pane_id = id;
        }

        let changed = self.active_tab != tab
            || self.active_pane_id != prev_active_id
            || prev_kind != target_kind;
        self.active_tab = tab;
        changed
    }

    /// Programmatically switch to (or open) an inspector tab without re-emitting
    /// [`InspectorEvent::TabChanged`].
    pub fn set_tab(&mut self, tab: InspectorTab, cx: &mut Context<Self>) {
        if self.activate_or_open_kind(tab, false) {
            self.confirming_forget_restore = false;
            self.sync_terminal_visibility(cx);
            cx.notify();
        }
    }

    /// Open (or reuse) a read-only syntax-highlighted File Preview tab for `path`.
    pub fn open_file_preview(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let workspace_root = self.session.read(cx).model.workspace_root.clone();
        let relative_path = path.strip_prefix(&workspace_root).map_or_else(
            |_| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("File")
                    .to_owned()
            },
            normalize_posix_relative,
        );

        let (pane_id, load_gen) = if let Some(existing) = self
            .tabs
            .iter_mut()
            .find(|t| t.kind == InspectorPaneKind::FilePreview)
        {
            let load_gen = if let Some(fp) = existing.file_preview.as_mut() {
                if fp.path == path {
                    fp.begin_reload_in_place()
                } else {
                    fp.reset_for_path(path.clone(), relative_path)
                }
            } else {
                existing.file_preview = Some(FilePreviewTabState::new(path.clone(), relative_path));
                1
            };
            (existing.id, load_gen)
        } else if self.active_pane_kind() == InspectorPaneKind::Launcher
            && let Some(active) = self.tabs.iter_mut().find(|t| t.id == self.active_pane_id)
        {
            active.kind = InspectorPaneKind::FilePreview;
            active.terminal_state = None;
            active.file_preview = Some(FilePreviewTabState::new(path.clone(), relative_path));
            (active.id, 1)
        } else {
            let id = self.alloc_pane_id();
            self.tabs.push(InspectorPaneTab {
                id,
                kind: InspectorPaneKind::FilePreview,
                terminal_state: None,
                file_preview: Some(FilePreviewTabState::new(path.clone(), relative_path)),
            });
            (id, 1)
        };

        self.active_pane_id = pane_id;
        self.confirming_forget_restore = false;
        self.sync_terminal_visibility(cx);
        self.scroll_active_tab_into_view();
        Self::spawn_file_preview_load(pane_id, load_gen, workspace_root, path, cx);
        cx.notify();
    }

    /// Reload a specific File Preview tab from disk, clearing prior errors/content.
    pub(super) fn reload_file_preview(&mut self, pane_id: u64, cx: &mut Context<Self>) {
        let workspace_root = self.session.read(cx).model.workspace_root.clone();
        let Some((path, load_gen)) = self
            .tabs
            .iter_mut()
            .find(|t| t.id == pane_id && t.kind == InspectorPaneKind::FilePreview)
            .and_then(|t| t.file_preview.as_mut())
            .map(|fp| {
                let p = fp.path.clone();
                let rel = fp.relative_path.clone();
                let load_gen = fp.reset_for_path(p.clone(), rel);
                (p, load_gen)
            })
        else {
            return;
        };
        Self::spawn_file_preview_load(pane_id, load_gen, workspace_root, path, cx);
        cx.notify();
    }

    /// Reload a specific File Preview tab in place without flashing loading state or resetting
    /// the user's scroll position.
    pub(super) fn reload_file_preview_in_place(&mut self, pane_id: u64, cx: &mut Context<Self>) {
        let workspace_root = self.session.read(cx).model.workspace_root.clone();
        let Some((path, load_gen)) = self
            .tabs
            .iter_mut()
            .find(|t| t.id == pane_id && t.kind == InspectorPaneKind::FilePreview)
            .and_then(|t| t.file_preview.as_mut())
            .map(|fp| (fp.path.clone(), fp.begin_reload_in_place()))
        else {
            return;
        };
        Self::spawn_file_preview_load(pane_id, load_gen, workspace_root, path, cx);
        cx.notify();
    }

    /// Reload any currently open File Preview tabs in place after workspace edits or branch
    /// switches, preserving scroll position and avoiding flashes when content is unchanged.
    ///
    /// When the inspector drawer is hidden, marks open previews stale so they reload automatically
    /// as soon as the drawer is reopened.
    pub fn reload_open_file_previews(&mut self, cx: &mut Context<Self>) {
        let preview_ids: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| t.kind == InspectorPaneKind::FilePreview)
            .map(|t| t.id)
            .collect();
        if preview_ids.is_empty() {
            self.file_previews_stale = false;
            return;
        }
        if !self.drawer_visible {
            self.file_previews_stale = true;
            return;
        }
        self.file_previews_stale = false;
        for id in preview_ids {
            self.reload_file_preview_in_place(id, cx);
        }
    }

    /// Update any open File Preview tab whose file (or parent folder) was renamed.
    pub fn handle_file_renamed(
        &mut self,
        old_path: &Path,
        new_path: &Path,
        cx: &mut Context<Self>,
    ) {
        let workspace_root = self.session.read(cx).model.workspace_root.clone();
        let mut to_reload = Vec::new();
        for tab in &mut self.tabs {
            if let Some(fp) = &mut tab.file_preview {
                let updated = if fp.path == old_path {
                    Some(new_path.to_path_buf())
                } else {
                    fp.path
                        .strip_prefix(old_path)
                        .ok()
                        .map(|suffix| new_path.join(suffix))
                };
                if let Some(next_path) = updated {
                    fp.relative_path = next_path.strip_prefix(&workspace_root).map_or_else(
                        |_| {
                            next_path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("File")
                                .to_owned()
                        },
                        normalize_posix_relative,
                    );
                    fp.path = next_path;
                    to_reload.push(tab.id);
                }
            }
        }
        for id in to_reload {
            self.reload_file_preview_in_place(id, cx);
        }
    }

    /// Close any open File Preview tab whose file (or parent folder) was deleted.
    pub fn handle_path_deleted(&mut self, deleted_path: &Path, cx: &mut Context<Self>) {
        let before = self.tabs.len();
        self.tabs.retain(|tab| {
            tab.file_preview
                .as_ref()
                .is_none_or(|fp| fp.path != deleted_path && !fp.path.starts_with(deleted_path))
        });
        if self.tabs.len() == before {
            return;
        }
        self.ensure_valid_active_pane();
        self.sync_terminal_visibility(cx);
        cx.notify();
    }

    fn file_preview_state(&self, pane_id: u64) -> Option<&FilePreviewTabState> {
        self.tabs
            .iter()
            .find(|t| t.id == pane_id)
            .and_then(|t| t.file_preview.as_ref())
    }

    fn file_preview_state_mut(&mut self, pane_id: u64) -> Option<&mut FilePreviewTabState> {
        self.tabs
            .iter_mut()
            .find(|t| t.id == pane_id)
            .and_then(|t| t.file_preview.as_mut())
    }

    fn close_all_file_previews(&mut self) {
        self.file_previews_stale = false;
        self.tabs
            .retain(|tab| tab.kind != InspectorPaneKind::FilePreview);
        self.ensure_valid_active_pane();
    }

    fn ensure_valid_active_pane(&mut self) {
        if self.tabs.is_empty() {
            let fresh_id = self.alloc_pane_id();
            self.tabs.push(InspectorPaneTab {
                id: fresh_id,
                kind: InspectorPaneKind::Launcher,
                terminal_state: None,
                file_preview: None,
            });
            self.active_pane_id = fresh_id;
        } else if !self.tabs.iter().any(|t| t.id == self.active_pane_id) {
            self.active_pane_id = self.tabs[0].id;
            if let Some(tab) = self.tabs[0].kind.as_inspector_tab() {
                self.active_tab = tab;
            }
        }
    }

    fn spawn_file_preview_load(
        pane_id: u64,
        load_gen: u64,
        workspace_root: PathBuf,
        path: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let task = cx
            .background_executor()
            .spawn(async move { load_file_preview_blocking(&workspace_root, &path) });
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |this, cx| {
                if let Some(fp) = this
                    .tabs
                    .iter_mut()
                    .find(|t| t.id == pane_id && t.kind == InspectorPaneKind::FilePreview)
                    .and_then(|t| t.file_preview.as_mut())
                {
                    fp.apply_loaded(load_gen, result);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn close_terminal(&mut self, cx: &mut Context<Self>) {
        for tab in &mut self.tabs {
            if let Some(ts) = &mut tab.terminal_state {
                ts.close(cx);
            }
        }
    }

    pub(crate) fn focus_terminal(&self, window: &mut Window, cx: &App) {
        if let Some(shell) = self
            .tabs
            .iter()
            .find(|tab| tab.id == self.active_pane_id)
            .and_then(|tab| tab.terminal_state.as_ref())
            .and_then(|ts| ts.shell.as_ref())
        {
            shell.read(cx).focus(window);
        }
    }

    /// Return `true` if any editor input or embedded terminal inside the inspector currently holds
    /// window focus.
    pub fn has_focused_editor(&self, window: &Window, cx: &App) -> bool {
        self.tabs.iter().any(|tab| {
            tab.terminal_state
                .as_ref()
                .is_some_and(|ts| ts.is_focused(window, cx))
        }) || self.git_state.has_focused_editor(window, cx)
    }

    pub(crate) fn collapse(&mut self, cx: &mut Context<Self>) {
        self.expanded = false;
        cx.notify();
    }

    /// Currently active concrete inspector tab (retains last concrete tab when on the launcher).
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
        self.tabs.iter().any(|tab| {
            tab.terminal_state
                .as_ref()
                .is_some_and(|ts| ts.has_composing_editor(cx))
        }) || self.git_state.has_composing_editor(cx)
    }

    pub(super) fn session(&self) -> &Entity<SessionViewModel> {
        &self.session
    }

    const fn git_state(&self) -> &GitTabState {
        &self.git_state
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
        self.bg_jobs_expanded = !self.bg_jobs_expanded;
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

    #[cfg(test)]
    fn select_tab_from_ui(&mut self, tab: InspectorTab, cx: &mut Context<Self>) {
        if !self.activate_or_open_kind(tab, false) {
            return;
        }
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

    fn launch_option_from_launcher(
        &mut self,
        tab: InspectorTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let allow_new_terminal = tab == InspectorTab::Terminal;
        if !self.activate_or_open_kind(tab, allow_new_terminal) {
            return;
        }
        self.confirming_forget_restore = false;
        self.sync_terminal_visibility(cx);
        self.scroll_active_tab_into_view();
        self.activate_tab_side_effects(tab, true, window, cx);
        cx.notify();
    }

    fn select_pane_tab(&mut self, pane_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(kind) = self.tabs.iter().find(|t| t.id == pane_id).map(|t| t.kind) else {
            return;
        };
        if self.active_pane_id == pane_id {
            if kind == InspectorPaneKind::Terminal {
                self.focus_terminal(window, cx);
            }
            return;
        }
        self.active_pane_id = pane_id;
        self.confirming_forget_restore = false;
        self.sync_terminal_visibility(cx);
        self.scroll_active_tab_into_view();
        if let Some(tab) = kind.as_inspector_tab() {
            let tab_changed = self.active_tab != tab;
            self.active_tab = tab;
            self.activate_tab_side_effects(tab, tab_changed, window, cx);
        }
        cx.notify();
    }

    fn close_pane_tab(&mut self, pane_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(idx) = self.tabs.iter().position(|t| t.id == pane_id) else {
            return;
        };
        // Closing the lone "New Tab" launcher dismisses the right panel cleanly.
        if self.tabs.len() == 1 && self.tabs[0].kind == InspectorPaneKind::Launcher {
            cx.emit(InspectorEvent::Close);
            return;
        }
        let was_active = self.active_pane_id == pane_id;
        let mut removed = self.tabs.remove(idx);
        if let Some(ts) = &mut removed.terminal_state {
            ts.close(cx);
        }

        let mut activated_tab = None;
        if self.tabs.is_empty() {
            let fresh_id = self.alloc_pane_id();
            self.tabs.push(InspectorPaneTab {
                id: fresh_id,
                kind: InspectorPaneKind::Launcher,
                terminal_state: None,
                file_preview: None,
            });
            self.active_pane_id = fresh_id;
        } else if was_active {
            let next_idx = idx.saturating_sub(1).min(self.tabs.len() - 1);
            let next = &self.tabs[next_idx];
            self.active_pane_id = next.id;
            if let Some(tab) = next.kind.as_inspector_tab() {
                self.active_tab = tab;
                activated_tab = Some(tab);
            }
        }

        self.confirming_forget_restore = false;
        self.sync_terminal_visibility(cx);
        self.scroll_active_tab_into_view();
        if let Some(tab) = activated_tab {
            self.activate_tab_side_effects(tab, true, window, cx);
        } else if self.active_pane_kind() == InspectorPaneKind::Terminal {
            self.focus_terminal(window, cx);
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

    fn pane_tab_label(&self, tab: &InspectorPaneTab, cx: &App) -> String {
        match tab.kind {
            InspectorPaneKind::Launcher => "New Tab".to_owned(),
            InspectorPaneKind::Changes => "Changes".to_owned(),
            InspectorPaneKind::Git => "Git".to_owned(),
            InspectorPaneKind::Terminal => {
                if let Some(osc) = tab
                    .terminal_state
                    .as_ref()
                    .and_then(|ts| ts.title(cx))
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                {
                    return truncate_label(&osc, 24);
                }
                let root = &self.session.read(cx).model.workspace_root;
                root.file_name()
                    .and_then(|n| n.to_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| "Terminal".to_owned(), |name| truncate_label(name, 24))
            }
            InspectorPaneKind::FilePreview => tab
                .file_preview
                .as_ref()
                .and_then(|fp| fp.path.file_name().and_then(|n| n.to_str()))
                .map_or_else(|| "File".to_owned(), |name| truncate_label(name, 24)),
        }
    }

    fn render_header(&self, theme: &MedalTheme, cx: &Context<Self>) -> Div {
        let badges = self.collect_tab_badges(cx);

        let mut tabs_scroll = div()
            .id("inspector-tabs-scroll")
            .track_scroll(&self.tabs_scroll)
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(2.0))
            .overflow_x_scroll();

        let tab_count = self.tabs.len();
        for (idx, tab) in self.tabs.iter().enumerate() {
            let active = tab.id == self.active_pane_id;
            let (badge, tone) = match tab.kind {
                InspectorPaneKind::Changes => (badges[0].0.as_deref(), badges[0].1),
                InspectorPaneKind::Git => (badges[1].0.as_deref(), badges[1].1),
                InspectorPaneKind::Terminal => (badges[2].0.as_deref(), badges[2].1),
                InspectorPaneKind::Launcher | InspectorPaneKind::FilePreview => {
                    (None, BadgeTone::Neutral)
                }
            };
            tabs_scroll =
                tabs_scroll.child(self.render_pane_tab(tab, active, badge, tone, theme, cx));

            let next_active = self
                .tabs
                .get(idx + 1)
                .is_some_and(|next| next.id == self.active_pane_id);
            if idx + 1 < tab_count && !active && !next_active {
                tabs_scroll = tabs_scroll.child(
                    div()
                        .w(px(1.0))
                        .h(px(14.0))
                        .flex_shrink_0()
                        .bg(theme.border_subtle),
                );
            }
        }

        let new_tab_btn = chrome::svg_icon_button_sized(
            "inspector-new-tab",
            IconName::Plus,
            px(14.0),
            ButtonVariant::Ghost,
            theme,
        )
        .debug_selector(|| "inspector-new-tab".into())
        .w(px(26.0))
        .h(px(26.0))
        .flex_shrink_0()
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.open_new_tab(cx);
        }));

        let tabs_row = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(2.0))
            .overflow_hidden()
            .child(tabs_scroll)
            .child(new_tab_btn);

        let expand_btn = chrome::svg_icon_button_sized(
            "inspector-expand",
            if self.expanded {
                IconName::Minimize2
            } else {
                IconName::Expand
            },
            px(14.0),
            ButtonVariant::Ghost,
            theme,
        )
        .debug_selector(|| "inspector-expand".into())
        .w(px(26.0))
        .h(px(26.0))
        .flex_shrink_0()
        .on_click(cx.listener(|this, _, _, cx| {
            this.expanded = !this.expanded;
            cx.emit(InspectorEvent::Expand(this.expanded));
            cx.notify();
        }));

        div()
            .w_full()
            .h(px(38.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(4.0))
            .px(px(6.0))
            .bg(theme.bg_canvas)
            .border_b_1()
            .border_color(theme.border_subtle)
            .child(tabs_row)
            .child(expand_btn)
    }

    #[allow(clippy::too_many_lines)]
    fn render_pane_tab(
        &self,
        tab: &InspectorPaneTab,
        active: bool,
        badge_text: Option<&str>,
        badge_tone: BadgeTone,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let pane_id = tab.id;
        let active_fill = if theme.is_dark {
            theme.bg_elevated
        } else {
            theme.bg_sidebar
        };
        let bg = if active {
            active_fill
        } else {
            theme.bg_canvas.opacity(0.0)
        };
        let border = if active {
            theme.border_subtle
        } else {
            theme.bg_canvas.opacity(0.0)
        };
        let text_color = if active {
            theme.text_primary
        } else {
            theme.text_secondary
        };
        let icon_color = if active {
            theme.text_primary
        } else {
            theme.text_muted
        };
        let hover_bg = if active {
            active_fill
        } else {
            theme.bg_surface_hover
        };
        let hover_text = theme.text_primary;
        let close_hover_bg = theme.bg_surface_active;
        let close_icon_color = theme.text_muted;

        let tab_icon = match tab.kind {
            InspectorPaneKind::Launcher => IconName::Plus,
            InspectorPaneKind::Changes => IconName::FileDiff,
            InspectorPaneKind::Git => IconName::GitBranch,
            InspectorPaneKind::Terminal => IconName::Terminal,
            InspectorPaneKind::FilePreview => tab
                .file_preview
                .as_ref()
                .map_or(IconName::File, |fp| icon_for_file_path(&fp.path)),
        };
        let label = self.pane_tab_label(tab, cx);

        let mut close_btn = div()
            .id(("inspector-tab-close", pane_id))
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(18.0))
            .rounded(px(4.0))
            .cursor_pointer()
            .hover(move |s| s.bg(close_hover_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _ev, window, cx| {
                cx.stop_propagation();
                this.close_pane_tab(pane_id, window, cx);
            }))
            .child(icons::icon(IconName::X, px(11.0), close_icon_color));
        if active {
            close_btn = close_btn.debug_selector(|| "inspector-active-tab-close".into());
        }

        let mut pill = div()
            .id(("inspector-pane-tab", pane_id))
            .debug_selector(move || format!("inspector-pane-tab-{pane_id}"))
            .flex_1()
            .min_w(px(72.0))
            .max_w(px(196.0))
            .h(px(28.0))
            .px(px(8.0))
            .flex()
            .items_center()
            .gap(px(5.0))
            .overflow_hidden()
            .rounded(px(8.0))
            .bg(bg)
            .border_1()
            .border_color(border)
            .text_color(text_color)
            .text_size(MedalTheme::text_xs())
            .font_weight(if active {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            })
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(hover_text))
            .on_click(cx.listener(move |this, _ev, window, cx| {
                this.select_pane_tab(pane_id, window, cx);
            }))
            .child(
                div()
                    .flex_shrink_0()
                    .child(icons::icon(tab_icon, px(13.0), icon_color)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(SharedString::from(label)),
            );

        if let Some(count) = badge_text {
            let effective_tone = if active {
                badge_tone
            } else {
                BadgeTone::Neutral
            };
            pill = pill.child(render_compact_tab_badge(count, effective_tone, theme));
        }

        pill.child(close_btn)
    }

    #[allow(clippy::too_many_lines)]
    fn render_launcher_tab(&self, theme: &MedalTheme, cx: &Context<Self>) -> AnyElement {
        let badges = self.collect_tab_badges(cx);
        let cards = [
            (
                "inspector-launch-changes",
                InspectorTab::Changes,
                IconName::FileDiff,
                "Changes",
                badges[0].0.as_deref(),
                badges[0].1,
            ),
            (
                "inspector-launch-git",
                InspectorTab::Git,
                IconName::GitBranch,
                "Git",
                badges[1].0.as_deref(),
                badges[1].1,
            ),
            (
                "inspector-launch-terminal",
                InspectorTab::Terminal,
                IconName::Terminal,
                "Terminal",
                badges[2].0.as_deref(),
                badges[2].1,
            ),
        ];

        let card_bg = if theme.is_dark {
            theme.bg_elevated
        } else {
            theme.bg_sidebar
        };
        let card_hover = theme.bg_surface_hover;
        let card_active = theme.bg_surface_active;
        let border_subtle = theme.border_subtle;
        let border_hover = theme.border;

        let mut grid = div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_start()
            .gap(px(10.0));

        for (id, tab, icon_name, label, badge_text, badge_tone) in cards {
            let mut top_row = div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(icons::icon(icon_name, px(16.0), theme.text_secondary));

            if let Some(count) = badge_text {
                top_row = top_row.child(render_compact_tab_badge(count, badge_tone, theme));
            }

            grid = grid.child(
                div()
                    .id(id)
                    .debug_selector(move || id.to_owned())
                    .flex_1()
                    .min_w(px(84.0))
                    .max_w(px(148.0))
                    .h(px(86.0))
                    .p(px(14.0))
                    .rounded(px(12.0))
                    .bg(card_bg)
                    .border_1()
                    .border_color(border_subtle)
                    .cursor_pointer()
                    .flex()
                    .flex_col()
                    .justify_between()
                    .items_start()
                    .hover(move |s| s.bg(card_hover).border_color(border_hover))
                    .active(move |s| s.bg(card_active))
                    .on_click(cx.listener(move |this, _ev, window, cx| {
                        this.launch_option_from_launcher(tab, window, cx);
                    }))
                    .child(top_row)
                    .child(
                        div()
                            .w_full()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(MedalTheme::text_sm())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_primary)
                            .child(label),
                    ),
            );
        }

        div()
            .id("inspector-launcher-view")
            .debug_selector(|| "inspector-launcher-view".into())
            .size_full()
            .bg(theme.bg_canvas)
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .px(px(24.0))
            .pb(px(56.0))
            .child(
                div()
                    .w_full()
                    .max_w(px(464.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .child(
                        div()
                            .text_size(MedalTheme::text_xs())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child("Open"),
                    )
                    .child(grid),
            )
            .into_any_element()
    }
}

impl Render for InspectorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
        let header = self.render_header(&theme, cx);
        let active_id = self.active_pane_id;
        let active_kind = self.active_pane_kind();
        let body = match active_kind {
            InspectorPaneKind::Launcher => self.render_launcher_tab(&theme, cx),
            InspectorPaneKind::Changes => changes_tab::render_changes_tab(self, &theme, cx),
            InspectorPaneKind::Git => git_tab::render_git_tab(self, &theme, cx),
            InspectorPaneKind::Terminal => {
                terminal_tab::render_terminal_tab(self, active_id, &theme, window, cx)
            }
            InspectorPaneKind::FilePreview => {
                file_tab::render_file_preview_tab(self, active_id, &theme, cx)
            }
        };

        let drawer_bg = match active_kind {
            InspectorPaneKind::Launcher
            | InspectorPaneKind::Terminal
            | InspectorPaneKind::FilePreview => theme.bg_canvas,
            InspectorPaneKind::Changes | InspectorPaneKind::Git => theme.bg_sidebar,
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
            .bg(drawer_bg)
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

    #[gpui::test]
    fn codex_style_launcher_opens_dynamic_tabs_multiple_terminals_and_closes_cleanly(
        cx: &mut TestAppContext,
    ) {
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/ws"), cx));
        let emitted: Rc<RefCell<Vec<InspectorEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_clone = Rc::clone(&emitted);

        let (inspector, vcx) = cx.add_window_view(|_window, cx| {
            let view = InspectorView::new_launcher(session.clone(), cx);
            let entity = cx.entity();
            cx.subscribe(&entity, move |_this, _emitter, ev: &InspectorEvent, _cx| {
                emitted_clone.borrow_mut().push(ev.clone());
            })
            .detach();
            view
        });
        vcx.run_until_parked();

        // Starts on the New Tab launcher with all three selectable option cards visible.
        inspector.read_with(vcx, |view, _| {
            assert_eq!(view.active_pane_kind(), InspectorPaneKind::Launcher);
            assert_eq!(view.open_tab_count(), 1);
        });
        assert!(vcx.debug_bounds("inspector-launcher-view").is_some());
        let launch_git = vcx.debug_bounds("inspector-launch-git").unwrap();
        assert!(vcx.debug_bounds("inspector-launch-changes").is_some());
        assert!(vcx.debug_bounds("inspector-launch-terminal").is_some());

        // Clicking Git converts the launcher tab in-place to Git.
        vcx.simulate_click(launch_git.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        inspector.read_with(vcx, |view, _| {
            assert_eq!(view.active_pane_kind(), InspectorPaneKind::Git);
            assert_eq!(view.open_tab_count(), 1);
        });

        // Clicking '+' opens a New Tab launcher beside Git.
        let new_tab = vcx.debug_bounds("inspector-new-tab").unwrap();
        vcx.simulate_click(new_tab.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        inspector.read_with(vcx, |view, _| {
            assert_eq!(view.active_pane_kind(), InspectorPaneKind::Launcher);
            assert_eq!(view.open_tab_count(), 2);
        });

        // Clicking Changes opens Changes as a second tab.
        let launch_changes = vcx.debug_bounds("inspector-launch-changes").unwrap();
        vcx.simulate_click(launch_changes.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        inspector.read_with(vcx, |view, _| {
            assert_eq!(view.active_pane_kind(), InspectorPaneKind::Changes);
            assert_eq!(view.open_tab_count(), 2);
        });

        // Selecting Git again from a fresh New Tab deduplicates onto the existing Git tab.
        let new_tab = vcx.debug_bounds("inspector-new-tab").unwrap();
        vcx.simulate_click(new_tab.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        let launch_git = vcx.debug_bounds("inspector-launch-git").unwrap();
        vcx.simulate_click(launch_git.center(), gpui::Modifiers::default());
        vcx.run_until_parked();
        inspector.read_with(vcx, |view, _| {
            assert_eq!(view.active_pane_kind(), InspectorPaneKind::Git);
            assert_eq!(view.open_tab_count(), 2);
        });

        // Opening two Terminal tabs from New Tab keeps both independently open.
        for expected_count in [3, 4] {
            let new_tab = vcx.debug_bounds("inspector-new-tab").unwrap();
            vcx.simulate_click(new_tab.center(), gpui::Modifiers::default());
            vcx.run_until_parked();
            let launch_term = vcx.debug_bounds("inspector-launch-terminal").unwrap();
            vcx.simulate_click(launch_term.center(), gpui::Modifiers::default());
            vcx.run_until_parked();
            inspector.read_with(vcx, |view, _| {
                assert_eq!(view.active_pane_kind(), InspectorPaneKind::Terminal);
                assert_eq!(view.open_tab_count(), expected_count);
            });
        }

        // Closing all concrete tabs lands cleanly on a fresh New Tab launcher; closing that
        // sole launcher emits InspectorEvent::Close.
        loop {
            let (count, kind) = inspector.read_with(vcx, |view, _| {
                (view.open_tab_count(), view.active_pane_kind())
            });
            let close_btn = vcx.debug_bounds("inspector-active-tab-close").unwrap();
            vcx.simulate_click(close_btn.center(), gpui::Modifiers::default());
            vcx.run_until_parked();
            if count == 1 && kind == InspectorPaneKind::Launcher {
                break;
            }
        }
        assert!(
            emitted
                .borrow()
                .iter()
                .any(|ev| matches!(ev, InspectorEvent::Close))
        );
    }

    #[gpui::test]
    fn inspector_many_tabs_keep_new_tab_and_expand_buttons_inside_drawer_and_refresh_on_close(
        cx: &mut TestAppContext,
    ) {
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/ws"), cx));
        let emitted: Rc<RefCell<Vec<InspectorEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_clone = Rc::clone(&emitted);

        let (inspector, vcx) = cx.add_window_view(|_window, cx| {
            let mut view = InspectorView::new_launcher(session.clone(), cx);
            view.set_width(metrics::INSPECTOR_MIN_WIDTH, cx);
            let entity = cx.entity();
            cx.subscribe(&entity, move |_this, _emitter, ev: &InspectorEvent, _cx| {
                emitted_clone.borrow_mut().push(ev.clone());
            })
            .detach();
            view
        });
        vcx.run_until_parked();

        // Open Git + 5 Terminal tabs (6 total) inside minimum-width 320px drawer.
        let launch_git = vcx.debug_bounds("inspector-launch-git").unwrap();
        vcx.simulate_click(launch_git.center(), gpui::Modifiers::default());
        vcx.run_until_parked();

        for expected in 2..=6 {
            let new_tab = vcx.debug_bounds("inspector-new-tab").unwrap();
            vcx.simulate_click(new_tab.center(), gpui::Modifiers::default());
            vcx.run_until_parked();
            let launch_term = vcx.debug_bounds("inspector-launch-terminal").unwrap();
            vcx.simulate_click(launch_term.center(), gpui::Modifiers::default());
            vcx.run_until_parked();
            inspector.read_with(vcx, |view, _| {
                assert_eq!(view.open_tab_count(), expected);
            });
        }

        // '+' and expand buttons must remain strictly inside the 320px drawer (never clipped).
        let drawer = vcx.debug_bounds("inspector-drawer").unwrap();
        let new_tab = vcx.debug_bounds("inspector-new-tab").unwrap();
        let expand = vcx.debug_bounds("inspector-expand").unwrap();
        assert!(
            new_tab.right() <= expand.left() && expand.right() <= drawer.right(),
            "header buttons clipped: new_tab={new_tab:?}, expand={expand:?}, drawer={drawer:?}"
        );

        // Close Terminal tabs back down to Git: falling back to Git must emit RefreshGitOverview.
        for _ in 0..4 {
            let close_btn = vcx.debug_bounds("inspector-active-tab-close").unwrap();
            vcx.simulate_click(close_btn.center(), gpui::Modifiers::default());
            vcx.run_until_parked();
        }
        emitted.borrow_mut().clear();
        let close_last_term = vcx.debug_bounds("inspector-active-tab-close").unwrap();
        vcx.simulate_click(close_last_term.center(), gpui::Modifiers::default());
        vcx.run_until_parked();

        inspector.read_with(vcx, |view, _| {
            assert_eq!(view.active_pane_kind(), InspectorPaneKind::Git);
        });
        assert!(emitted.borrow().iter().any(|ev| matches!(
            ev,
            InspectorEvent::SendCommand(UiCommand::RefreshGitOverview)
        )));
    }

    #[gpui::test]
    fn inspector_file_preview_opens_updates_on_rename_and_closes_on_delete(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let file_a = dir.path().join("hello.rs");
        std::fs::write(&file_a, "fn main() {\n    println!(\"hi\");\n}\n").expect("write hello.rs");

        let canonical_root = std::fs::canonicalize(dir.path()).expect("canonical root");
        let canonical_a = std::fs::canonicalize(&file_a).expect("canonical a");
        let canonical_b = canonical_root.join("world.rs");

        cx.update(|cx| cx.set_global(MedalTheme::dark()));
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), canonical_root.clone(), cx));
        let (inspector, vcx) =
            cx.add_window_view(|_window, cx| InspectorView::new_launcher(session.clone(), cx));
        vcx.run_until_parked();

        // Open file preview -> replaces launcher cleanly and loads text content asynchronously.
        inspector.update(vcx, |view, cx| {
            view.open_file_preview(canonical_a.clone(), cx);
        });
        vcx.run_until_parked();

        inspector.read_with(vcx, |view, _| {
            assert_eq!(view.active_pane_kind(), InspectorPaneKind::FilePreview);
            let fp = view
                .file_preview_state(view.active_pane_id())
                .expect("file preview state");
            assert!(!fp.loading);
            assert!(fp.error.is_none());
            assert_eq!(fp.relative_path, "hello.rs");
            assert!(fp.data.is_some());
        });
        assert!(vcx.debug_bounds("inspector-file-preview").is_some());

        // Rename file on disk and notify inspector -> updates preview path & reloads cleanly.
        std::fs::rename(&canonical_a, &canonical_b).expect("rename on disk");
        inspector.update(vcx, |view, cx| {
            view.handle_file_renamed(&canonical_a, &canonical_b, cx);
        });
        vcx.run_until_parked();

        inspector.read_with(vcx, |view, _| {
            let fp = view
                .file_preview_state(view.active_pane_id())
                .expect("renamed preview state");
            assert_eq!(fp.relative_path, "world.rs");
            assert!(fp.error.is_none());
        });

        // Deleting the file closes its preview tab and falls back cleanly to Launcher.
        inspector.update(vcx, |view, cx| {
            view.handle_path_deleted(&canonical_b, cx);
        });
        vcx.run_until_parked();

        inspector.read_with(vcx, |view, _| {
            assert_eq!(view.active_pane_kind(), InspectorPaneKind::Launcher);
        });
    }

    #[gpui::test]
    #[allow(clippy::too_many_lines)]
    fn inspector_file_preview_reloads_in_place_reopens_stale_and_handles_empty_vs_newline(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let code_file = dir.path().join("code.rs");
        let empty_file = dir.path().join("empty.txt");
        let newline_file = dir.path().join("newline.txt");
        std::fs::write(&code_file, "const A: u32 = 1;\n").expect("write code");
        std::fs::write(&empty_file, "").expect("write empty");
        std::fs::write(&newline_file, "\n").expect("write newline");

        let canonical_root = std::fs::canonicalize(dir.path()).expect("canonical root");
        let canonical_code = std::fs::canonicalize(&code_file).expect("canonical code");
        let canonical_empty = std::fs::canonicalize(&empty_file).expect("canonical empty");
        let canonical_newline = std::fs::canonicalize(&newline_file).expect("canonical newline");

        cx.update(|cx| cx.set_global(MedalTheme::dark()));
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), canonical_root.clone(), cx));
        let (inspector, vcx) =
            cx.add_window_view(|_window, cx| InspectorView::new_launcher(session.clone(), cx));
        vcx.run_until_parked();

        // Open code.rs and verify initial content + highlight cache populated after render.
        inspector.update(vcx, |view, cx| {
            view.open_file_preview(canonical_code.clone(), cx);
        });
        vcx.run_until_parked();
        inspector.read_with(vcx, |view, _| {
            let fp = view
                .file_preview_state(view.active_pane_id())
                .expect("code preview");
            assert_eq!(fp.text_content(), Some("const A: u32 = 1;"));
            assert!(fp.has_cached_highlight());
        });

        // Modify on disk and trigger in-place reload: existing data stays mounted during reload
        // (no loading flash), then updates cleanly once the async load completes.
        std::fs::write(&canonical_code, "const A: u32 = 2;\n").expect("update code");
        inspector.update(vcx, |view, cx| {
            view.reload_open_file_previews(cx);
            let fp = view
                .file_preview_state(view.active_pane_id())
                .expect("code preview in-flight");
            assert!(!fp.loading, "in-place reload must not flash loading state");
            assert!(fp.data.is_some(), "in-place reload must keep existing data");
        });
        vcx.run_until_parked();
        inspector.read_with(vcx, |view, _| {
            let fp = view
                .file_preview_state(view.active_pane_id())
                .expect("code preview updated");
            assert_eq!(fp.text_content(), Some("const A: u32 = 2;"));
        });

        // Hide drawer, update file on disk, mark stale, then reopen -> refreshes automatically.
        inspector.update(vcx, |view, cx| {
            view.set_drawer_visible(false, cx);
        });
        std::fs::write(&canonical_code, "const A: u32 = 3;\n").expect("update code hidden");
        inspector.update(vcx, |view, cx| {
            view.reload_open_file_previews(cx);
            assert!(view.file_previews_stale);
        });
        vcx.run_until_parked();
        inspector.read_with(vcx, |view, _| {
            let fp = view
                .file_preview_state(view.active_pane_id())
                .expect("stale while hidden");
            assert_eq!(fp.text_content(), Some("const A: u32 = 2;"));
        });

        inspector.update(vcx, |view, cx| {
            view.set_drawer_visible(true, cx);
        });
        vcx.run_until_parked();
        inspector.read_with(vcx, |view, _| {
            assert!(!view.file_previews_stale);
            let fp = view
                .file_preview_state(view.active_pane_id())
                .expect("reloaded on reopen");
            assert_eq!(fp.text_content(), Some("const A: u32 = 3;"));
        });

        // Streaming session updates while FilePreview is active do not clobber preview state.
        session.update(vcx, |vm, cx| {
            vm.model.is_busy = true;
            vm.model.revisions.bump_header();
            vm.model.revisions.bump_context();
            cx.notify();
        });
        vcx.run_until_parked();
        inspector.read_with(vcx, |view, _| {
            let fp = view
                .file_preview_state(view.active_pane_id())
                .expect("preview intact during streaming");
            assert_eq!(fp.text_content(), Some("const A: u32 = 3;"));
        });

        // Empty file (0 bytes, 0 lines) vs single-newline file (1 byte, 1 line) render cleanly.
        inspector.update(vcx, |view, cx| {
            view.open_file_preview(canonical_empty.clone(), cx);
        });
        vcx.run_until_parked();
        inspector.read_with(vcx, |view, _| {
            let fp = view
                .file_preview_state(view.active_pane_id())
                .expect("empty preview");
            let data = fp.data.as_ref().expect("empty data");
            assert_eq!(data.size_bytes, 0);
            assert!(matches!(
                data.content,
                crate::runtime::file_manager::FilePreviewContent::Text { line_count: 0, .. }
            ));
        });

        inspector.update(vcx, |view, cx| {
            view.open_file_preview(canonical_newline.clone(), cx);
        });
        vcx.run_until_parked();
        inspector.read_with(vcx, |view, _| {
            let fp = view
                .file_preview_state(view.active_pane_id())
                .expect("newline preview");
            let data = fp.data.as_ref().expect("newline data");
            assert_eq!(data.size_bytes, 1);
            assert!(matches!(
                data.content,
                crate::runtime::file_manager::FilePreviewContent::Text { line_count: 1, .. }
            ));
        });
    }
}
