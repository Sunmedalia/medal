//! Git & Pull Request inspector tab displaying a collapsible branch picker, working-tree
//! stage/unstage/discard/commit/push actions, GitHub PR status and inline PR creation,
//! AI code & commit review with focus instructions, branch/PR diff loading, and a cached
//! unified diff viewer with explicit loading/error states.

use std::path::Path;
use std::sync::Arc;

use gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled as _, div, point, px,
};

use crate::runtime::protocol::{
    GhAvailability, GitCommitEntry, GitFileChangeKind, GitFileEntry, GitOverviewView,
    PullRequestView, ReviewScope,
};
use crate::state::reducer::SessionModel;
use crate::theme::MedalTheme;
use crate::ui::inspector::changes_tab::{render_diff_stat_pill, split_display_path};
use crate::ui::inspector::{
    InspectorView, disabled_button, disabled_icon_label_button, icon_label_button,
};
use crate::ui::primitives::diff_view::{
    DiffExpandHandler, ScrollableDiffIds, parse_unified_diff_cached, render_scrollable_parsed_diff,
};
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, IconName, ScrollbarState, TextEditor, chrome, icons,
};

/// Maximum diff lines displayed inside the Git inspector unified diff pane before clicking
/// `"Show all N lines"`.
pub const GIT_DIFF_MAX_LINES: usize = 400;

/// Active list section shown in the Git tab below the PR and AI review controls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum GitSubSection {
    /// Working-tree staged, unstaged, and untracked files.
    #[default]
    Files,
    /// Recent commits on `HEAD`.
    Commits,
}

/// Scope selector options for the inline AI Code Review strip.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum GitReviewScopeChoice {
    /// Review all uncommitted working-tree changes.
    #[default]
    Uncommitted,
    /// Review `HEAD` compared against a target base branch.
    Base,
    /// Review the single `HEAD` commit.
    Head,
}

impl GitReviewScopeChoice {
    /// All review scope choices in display order.
    pub const ALL: [Self; 3] = [Self::Uncommitted, Self::Base, Self::Head];

    /// Compact pill label shown in the AI Code Review strip.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Uncommitted => "Uncommitted",
            Self::Base => "Base",
            Self::Head => "HEAD",
        }
    }

    /// Convert this UI selector choice into a protocol [`ReviewScope`].
    pub fn to_review_scope(self, base_override: &str, default_base: Option<&str>) -> ReviewScope {
        match self {
            Self::Uncommitted => ReviewScope::Uncommitted,
            Self::Base => {
                let effective = Some(base_override.trim())
                    .filter(|s| !s.is_empty())
                    .or_else(|| default_base.map(str::trim).filter(|s| !s.is_empty()))
                    .unwrap_or("main");
                ReviewScope::BaseBranch(effective.to_owned())
            }
            Self::Head => ReviewScope::Commit("HEAD".to_owned()),
        }
    }
}

/// Currently selected working-tree file, commit, or branch diff in the Git inspector tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitDiffSelection {
    /// Selected working-tree or staged file entry.
    File {
        /// Workspace-relative file path.
        path: String,
        /// `true` when viewing the staged index diff.
        staged: bool,
    },
    /// Selected commit SHA.
    Commit(String),
    /// Branch/PR diff (`<base_ref>...HEAD`).
    Branch(String),
}

impl GitDiffSelection {
    fn display_title(&self) -> String {
        match self {
            Self::File { path, .. } => path.clone(),
            Self::Commit(sha) => {
                let short: String = sha.chars().take(10).collect();
                format!("commit {short}")
            }
            Self::Branch(base) => format!("{base}...HEAD"),
        }
    }
}

/// Inline Create PR form lifecycle state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum PrFormMode {
    #[default]
    Closed,
    Open,
    Submitting,
}

/// Local UI state owned by [`InspectorView`] for the Git tab.
#[allow(clippy::struct_excessive_bools)]
pub(super) struct GitTabState {
    pub(super) sub_section: GitSubSection,
    pub(super) review_scope: GitReviewScopeChoice,
    pub(super) pr_submit_error_seq: u64,
    pub(super) pr_form_mode: PrFormMode,
    pub(super) pr_draft: bool,
    pub(super) selected_diff: Option<GitDiffSelection>,
    pub(super) diff_expanded: bool,
    pub(super) diff_scroll: ScrollHandle,
    pub(super) diff_scrollbar_state: ScrollbarState,
    pub(super) branch_dropdown_open: bool,
    pub(super) switch_requested: bool,
    pub(super) commit_requested: bool,
    pub(super) confirming_discard_path: Option<String>,
    pub(super) branch_input: Entity<TextEditor>,
    pub(super) commit_message_input: Entity<TextEditor>,
    pub(super) pr_title_input: Entity<TextEditor>,
    pub(super) pr_base_input: Entity<TextEditor>,
    pub(super) pr_body_input: Entity<TextEditor>,
    pub(super) review_base_input: Entity<TextEditor>,
    pub(super) review_instructions_input: Entity<TextEditor>,
}

impl GitTabState {
    pub(super) fn new(cx: &mut Context<InspectorView>) -> Self {
        Self {
            sub_section: GitSubSection::Files,
            review_scope: GitReviewScopeChoice::Uncommitted,
            pr_submit_error_seq: 0,
            pr_form_mode: PrFormMode::Closed,
            pr_draft: false,
            selected_diff: None,
            diff_expanded: false,
            diff_scroll: ScrollHandle::new(),
            diff_scrollbar_state: ScrollbarState::new(),
            branch_dropdown_open: false,
            switch_requested: false,
            commit_requested: false,
            confirming_discard_path: None,
            branch_input: cx.new(|cx| TextEditor::single_line("Find or create branch…", cx)),
            commit_message_input: cx.new(|cx| TextEditor::single_line("Commit message…", cx)),
            pr_title_input: cx.new(|cx| TextEditor::single_line("PR title", cx)),
            pr_base_input: cx.new(|cx| TextEditor::single_line("Base branch (optional)", cx)),
            pr_body_input: cx.new(|cx| TextEditor::multiline("Description (optional)", 2, 5, cx)),
            review_base_input: cx.new(|cx| TextEditor::single_line("Base branch override…", cx)),
            review_instructions_input: cx.new(|cx| {
                TextEditor::single_line("Optional focus (e.g. security, edge cases, perf)", cx)
            }),
        }
    }

    pub(super) fn has_composing_editor(&self, cx: &App) -> bool {
        self.branch_input.read(cx).is_composing()
            || self.commit_message_input.read(cx).is_composing()
            || self.pr_title_input.read(cx).is_composing()
            || self.pr_base_input.read(cx).is_composing()
            || self.pr_body_input.read(cx).is_composing()
            || self.review_base_input.read(cx).is_composing()
            || self.review_instructions_input.read(cx).is_composing()
    }

    pub(super) fn has_focused_editor(&self, window: &gpui::Window, cx: &App) -> bool {
        self.branch_input.read(cx).is_focused(window)
            || self.commit_message_input.read(cx).is_focused(window)
            || self.pr_title_input.read(cx).is_focused(window)
            || self.pr_base_input.read(cx).is_focused(window)
            || self.pr_body_input.read(cx).is_focused(window)
            || self.review_base_input.read(cx).is_focused(window)
            || self.review_instructions_input.read(cx).is_focused(window)
    }

    pub(super) fn reset_for_session(&mut self, cx: &mut Context<InspectorView>) {
        self.branch_input.update(cx, TextEditor::clear);
        self.commit_message_input.update(cx, TextEditor::clear);
        self.pr_title_input.update(cx, TextEditor::clear);
        self.pr_base_input.update(cx, TextEditor::clear);
        self.pr_body_input.update(cx, TextEditor::clear);
        self.review_base_input.update(cx, TextEditor::clear);
        self.review_instructions_input.update(cx, TextEditor::clear);
        self.switch_requested = false;
        self.commit_requested = false;
        self.sub_section = GitSubSection::Files;
        self.review_scope = GitReviewScopeChoice::Uncommitted;
        self.pr_submit_error_seq = 0;
        self.pr_form_mode = PrFormMode::Closed;
        self.pr_draft = false;
        self.selected_diff = None;
        self.diff_expanded = false;
        self.reset_diff_scroll();
        self.branch_dropdown_open = false;
        self.confirming_discard_path = None;
    }

    pub(super) fn reset_diff_scroll(&self) {
        self.diff_scroll.set_offset(point(px(0.0), px(0.0)));
        self.diff_scrollbar_state.reset();
    }

    pub(super) fn close_and_clear_pr_form(&mut self, cx: &mut Context<InspectorView>) {
        self.pr_form_mode = PrFormMode::Closed;
        self.pr_draft = false;
        self.pr_title_input.update(cx, TextEditor::clear);
        self.pr_base_input.update(cx, TextEditor::clear);
        self.pr_body_input.update(cx, TextEditor::clear);
    }
}

/// Format an optional upstream ahead/behind pill label (e.g. `"↑3 ↓1"`, `"↑2"`, `"synced"`).
pub fn format_ahead_behind(upstream: Option<&str>, ahead: usize, behind: usize) -> Option<String> {
    if ahead > 0 && behind > 0 {
        Some(format!("↑{ahead} ↓{behind}"))
    } else if ahead > 0 {
        Some(format!("↑{ahead}"))
    } else if behind > 0 {
        Some(format!("↓{behind}"))
    } else if upstream.is_some_and(|u| !u.trim().is_empty()) {
        Some("synced".to_owned())
    } else {
        None
    }
}

/// Map a [`PullRequestView`] lifecycle state and draft flag into a compact badge label and tone.
pub fn format_pr_state_badge(pr: &PullRequestView) -> (&'static str, BadgeTone) {
    if pr.is_draft {
        return ("Draft", BadgeTone::Neutral);
    }
    match pr.state.to_ascii_uppercase().as_str() {
        "OPEN" => ("Open", BadgeTone::Success),
        "MERGED" => ("Merged", BadgeTone::Info),
        "CLOSED" => ("Closed", BadgeTone::Danger),
        _ => ("PR", BadgeTone::Neutral),
    }
}

/// Map a GitHub PR `reviewDecision` string into a compact badge label and tone.
pub fn format_review_decision_badge(decision: &str) -> (&'static str, BadgeTone) {
    match decision.to_ascii_uppercase().as_str() {
        "APPROVED" => ("Approved", BadgeTone::Success),
        "CHANGES_REQUESTED" => ("Changes requested", BadgeTone::Danger),
        "REVIEW_REQUIRED" => ("Review required", BadgeTone::Warning),
        _ => ("Reviewed", BadgeTone::Neutral),
    }
}

/// Summarize status check rollup counts for a [`PullRequestView`].
pub fn format_pr_checks_summary(pr: &PullRequestView) -> Option<(String, BadgeTone)> {
    let total = pr
        .checks_passed
        .saturating_add(pr.checks_failed)
        .saturating_add(pr.checks_pending);
    if total == 0 {
        return None;
    }

    let mut parts = Vec::new();
    if pr.checks_passed > 0 {
        parts.push(format!("{} passed", pr.checks_passed));
    }
    if pr.checks_failed > 0 {
        parts.push(format!("{} failed", pr.checks_failed));
    }
    if pr.checks_pending > 0 {
        parts.push(format!("{} pending", pr.checks_pending));
    }

    let tone = if pr.checks_failed > 0 {
        BadgeTone::Danger
    } else if pr.checks_pending > 0 {
        BadgeTone::Warning
    } else {
        BadgeTone::Success
    };

    Some((parts.join(" · "), tone))
}

/// Return the status badge label (`staged`, `unstaged`, or `untracked`) and tone for a Git file.
pub const fn git_file_status_badge(entry: &GitFileEntry) -> (&'static str, BadgeTone) {
    if entry.untracked {
        ("untracked", BadgeTone::Info)
    } else if entry.staged {
        ("staged", BadgeTone::Success)
    } else {
        ("unstaged", BadgeTone::Warning)
    }
}

/// Compact single-character change indicator for a [`GitFileChangeKind`].
pub const fn git_file_kind_char(kind: GitFileChangeKind) -> &'static str {
    match kind {
        GitFileChangeKind::Modified => "M",
        GitFileChangeKind::Added => "A",
        GitFileChangeKind::Deleted => "D",
        GitFileChangeKind::Renamed => "R",
        GitFileChangeKind::Copied => "C",
        GitFileChangeKind::Unmerged => "U",
        GitFileChangeKind::Untracked => "?",
    }
}

/// Collapse whitespace into a single line truncated safely to `max_chars` Unicode scalars.
pub fn compact_single_line(raw: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = collapsed.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// Render the Git / Pull Request / AI Code Review inspector tab for [`InspectorView`].
pub(super) fn render_git_tab(
    view: &InspectorView,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    // Borrow directly from `SessionModel` without cloning `git_overview` or `loaded_git_diff`.
    let vm = view.session().read(cx);
    let model = &vm.model;
    let Some(overview) = model.git_overview.as_ref() else {
        return render_unloaded_state(model.git_branch.as_deref(), theme, cx);
    };

    if !overview.is_git_repo {
        return render_not_a_git_repo(theme, cx);
    }

    let git_ui = view.git_state();
    let default_base = model.effective_default_base_branch();
    let branch_open =
        git_ui.branch_dropdown_open || model.branch_pending || model.branch_error.is_some();
    let can_push = overview.branch.is_some();
    let controls_busy = model.is_busy || model.git_action_pending || model.branch_pending;

    let header = render_git_header(
        &GitHeaderState {
            branch: overview.branch.as_deref().or(model.git_branch.as_deref()),
            upstream: overview.upstream.as_deref(),
            ahead: overview.ahead,
            behind: overview.behind,
            branch_dropdown: if branch_open {
                BranchDropdownMode::Open
            } else {
                BranchDropdownMode::Closed
            },
            can_push,
            controls_busy,
        },
        theme,
        cx,
    );

    let show_diff_pane = git_ui.selected_diff.is_some()
        || model.git_diff_loading
        || model.git_diff_error.is_some()
        || model.loaded_git_diff.is_some();

    let mut upper = div()
        .id("inspector-git-scroll")
        .w_full()
        .overflow_y_scroll()
        .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
        .flex()
        .flex_col()
        .gap(MedalTheme::space_2())
        .p(MedalTheme::space_2());
    upper.style().restrict_scroll_to_axis = Some(true);

    if branch_open {
        upper = upper.child(render_branch_picker(view, overview, model, theme, cx));
    }

    if let Some(action_err) = model.git_action_error.as_deref() {
        upper = upper.child(render_git_action_error_banner(action_err, theme, cx));
    }

    upper = upper
        .child(render_pr_card(
            view,
            &overview.pr_state,
            default_base,
            model.last_pr_result.as_ref(),
            theme,
            cx,
        ))
        .child(render_review_strip(view, model, default_base, theme, cx))
        .child(render_work_and_commits_section(
            view,
            overview,
            model,
            default_base,
            theme,
            cx,
        ));

    if show_diff_pane {
        upper = upper.max_h(px(340.0)).flex_shrink_0();
    } else {
        upper = upper.flex_1().min_h_0();
    }

    let mut root = div()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(header)
        .child(upper);

    if show_diff_pane {
        root = root
            .child(chrome::divider(theme))
            .child(render_git_diff_pane(view, model, theme, cx));
    }

    root.into_any_element()
}

fn render_git_action_error_banner(
    err: &str,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> impl IntoElement {
    div()
        .id("inspector-git-action-error")
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .px(MedalTheme::space_2())
        .py(px(5.0))
        .rounded(MedalTheme::radius_md())
        .bg(theme.danger_subtle)
        .border_1()
        .border_color(theme.danger.opacity(0.35))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(5.0))
                .child(icons::icon_xs(IconName::AlertTriangle, theme.danger))
                .child(
                    div()
                        .min_w_0()
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.danger)
                        .child(SharedString::from(compact_single_line(err, 160))),
                ),
        )
        .child(
            chrome::svg_icon_button_sized(
                "inspector-git-action-error-close",
                IconName::X,
                px(12.0),
                ButtonVariant::Ghost,
                theme,
            )
            .size(px(20.0))
            .on_click(cx.listener(|this, _, _, cx| {
                this.dismiss_git_action_error(cx);
            })),
        )
}

fn render_branch_picker(
    view: &InspectorView,
    overview: &GitOverviewView,
    model: &SessionModel,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> impl IntoElement {
    let input = &view.git_state().branch_input;
    let name = input.read(cx).text().trim().to_owned();
    let needle = name.to_lowercase();
    let disabled = model.branch_pending || model.is_busy || model.git_action_pending;

    let mut controls = div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(6.0))
        .child(div().flex_1().min_w_0().child(input.clone()));

    if !disabled
        && !name.is_empty()
        && !overview.branches.contains(&name)
        && overview.branch.as_ref() != Some(&name)
    {
        controls = controls.child(
            icon_label_button(
                "git-create-branch",
                IconName::Plus,
                "Create",
                ButtonVariant::Primary,
                ButtonSize::Sm,
                theme,
            )
            .debug_selector(|| "git-create-branch".into())
            .on_click(
                cx.listener(move |this, _, _, cx| this.switch_branch(name.clone(), true, cx)),
            ),
        );
    }

    let list = render_local_branches(overview, &needle, disabled, theme, cx);
    let label = if model.branch_pending {
        "Switching branch…"
    } else if model.is_busy {
        "Local branches · Agent running"
    } else {
        "Switch or create branch"
    };

    div()
        .id("git-branch-dropdown-panel")
        .debug_selector(|| "git-branch-dropdown-panel".into())
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .p(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border)
        .text_size(MedalTheme::text_xs())
        .text_color(theme.text_secondary)
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .child(div().font_weight(FontWeight::SEMIBOLD).child(label))
                .child(
                    chrome::svg_icon_button_sized(
                        "git-branch-dropdown-close",
                        IconName::X,
                        px(12.0),
                        ButtonVariant::Ghost,
                        theme,
                    )
                    .size(px(20.0))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_branch_dropdown(cx);
                    })),
                ),
        )
        .child(controls)
        .children(
            model
                .branch_error
                .as_ref()
                .map(|err| div().text_color(theme.danger).child(err.clone())),
        )
        .child(list)
}

fn render_local_branches(
    overview: &GitOverviewView,
    needle: &str,
    disabled: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> impl IntoElement + use<> {
    let mut list = div()
        .id("git-branches")
        .w_full()
        .max_h(px(132.0))
        .overflow_y_scroll()
        .on_scroll_wheel(|_, _, cx| cx.stop_propagation());
    list.style().restrict_scroll_to_axis = Some(true);
    let hover = theme.bg_surface_hover;
    for branch in overview
        .branches
        .iter()
        .filter(|b| b.to_lowercase().contains(needle))
    {
        let current = overview.branch.as_ref() == Some(branch);
        let mut row = div()
            .id(SharedString::from(format!("git-switch-{branch}")))
            .debug_selector({
                let branch = branch.clone();
                move || format!("git-switch-{branch}")
            })
            .flex()
            .w_full()
            .items_center()
            .h(px(26.0))
            .px(px(7.0))
            .gap(px(6.0))
            .rounded(MedalTheme::radius_sm())
            .text_color(theme.text_primary)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_family(MedalTheme::mono_font())
                    .child(branch.clone()),
            );
        if current {
            row = row
                .bg(theme.bg_surface_active)
                .child(icons::icon_xs(IconName::Check, theme.accent));
        } else if !disabled {
            let target = branch.clone();
            row = row
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.switch_branch(target.clone(), false, cx);
                }));
        }
        list = list.child(row);
    }
    list
}

fn render_not_a_git_repo(theme: &MedalTheme, cx: &Context<InspectorView>) -> AnyElement {
    div()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(render_git_header(
            &GitHeaderState::static_only(None),
            theme,
            cx,
        ))
        .child(
            div()
                .flex_1()
                .w_full()
                .flex()
                .items_center()
                .justify_center()
                .child(chrome::empty_state(
                    "Not a Git repository",
                    "Open a Git workspace to view status, commits, and PRs.",
                    theme,
                )),
        )
        .into_any_element()
}

fn render_unloaded_state(
    fallback_branch: Option<&str>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    div()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(render_git_header(
            &GitHeaderState::static_only(fallback_branch),
            theme,
            cx,
        ))
        .child(
            div()
                .flex_1()
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(MedalTheme::space_2())
                .px(MedalTheme::space_4())
                .child(
                    div()
                        .text_size(MedalTheme::text_sm())
                        .text_color(theme.text_muted)
                        .child("Loading Git status…"),
                )
                .child(
                    icon_label_button(
                        "inspector-git-load-now",
                        IconName::RefreshCw,
                        "Refresh",
                        ButtonVariant::Secondary,
                        ButtonSize::Sm,
                        theme,
                    )
                    .on_click(cx.listener(|_this, _ev, _window, cx| {
                        InspectorView::force_refresh_git_overview(cx);
                    })),
                ),
        )
        .into_any_element()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BranchDropdownMode {
    Static,
    Closed,
    Open,
}

struct GitHeaderState<'a> {
    branch: Option<&'a str>,
    upstream: Option<&'a str>,
    ahead: usize,
    behind: usize,
    branch_dropdown: BranchDropdownMode,
    can_push: bool,
    controls_busy: bool,
}

impl<'a> GitHeaderState<'a> {
    fn static_only(branch: Option<&'a str>) -> Self {
        Self {
            branch,
            upstream: None,
            ahead: 0,
            behind: 0,
            branch_dropdown: BranchDropdownMode::Static,
            can_push: false,
            controls_busy: false,
        }
    }
}

fn render_git_header(
    state: &GitHeaderState<'_>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let mut left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.0))
        .overflow_hidden()
        .child(render_branch_pill(state, theme, cx));

    if let Some(ab) = format_ahead_behind(state.upstream, state.ahead, state.behind) {
        let tone = if state.ahead > 0 || state.behind > 0 {
            BadgeTone::Accent
        } else {
            BadgeTone::Neutral
        };
        left = left.child(chrome::pill(ab, tone, theme));
    }

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(MedalTheme::space_2())
        .px(MedalTheme::space_2())
        .py(px(6.0))
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(left)
        .child(render_git_header_actions(state, theme, cx))
}

fn render_branch_pill(
    state: &GitHeaderState<'_>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> impl IntoElement {
    let branch_label = state
        .branch
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .unwrap_or("Git");
    let hover_bg = theme.bg_surface_hover;

    let mut branch_pill = div()
        .id("git-branch-dropdown-toggle")
        .debug_selector(|| "git-branch-dropdown-toggle".into())
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(5.0))
        .px(px(6.0))
        .py(px(3.0))
        .rounded(MedalTheme::radius_sm())
        .overflow_hidden()
        .child(icons::icon_xs(IconName::GitBranch, theme.accent))
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_sm())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_primary)
                .child(SharedString::from(branch_label.to_owned())),
        );

    if state.branch_dropdown != BranchDropdownMode::Static {
        let is_open = state.branch_dropdown == BranchDropdownMode::Open;
        branch_pill = branch_pill
            .cursor_pointer()
            .bg(if is_open {
                theme.bg_surface_active
            } else {
                theme.bg_canvas.opacity(0.0)
            })
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|this, _ev, _window, cx| {
                this.toggle_branch_dropdown(cx);
            }))
            .child(icons::icon_xs(
                if is_open {
                    IconName::ChevronUp
                } else {
                    IconName::ChevronDown
                },
                theme.text_muted,
            ));
    }

    branch_pill
}

fn render_git_header_actions(
    state: &GitHeaderState<'_>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let mut right = div().flex_shrink_0().flex().items_center().gap(px(4.0));
    if state.can_push {
        let push_label = if state.ahead > 0 {
            format!("Push ({})", state.ahead)
        } else {
            "Push".to_owned()
        };
        if state.controls_busy {
            right = right.child(disabled_icon_label_button(
                IconName::Upload,
                push_label,
                ButtonSize::Sm,
                theme,
            ));
        } else {
            let variant = if state.ahead > 0 || state.upstream.is_none() {
                ButtonVariant::Secondary
            } else {
                ButtonVariant::Ghost
            };
            right = right.child(
                icon_label_button(
                    "inspector-git-push",
                    IconName::Upload,
                    push_label,
                    variant,
                    ButtonSize::Sm,
                    theme,
                )
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.push_git_branch(cx);
                })),
            );
        }
    }

    let refresh_btn = chrome::svg_icon_button(
        "inspector-git-refresh",
        IconName::RefreshCw,
        ButtonVariant::Ghost,
        theme,
    )
    .on_click(cx.listener(|_this, _ev, _window, cx| {
        InspectorView::force_refresh_git_overview(cx);
    }));
    right.child(refresh_btn)
}

fn render_pr_card(
    view: &InspectorView,
    pr_state: &GhAvailability,
    default_base: &str,
    last_pr_result: Option<&Result<String, String>>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    match pr_state {
        GhAvailability::Loading => render_quiet_pr_note("Checking pull request…", theme),
        GhAvailability::Ready(pr) => render_existing_pr_card(pr, theme, cx),
        GhAvailability::NoPr => render_no_pr_card(view, default_base, last_pr_result, theme, cx),
        GhAvailability::NotInstalled => {
            render_quiet_pr_note("GitHub CLI (gh) not installed.", theme)
        }
        GhAvailability::NotAuthenticated => {
            render_quiet_pr_note("GitHub CLI not signed in — run gh auth login.", theme)
        }
        GhAvailability::Error(msg) => {
            let short = compact_single_line(msg, 110);
            render_quiet_pr_note(format!("PR status unavailable: {short}"), theme)
        }
    }
}

fn render_quiet_pr_note(message: impl Into<SharedString>, theme: &MedalTheme) -> Div {
    div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(6.0))
        .px(MedalTheme::space_2())
        .py(px(6.0))
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border_subtle)
        .text_size(MedalTheme::text_xs())
        .text_color(theme.text_muted)
        .child(icons::icon_xs(IconName::GitPullRequest, theme.text_muted))
        .child(message.into())
}

fn render_existing_pr_card(
    pr: &PullRequestView,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let (state_label, state_tone) = format_pr_state_badge(pr);
    let checks_summary = format_pr_checks_summary(pr);
    let pr_icon = if pr.state.eq_ignore_ascii_case("MERGED") {
        IconName::GitMerge
    } else {
        IconName::GitPullRequest
    };

    let mut badges = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(5.0))
        .child(chrome::badge(state_label, state_tone, theme));

    if let Some(decision) = pr.review_decision.as_deref() {
        let (label, tone) = format_review_decision_badge(decision);
        badges = badges.child(chrome::badge(label, tone, theme));
    }

    if let Some((checks_label, checks_tone)) = checks_summary {
        badges = badges.child(chrome::badge(checks_label, checks_tone, theme));
    }

    let mut card = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .p(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .w_full()
                .flex()
                .items_start()
                .gap(px(6.0))
                .child(
                    div()
                        .pt(px(2.0))
                        .child(icons::icon_sm(pr_icon, theme.accent)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(MedalTheme::text_sm())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_primary)
                        .child(SharedString::from(format!("#{} {}", pr.number, pr.title))),
                ),
        )
        .child(badges);

    if !pr.head_ref.is_empty() && !pr.base_ref.is_empty() {
        card = card.child(
            div()
                .font_family(MedalTheme::mono_font())
                .text_size(px(10.5))
                .text_color(theme.text_muted)
                .truncate()
                .child(SharedString::from(format!(
                    "{} → {}",
                    pr.head_ref, pr.base_ref
                ))),
        );
    }

    card.child(render_pr_action_row(pr, theme, cx))
}

fn render_pr_action_row(
    pr: &PullRequestView,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let url_for_open = pr.url.clone();
    let open_btn = icon_label_button(
        "inspector-git-open-pr-url",
        IconName::ExternalLink,
        "Open",
        ButtonVariant::Ghost,
        ButtonSize::Sm,
        theme,
    )
    .on_click(cx.listener(move |_this, _ev, _window, cx| {
        InspectorView::open_pr_url(&url_for_open, cx);
    }));

    let copy_btn = chrome::copy_button_with_feedback(
        "inspector-git-copy-pr-url",
        "Copy URL",
        pr.url.clone(),
        theme,
        cx,
    );

    let mut action_row = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(px(4.0))
        .child(open_btn)
        .child(copy_btn);

    if !pr.base_ref.trim().is_empty() {
        let base_for_diff = pr.base_ref.clone();
        action_row = action_row.child(
            icon_label_button(
                "inspector-git-view-pr-diff",
                IconName::Diff,
                "PR Diff",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                this.select_git_branch_diff(&base_for_diff, cx);
            })),
        );
    }

    action_row
}

fn render_no_pr_card(
    view: &InspectorView,
    default_base: &str,
    last_pr_result: Option<&Result<String, String>>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let git = view.git_state();
    let form_open = git.pr_form_mode != PrFormMode::Closed;
    let submitting = git.pr_form_mode == PrFormMode::Submitting;

    let toggle_btn = icon_label_button(
        "inspector-git-toggle-pr-form",
        if form_open {
            IconName::X
        } else {
            IconName::Plus
        },
        if form_open { "Close" } else { "Create PR" },
        if form_open {
            ButtonVariant::Ghost
        } else {
            ButtonVariant::Secondary
        },
        ButtonSize::Sm,
        theme,
    )
    .on_click(cx.listener(|this, _ev, _window, cx| {
        this.toggle_pr_form(cx);
    }));

    let mut card = div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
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
                .gap(MedalTheme::space_2())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(icons::icon_xs(IconName::GitPullRequest, theme.text_muted))
                        .child(
                            div()
                                .text_size(MedalTheme::text_xs())
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text_secondary)
                                .child("Pull Request"),
                        )
                        .child(chrome::badge("None", BadgeTone::Neutral, theme)),
                )
                .child(toggle_btn),
        );

    if form_open {
        card = card.child(render_pr_create_form(
            view,
            default_base,
            submitting,
            theme,
            cx,
        ));
    }

    if let Some(result) = last_pr_result {
        card = card.child(render_pr_result_banner(result, theme, cx));
    }

    card
}

fn render_pr_create_form(
    view: &InspectorView,
    default_base: &str,
    submitting: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let git = view.git_state();
    let title_empty = git.pr_title_input.read(cx).text().trim().is_empty();
    let draft_toggle = chrome::interactive_pill(
        "inspector-git-pr-draft",
        "Draft",
        BadgeTone::Accent,
        git.pr_draft,
        theme,
    )
    .on_click(cx.listener(|this, _ev, _window, cx| {
        this.toggle_pr_draft(cx);
    }));

    let submit_btn: AnyElement = if title_empty || submitting {
        let label = if submitting {
            "Creating…"
        } else {
            "Create PR"
        };
        disabled_button(label, ButtonSize::Sm, theme).into_any_element()
    } else {
        icon_label_button(
            "inspector-git-submit-pr",
            IconName::GitPullRequest,
            "Create PR",
            ButtonVariant::Primary,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.submit_create_pr(cx);
        }))
        .into_any_element()
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(git.pr_title_input.clone())
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(div().flex_1().min_w_0().child(git.pr_base_input.clone()))
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(10.5))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(format!("Default: {default_base}"))),
                ),
        )
        .child(git.pr_body_input.clone())
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(MedalTheme::space_2())
                .child(draft_toggle)
                .child(submit_btn),
        )
}

fn render_pr_result_banner(
    result: &Result<String, String>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    match result {
        Ok(url) => {
            let url_for_open = url.clone();
            let open_btn = chrome::svg_icon_button_sized(
                "inspector-git-open-created-pr-url",
                IconName::ExternalLink,
                px(12.0),
                ButtonVariant::Ghost,
                theme,
            )
            .size(px(22.0))
            .on_click(cx.listener(move |_this, _ev, _window, cx| {
                InspectorView::open_pr_url(&url_for_open, cx);
            }));

            let copy_btn = chrome::copy_button_with_feedback(
                "inspector-git-copy-created-pr-url",
                "Copy",
                url.clone(),
                theme,
                cx,
            );

            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .px(MedalTheme::space_2())
                .py(px(4.0))
                .rounded(MedalTheme::radius_sm())
                .bg(theme.success_subtle)
                .border_1()
                .border_color(theme.success.opacity(0.35))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.success)
                        .child(SharedString::from(compact_single_line(url, 80))),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(4.0))
                        .child(open_btn)
                        .child(copy_btn),
                )
        }
        Err(err) => div()
            .w_full()
            .flex()
            .items_center()
            .gap(px(5.0))
            .px(MedalTheme::space_2())
            .py(px(5.0))
            .rounded(MedalTheme::radius_sm())
            .bg(theme.danger_subtle)
            .border_1()
            .border_color(theme.danger.opacity(0.35))
            .text_size(MedalTheme::text_xs())
            .text_color(theme.danger)
            .child(icons::icon_xs(IconName::AlertTriangle, theme.danger))
            .child(SharedString::from(compact_single_line(err, 140))),
    }
}

fn render_review_scope_pills(
    selected_scope: GitReviewScopeChoice,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let mut scope_pills = div().flex().flex_wrap().items_center().gap(px(4.0));
    for choice in GitReviewScopeChoice::ALL {
        let id = match choice {
            GitReviewScopeChoice::Uncommitted => "inspector-git-review-scope-uncommitted",
            GitReviewScopeChoice::Base => "inspector-git-review-scope-base",
            GitReviewScopeChoice::Head => "inspector-git-review-scope-head",
        };
        scope_pills = scope_pills.child(
            chrome::interactive_pill(
                id,
                choice.label(),
                BadgeTone::Accent,
                selected_scope == choice,
                theme,
            )
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                this.set_git_review_scope(choice, cx);
            })),
        );
    }
    scope_pills
}

fn render_review_strip_header(
    effective_diff_base: String,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let branch_diff_btn = icon_label_button(
        "inspector-git-branch-diff",
        IconName::Diff,
        format!("vs {effective_diff_base}"),
        ButtonVariant::Ghost,
        ButtonSize::Sm,
        theme,
    )
    .on_click(cx.listener(move |this, _ev, _window, cx| {
        this.select_git_branch_diff(&effective_diff_base, cx);
    }));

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
                .gap(px(5.0))
                .child(icons::icon_xs(IconName::Sparkles, theme.accent))
                .child(
                    div()
                        .text_size(MedalTheme::text_xs())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.text_secondary)
                        .child("AI Review"),
                ),
        )
        .child(branch_diff_btn)
}

fn render_review_strip(
    view: &InspectorView,
    model: &SessionModel,
    default_base: &str,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let git = view.git_state();
    let selected_scope = git.review_scope;
    let is_busy = model.is_busy;
    let submitting = model.review_submitting;

    let review_btn: AnyElement = if is_busy || submitting {
        disabled_icon_label_button(
            if submitting {
                IconName::RefreshCw
            } else {
                IconName::Sparkles
            },
            if submitting {
                "Reviewing…"
            } else {
                "Review with AI"
            },
            ButtonSize::Sm,
            theme,
        )
        .into_any_element()
    } else {
        icon_label_button(
            "inspector-git-run-review",
            IconName::Sparkles,
            "Review with AI",
            ButtonVariant::Primary,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.trigger_code_review(cx);
        }))
        .into_any_element()
    };

    let base_override = git.review_base_input.read(cx).text().trim().to_owned();
    let effective_diff_base = if base_override.is_empty() {
        default_base.to_owned()
    } else {
        base_override
    };

    let mut strip = div()
        .debug_selector(|| "inspector-git-review-strip".into())
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .p(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border_subtle)
        .child(render_review_strip_header(effective_diff_base, theme, cx))
        .child(
            div()
                .w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(render_review_scope_pills(selected_scope, theme, cx))
                .child(review_btn),
        );

    if selected_scope == GitReviewScopeChoice::Base {
        strip = strip.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(git.review_base_input.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(10.5))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(format!("Default: {default_base}"))),
                ),
        );
    }

    strip = strip.child(git.review_instructions_input.clone());

    if let Some(err) = model.review_error.as_deref() {
        strip = strip.child(render_review_error_banner(err, theme));
    }

    strip
}

fn render_review_error_banner(err: &str, theme: &MedalTheme) -> impl IntoElement {
    div()
        .id("inspector-git-review-error")
        .debug_selector(|| "inspector-git-review-error".into())
        .w_full()
        .flex()
        .items_center()
        .gap(px(5.0))
        .px(MedalTheme::space_2())
        .py(px(4.0))
        .rounded(MedalTheme::radius_sm())
        .bg(theme.danger_subtle)
        .border_1()
        .border_color(theme.danger.opacity(0.35))
        .text_size(MedalTheme::text_xs())
        .text_color(theme.danger)
        .child(icons::icon_xs(IconName::AlertTriangle, theme.danger))
        .child(SharedString::from(compact_single_line(err, 140)))
}

fn render_work_and_commits_section(
    view: &InspectorView,
    overview: &GitOverviewView,
    model: &SessionModel,
    default_base: &str,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let sub_section = view.git_state().sub_section;
    let files_label = if overview.files.is_empty() {
        "Files".to_owned()
    } else {
        format!("Files ({})", overview.files.len())
    };
    let commits_label = if overview.commits.is_empty() {
        "Commits".to_owned()
    } else {
        format!("Commits ({})", overview.commits.len())
    };

    let switcher = div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(
            chrome::interactive_pill(
                "inspector-git-section-files",
                files_label,
                BadgeTone::Accent,
                sub_section == GitSubSection::Files,
                theme,
            )
            .on_click(cx.listener(|this, _ev, _window, cx| {
                this.set_git_sub_section(GitSubSection::Files, cx);
            })),
        )
        .child(
            chrome::interactive_pill(
                "inspector-git-section-commits",
                commits_label,
                BadgeTone::Accent,
                sub_section == GitSubSection::Commits,
                theme,
            )
            .on_click(cx.listener(|this, _ev, _window, cx| {
                this.set_git_sub_section(GitSubSection::Commits, cx);
            })),
        );

    let list = match sub_section {
        GitSubSection::Files => {
            render_git_files_section(view, overview, model, default_base, theme, cx)
        }
        GitSubSection::Commits => {
            render_git_commits_list(view, &overview.commits, model, theme, cx)
        }
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(switcher)
        .child(list)
}

fn render_clean_working_tree_card(
    overview: &GitOverviewView,
    default_base: &str,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let mut empty = div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(MedalTheme::space_2())
        .px(MedalTheme::space_2())
        .py(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child("Working tree clean."),
        );

    if overview.branch.as_deref() != Some(default_base) {
        let base_owned = default_base.to_owned();
        empty = empty.child(
            icon_label_button(
                "inspector-git-clean-branch-diff",
                IconName::Diff,
                format!("Diff vs {default_base}"),
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                this.select_git_branch_diff(&base_owned, cx);
            })),
        );
    }
    empty
}

fn render_files_bulk_toolbar(
    staged_count: usize,
    unstaged_count: usize,
    actions_disabled: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let mut bulk_actions = div().flex().items_center().gap(px(4.0));
    if unstaged_count > 0 {
        if actions_disabled {
            bulk_actions = bulk_actions.child(disabled_icon_label_button(
                IconName::Plus,
                "Stage All",
                ButtonSize::Sm,
                theme,
            ));
        } else {
            bulk_actions = bulk_actions.child(
                icon_label_button(
                    "inspector-git-stage-all",
                    IconName::Plus,
                    "Stage All",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    theme,
                )
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.stage_all_git_files(cx);
                })),
            );
        }
    }
    if staged_count > 0 {
        if actions_disabled {
            bulk_actions = bulk_actions.child(disabled_icon_label_button(
                IconName::RotateCcw,
                "Unstage All",
                ButtonSize::Sm,
                theme,
            ));
        } else {
            bulk_actions = bulk_actions.child(
                icon_label_button(
                    "inspector-git-unstage-all",
                    IconName::RotateCcw,
                    "Unstage All",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    theme,
                )
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.unstage_all_git_files(cx);
                })),
            );
        }
    }

    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .px(px(2.0))
        .child(
            div()
                .text_size(px(10.5))
                .text_color(theme.text_muted)
                .child(SharedString::from(format!(
                    "{staged_count} staged · {unstaged_count} unstaged"
                ))),
        )
        .child(bulk_actions)
}

fn render_git_files_section(
    view: &InspectorView,
    overview: &GitOverviewView,
    model: &SessionModel,
    default_base: &str,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    if overview.files.is_empty() {
        return render_clean_working_tree_card(overview, default_base, theme, cx);
    }

    let staged_count = overview.files.iter().filter(|f| f.staged).count();
    let unstaged_count = overview.files.len().saturating_sub(staged_count);
    let actions_disabled = model.is_busy || model.git_action_pending || model.branch_pending;
    let git_ui = view.git_state();

    let mut container =
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(5.0))
            .child(render_files_bulk_toolbar(
                staged_count,
                unstaged_count,
                actions_disabled,
                theme,
                cx,
            ));

    // Compact Commit composer whenever changes are staged or a draft message exists.
    let commit_msg_non_empty = !git_ui
        .commit_message_input
        .read(cx)
        .text()
        .trim()
        .is_empty();
    if staged_count > 0 || commit_msg_non_empty {
        container = container.child(render_commit_composer(
            view,
            staged_count,
            commit_msg_non_empty,
            actions_disabled,
            model.git_action_pending && git_ui.commit_requested,
            theme,
            cx,
        ));
    }

    let selected = git_ui.selected_diff.as_ref();
    let confirming_discard = git_ui.confirming_discard_path.as_deref();
    let mut list = div().w_full().flex().flex_col().gap(px(3.0));
    for (idx, entry) in overview.files.iter().enumerate() {
        let is_selected = matches!(
            selected,
            Some(GitDiffSelection::File { path, staged })
                if path == &entry.path && *staged == entry.staged
        );
        let is_confirming_discard =
            !entry.staged && confirming_discard == Some(entry.path.as_str());
        list = list.child(render_git_file_row(
            idx,
            entry,
            is_selected,
            is_confirming_discard,
            actions_disabled,
            theme,
            cx,
        ));
    }

    container.child(list)
}

#[allow(clippy::too_many_arguments)]
fn render_commit_composer(
    view: &InspectorView,
    staged_count: usize,
    msg_non_empty: bool,
    actions_disabled: bool,
    committing: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let commit_btn: AnyElement = if staged_count == 0 || !msg_non_empty || actions_disabled {
        disabled_icon_label_button(
            IconName::GitCommit,
            if committing {
                "Committing…"
            } else {
                "Commit"
            },
            ButtonSize::Sm,
            theme,
        )
        .into_any_element()
    } else {
        icon_label_button(
            "inspector-git-commit-submit",
            IconName::GitCommit,
            "Commit",
            ButtonVariant::Primary,
            ButtonSize::Sm,
            theme,
        )
        .debug_selector(|| "inspector-git-commit-submit".into())
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.submit_git_commit(cx);
        }))
        .into_any_element()
    };

    div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(6.0))
        .p(px(5.0))
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border_subtle)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(view.git_state().commit_message_input.clone()),
        )
        .child(commit_btn)
}

#[allow(clippy::too_many_arguments)]
fn render_git_file_row(
    idx: usize,
    entry: &GitFileEntry,
    is_selected: bool,
    is_confirming_discard: bool,
    actions_disabled: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    let (dir_prefix, file_name) = split_display_path(Path::new(&entry.path));
    let (status_label, status_tone) = git_file_status_badge(entry);
    let kind_char = git_file_kind_char(entry.kind);

    let (row_bg, row_border, hover_bg) = if is_selected {
        (
            theme.bg_surface_active,
            theme.accent_border,
            theme.bg_surface_active,
        )
    } else {
        (
            theme.bg_elevated,
            theme.border_subtle,
            theme.bg_surface_hover,
        )
    };

    let kind_color = match entry.kind {
        GitFileChangeKind::Added => theme.success,
        GitFileChangeKind::Deleted | GitFileChangeKind::Unmerged => theme.danger,
        GitFileChangeKind::Untracked => theme.info,
        GitFileChangeKind::Modified | GitFileChangeKind::Renamed | GitFileChangeKind::Copied => {
            theme.warning
        }
    };

    let path_for_diff = entry.path.clone();
    let staged_for_diff = entry.staged;

    let mut path_el = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_baseline()
        .gap(px(3.0))
        .overflow_hidden()
        .child(
            div()
                .text_size(MedalTheme::text_sm())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_primary)
                .whitespace_nowrap()
                .child(SharedString::from(file_name)),
        );

    if let Some(prefix) = dir_prefix {
        path_el = path_el.child(
            div()
                .min_w_0()
                .truncate()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(SharedString::from(prefix)),
        );
    }

    let select_target = div()
        .id(("inspector-git-file", idx))
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.0))
        .cursor_pointer()
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            this.select_git_file_diff(path_for_diff.clone(), staged_for_diff, cx);
        }))
        .child(
            div()
                .flex_shrink_0()
                .w(px(12.0))
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(kind_color)
                .child(kind_char),
        )
        .child(path_el);

    let right_actions = render_git_file_row_actions(
        idx,
        entry,
        status_label,
        status_tone,
        is_confirming_discard,
        actions_disabled,
        theme,
        cx,
    );

    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .px(MedalTheme::space_2())
        .py(px(5.0))
        .rounded(MedalTheme::radius_md())
        .bg(row_bg)
        .border_1()
        .border_color(row_border)
        .hover(move |s| s.bg(hover_bg))
        .child(select_target)
        .child(right_actions)
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn render_git_file_row_actions(
    idx: usize,
    entry: &GitFileEntry,
    status_label: &'static str,
    status_tone: BadgeTone,
    is_confirming_discard: bool,
    actions_disabled: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let mut right_actions = div()
        .flex_shrink_0()
        .flex()
        .items_center()
        .gap(px(4.0))
        .child(chrome::badge(status_label, status_tone, theme));

    if is_confirming_discard {
        let discard_path = entry.path.clone();
        return right_actions
            .child(
                chrome::button(
                    ("inspector-git-discard-confirm", idx),
                    "Discard",
                    ButtonVariant::Danger,
                    ButtonSize::Sm,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.confirm_discard_git_file(discard_path.clone(), cx);
                })),
            )
            .child(
                chrome::button(
                    ("inspector-git-discard-cancel", idx),
                    "Cancel",
                    ButtonVariant::Ghost,
                    ButtonSize::Sm,
                    theme,
                )
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.cancel_discard_git_file(cx);
                })),
            );
    }

    if actions_disabled {
        return right_actions;
    }

    if entry.staged {
        let unstage_path = entry.path.clone();
        right_actions = right_actions.child(
            chrome::svg_icon_button_sized(
                ("inspector-git-unstage", idx),
                IconName::RotateCcw,
                px(12.0),
                ButtonVariant::Ghost,
                theme,
            )
            .size(px(22.0))
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                this.unstage_git_file(unstage_path.clone(), cx);
            })),
        );
    } else {
        let stage_path = entry.path.clone();
        let discard_path = entry.path.clone();
        right_actions = right_actions
            .child(
                chrome::svg_icon_button_sized(
                    ("inspector-git-stage", idx),
                    IconName::Plus,
                    px(12.0),
                    ButtonVariant::Ghost,
                    theme,
                )
                .size(px(22.0))
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.stage_git_file(stage_path.clone(), cx);
                })),
            )
            .child(
                chrome::svg_icon_button_sized(
                    ("inspector-git-discard", idx),
                    IconName::Trash2,
                    px(12.0),
                    ButtonVariant::Ghost,
                    theme,
                )
                .size(px(22.0))
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.request_discard_git_file(discard_path.clone(), cx);
                })),
            );
    }

    right_actions
}

fn render_git_commits_list(
    view: &InspectorView,
    commits: &[GitCommitEntry],
    model: &SessionModel,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    if commits.is_empty() {
        return div()
            .w_full()
            .px(MedalTheme::space_2())
            .py(MedalTheme::space_2())
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_elevated)
            .border_1()
            .border_color(theme.border_subtle)
            .text_size(MedalTheme::text_xs())
            .text_color(theme.text_muted)
            .child("No commits yet.");
    }

    let selected = view.git_state().selected_diff.as_ref();
    let review_disabled = model.is_busy || model.review_submitting;
    let mut list = div().w_full().flex().flex_col().gap(px(3.0));

    for (idx, commit) in commits.iter().enumerate() {
        let is_selected = matches!(
            selected,
            Some(GitDiffSelection::Commit(sha)) if sha == &commit.sha
        );
        list = list.child(render_git_commit_row(
            idx,
            commit,
            is_selected,
            review_disabled,
            theme,
            cx,
        ));
    }

    list
}

fn render_git_commit_row(
    idx: usize,
    commit: &GitCommitEntry,
    is_selected: bool,
    review_disabled: bool,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    let (row_bg, row_border, hover_bg) = if is_selected {
        (
            theme.bg_surface_active,
            theme.accent_border,
            theme.bg_surface_active,
        )
    } else {
        (
            theme.bg_elevated,
            theme.border_subtle,
            theme.bg_surface_hover,
        )
    };

    let sha_for_diff = commit.sha.clone();
    let sha_for_review = commit.sha.clone();
    let subject = compact_single_line(&commit.subject, 90);

    let select_target = div()
        .id(("inspector-git-commit", idx))
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.0))
        .overflow_hidden()
        .cursor_pointer()
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            this.select_git_commit_diff(sha_for_diff.clone(), cx);
        }))
        .child(icons::icon_xs(IconName::GitCommit, theme.accent))
        .child(
            div()
                .flex_shrink_0()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.accent)
                .child(SharedString::from(commit.short_sha.clone())),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_primary)
                .child(SharedString::from(subject)),
        );

    let review_btn: AnyElement = if review_disabled {
        disabled_icon_label_button(IconName::Sparkles, "Review", ButtonSize::Sm, theme)
            .into_any_element()
    } else {
        icon_label_button(
            ("inspector-git-commit-review", idx),
            IconName::Sparkles,
            "Review",
            ButtonVariant::Ghost,
            ButtonSize::Sm,
            theme,
        )
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            this.trigger_commit_review(sha_for_review.clone(), cx);
        }))
        .into_any_element()
    };

    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(6.0))
        .px(MedalTheme::space_2())
        .py(px(5.0))
        .rounded(MedalTheme::radius_md())
        .bg(row_bg)
        .border_1()
        .border_color(row_border)
        .hover(move |s| s.bg(hover_bg))
        .child(select_target)
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .whitespace_nowrap()
                        .text_size(px(10.5))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(commit.relative_time.clone())),
                )
                .child(review_btn),
        )
        .into_any_element()
}

fn diff_kind_badge(
    staged: Option<bool>,
    selected: Option<&GitDiffSelection>,
) -> Option<(&'static str, BadgeTone)> {
    match staged {
        Some(true) => Some(("staged", BadgeTone::Success)),
        Some(false) => Some(("unstaged", BadgeTone::Warning)),
        None => match selected {
            Some(GitDiffSelection::File { staged: true, .. }) => {
                Some(("staged", BadgeTone::Success))
            }
            Some(GitDiffSelection::File { staged: false, .. }) => {
                Some(("unstaged", BadgeTone::Warning))
            }
            Some(GitDiffSelection::Commit(_)) => Some(("commit", BadgeTone::Info)),
            Some(GitDiffSelection::Branch(_)) => Some(("branch diff", BadgeTone::Accent)),
            None => None,
        },
    }
}

fn render_git_diff_pane(
    view: &InspectorView,
    model: &SessionModel,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let git_ui = view.git_state();
    let loaded = model.loaded_git_diff.as_ref();
    let max_lines = (!git_ui.diff_expanded).then_some(GIT_DIFF_MAX_LINES);
    let parsed = loaded.and_then(|(_, text)| {
        (!text.trim().is_empty()).then(|| parse_unified_diff_cached(text, max_lines))
    });

    div()
        .flex_1()
        .min_h(px(160.0))
        .w_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(render_git_diff_header(
            git_ui,
            model,
            loaded,
            parsed.as_deref(),
            theme,
            cx,
        ))
        .child(render_git_diff_body(
            git_ui,
            model,
            parsed.as_deref(),
            theme,
            cx,
        ))
}

fn render_git_diff_header(
    git_ui: &GitTabState,
    model: &SessionModel,
    loaded: Option<&(String, String)>,
    parsed: Option<&crate::ui::primitives::diff_view::ParsedDiff>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let title = loaded
        .map(|(t, _)| t.clone())
        .or_else(|| {
            git_ui
                .selected_diff
                .as_ref()
                .map(GitDiffSelection::display_title)
        })
        .unwrap_or_else(|| "Diff".to_owned());

    let close_btn = chrome::svg_icon_button(
        "inspector-git-diff-close",
        IconName::X,
        ButtonVariant::Ghost,
        theme,
    )
    .on_click(cx.listener(|this, _ev, _window, cx| {
        this.clear_git_diff_preview(cx);
    }));

    let mut header_left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(5.0))
        .overflow_hidden()
        .child(icons::icon_xs(IconName::Diff, theme.text_muted))
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_secondary)
                .child(SharedString::from(title)),
        );

    if let Some((badge_label, badge_tone)) =
        diff_kind_badge(model.loaded_git_diff_staged, git_ui.selected_diff.as_ref())
    {
        header_left = header_left.child(chrome::badge(badge_label, badge_tone, theme));
    }

    let mut header_right = div().flex_shrink_0().flex().items_center().gap(px(4.0));
    if let Some(p) = parsed
        && (p.added_lines > 0 || p.removed_lines > 0)
    {
        header_right =
            header_right.child(render_diff_stat_pill(p.added_lines, p.removed_lines, theme));
    }
    if let Some((_, diff_text)) = loaded
        && !diff_text.trim().is_empty()
    {
        header_right = header_right.child(chrome::copy_button_with_feedback(
            "inspector-git-diff-copy",
            "Copy",
            diff_text.clone(),
            theme,
            cx,
        ));
    }
    header_right = header_right.child(close_btn);

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(MedalTheme::space_2())
        .px(MedalTheme::space_3())
        .py(px(5.0))
        .bg(theme.bg_sidebar)
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(header_left)
        .child(header_right)
}

fn render_git_diff_body(
    git_ui: &GitTabState,
    model: &SessionModel,
    parsed: Option<&crate::ui::primitives::diff_view::ParsedDiff>,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> AnyElement {
    if model.git_diff_loading {
        return div()
            .id("inspector-git-diff-loading")
            .debug_selector(|| "inspector-git-diff-loading".into())
            .flex_1()
            .w_full()
            .flex()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .text_size(MedalTheme::text_xs())
            .text_color(theme.text_muted)
            .child(icons::icon_xs(IconName::RefreshCw, theme.text_muted))
            .child("Loading diff…")
            .into_any_element();
    }

    if let Some(err) = model.git_diff_error.as_deref() {
        let retry_btn = git_ui.selected_diff.is_some().then(|| {
            icon_label_button(
                "inspector-git-diff-retry",
                IconName::RotateCcw,
                "Retry",
                ButtonVariant::Secondary,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(|this, _ev, _window, cx| {
                this.retry_selected_git_diff(cx);
            }))
        });
        return div()
            .id("inspector-git-diff-error")
            .debug_selector(|| "inspector-git-diff-error".into())
            .flex_1()
            .w_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(MedalTheme::space_2())
            .p(MedalTheme::space_3())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(MedalTheme::text_xs())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.danger)
                    .child(icons::icon_sm(IconName::AlertTriangle, theme.danger))
                    .child("Failed to load diff"),
            )
            .child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_secondary)
                    .child(SharedString::from(err.to_owned())),
            )
            .children(retry_btn)
            .into_any_element();
    }

    if let Some(parsed_diff) = parsed {
        let weak = cx.weak_entity();
        let on_expand: DiffExpandHandler = Arc::new(move |_window, cx| {
            let _ = weak.update(cx, super::InspectorView::expand_git_diff);
        });
        return div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .p(MedalTheme::space_2())
            .overflow_hidden()
            .child(render_scrollable_parsed_diff(
                ScrollableDiffIds {
                    card: "git-diff",
                    viewport: "inspector-git-diff-scroll",
                    scrollbar_y: "inspector-git-diff-scrollbar-y",
                    scrollbar_x: "inspector-git-diff-scrollbar-x",
                },
                parsed_diff,
                &git_ui.diff_scroll,
                &git_ui.diff_scrollbar_state,
                theme,
                Some(on_expand),
            ))
            .into_any_element();
    }

    div()
        .flex_1()
        .w_full()
        .flex()
        .items_center()
        .justify_center()
        .text_size(MedalTheme::text_xs())
        .text_color(theme.text_muted)
        .child("No textual diff.")
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    use gpui::TestAppContext;

    use super::*;
    use crate::runtime::protocol::{BridgeEvent, UiCommand};
    use crate::state::SessionViewModel;
    use crate::state::types::{InspectorTab, TabId};
    use crate::ui::inspector::InspectorEvent;

    fn sample_pr() -> PullRequestView {
        PullRequestView {
            number: 42,
            title: "Add Git & Terminal inspector".to_owned(),
            state: "OPEN".to_owned(),
            url: "https://github.com/medal/medal/pull/42".to_owned(),
            head_ref: "feat/inspector".to_owned(),
            base_ref: "main".to_owned(),
            is_draft: false,
            review_decision: Some("APPROVED".to_owned()),
            checks_passed: 3,
            checks_failed: 0,
            checks_pending: 1,
        }
    }

    #[test]
    fn formats_ahead_behind_pr_badges_and_file_badges() {
        assert_eq!(
            format_ahead_behind(Some("origin/main"), 3, 1).as_deref(),
            Some("↑3 ↓1")
        );
        assert_eq!(format_ahead_behind(None, 2, 0).as_deref(), Some("↑2"));
        assert_eq!(format_ahead_behind(None, 0, 4).as_deref(), Some("↓4"));
        assert_eq!(
            format_ahead_behind(Some("origin/main"), 0, 0).as_deref(),
            Some("synced")
        );
        assert_eq!(format_ahead_behind(None, 0, 0), None);

        let mut pr = sample_pr();
        assert_eq!(format_pr_state_badge(&pr), ("Open", BadgeTone::Success));
        pr.is_draft = true;
        assert_eq!(format_pr_state_badge(&pr), ("Draft", BadgeTone::Neutral));
        pr.is_draft = false;
        pr.state = "MERGED".to_owned();
        assert_eq!(format_pr_state_badge(&pr), ("Merged", BadgeTone::Info));
        pr.state = "CLOSED".to_owned();
        assert_eq!(format_pr_state_badge(&pr), ("Closed", BadgeTone::Danger));

        assert_eq!(
            format_review_decision_badge("APPROVED"),
            ("Approved", BadgeTone::Success)
        );
        assert_eq!(
            format_review_decision_badge("CHANGES_REQUESTED"),
            ("Changes requested", BadgeTone::Danger)
        );
        assert_eq!(
            format_review_decision_badge("REVIEW_REQUIRED"),
            ("Review required", BadgeTone::Warning)
        );

        let checks = format_pr_checks_summary(&pr).expect("checks summary");
        assert_eq!(
            checks,
            ("3 passed · 1 pending".to_owned(), BadgeTone::Warning)
        );

        let staged_file = GitFileEntry {
            path: "src/lib.rs".to_owned(),
            code: "M ".to_owned(),
            kind: GitFileChangeKind::Modified,
            staged: true,
            untracked: false,
        };
        assert_eq!(
            git_file_status_badge(&staged_file),
            ("staged", BadgeTone::Success)
        );
        assert_eq!(git_file_kind_char(staged_file.kind), "M");

        let untracked_file = GitFileEntry {
            path: "notes.txt".to_owned(),
            code: "??".to_owned(),
            kind: GitFileChangeKind::Untracked,
            staged: false,
            untracked: true,
        };
        assert_eq!(
            git_file_status_badge(&untracked_file),
            ("untracked", BadgeTone::Info)
        );
    }

    #[test]
    fn review_scope_choice_resolves_base_fallback_order() {
        assert_eq!(
            GitReviewScopeChoice::Uncommitted.to_review_scope("", None),
            ReviewScope::Uncommitted
        );
        assert_eq!(
            GitReviewScopeChoice::Head.to_review_scope("", None),
            ReviewScope::Commit("HEAD".to_owned())
        );
        assert_eq!(
            GitReviewScopeChoice::Base.to_review_scope(" develop ", Some("main")),
            ReviewScope::BaseBranch("develop".to_owned())
        );
        assert_eq!(
            GitReviewScopeChoice::Base.to_review_scope("   ", Some("release")),
            ReviewScope::BaseBranch("release".to_owned())
        );
        assert_eq!(
            GitReviewScopeChoice::Base.to_review_scope("", None),
            ReviewScope::BaseBranch("main".to_owned())
        );
    }

    fn sample_git_overview() -> GitOverviewView {
        GitOverviewView {
            is_git_repo: true,
            branches: vec!["feat/review".into(), "master".into()],
            branch: Some("feat/review".into()),
            upstream: Some("origin/feat/review".into()),
            ahead: 1,
            behind: 0,
            files: vec![
                GitFileEntry {
                    path: "src/a.rs".into(),
                    code: "M ".into(),
                    kind: GitFileChangeKind::Modified,
                    staged: true,
                    untracked: false,
                },
                GitFileEntry {
                    path: "src/b.rs".into(),
                    code: " M".into(),
                    kind: GitFileChangeKind::Modified,
                    staged: false,
                    untracked: false,
                },
            ],
            commits: Vec::new(),
            pr_state: GhAvailability::NoPr,
        }
    }

    #[gpui::test]
    fn git_tab_emits_tagged_diffs_and_reviews_with_instructions(cx: &mut TestAppContext) {
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/repo"), cx));
        let inspector = cx.new(|cx| InspectorView::new(session.clone(), InspectorTab::Git, cx));

        let emitted: Rc<RefCell<Vec<InspectorEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_clone = Rc::clone(&emitted);
        let _sub = cx.update(|cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(BridgeEvent::GitOverviewUpdated(sample_git_overview()), cx);
                let _ = vm.apply_event(
                    BridgeEvent::GitBaseBranchDetected(Some("master".into())),
                    cx,
                );
            });
            cx.subscribe(&inspector, move |_view, event: &InspectorEvent, _cx| {
                emitted_clone.borrow_mut().push(event.clone());
            })
        });

        cx.update(|cx| {
            inspector.update(cx, |view, cx| {
                view.select_git_file_diff("src/a.rs".to_owned(), true, cx);
                view.select_git_commit_diff("abcdef123456".to_owned(), cx);
                view.select_git_branch_diff("master", cx);

                // Review uses detected default base branch ("master") + custom instructions.
                view.git_state()
                    .review_instructions_input
                    .update(cx, |ed, cx| ed.set_text("focus on concurrency", cx));
                view.set_git_review_scope(GitReviewScopeChoice::Base, cx);
                view.trigger_code_review(cx);
            });
        });

        // Clear review_submitting via CodeReviewFailed (same error twice must NEVER deadlock).
        let first_seq = cx.update(|cx| session.read(cx).model.review_request_seq);
        cx.update(|cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::CodeReviewFailed {
                        request_seq: first_seq,
                        error: "no diff found".into(),
                    },
                    cx,
                );
            });
            inspector.update(cx, |view, cx| {
                view.trigger_commit_review("deadbeef".into(), cx);
            });
        });

        let events = emitted.borrow();
        assert!(matches!(
            &events[0],
            InspectorEvent::SendCommand(UiCommand::LoadGitFileDiffWithId {
                request_id,
                path,
                staged: true,
            }) if *request_id > 0 && path == "src/a.rs"
        ));
        assert!(matches!(
            &events[1],
            InspectorEvent::SendCommand(UiCommand::LoadGitCommitDiffWithId {
                request_id,
                sha,
            }) if *request_id > 0 && sha == "abcdef123456"
        ));
        assert!(matches!(
            &events[2],
            InspectorEvent::SendCommand(UiCommand::LoadGitBranchDiff {
                request_id,
                base_ref,
            }) if *request_id > 0 && base_ref == "master"
        ));
        assert!(matches!(
            &events[3],
            InspectorEvent::SendCommand(UiCommand::RunCodeReviewWithSeq {
                scope: ReviewScope::BaseBranch(base),
                instructions: Some(instr),
                request_seq,
            }) if base == "master" && instr == "focus on concurrency" && *request_seq == first_seq
        ));
        assert!(matches!(
            &events[4],
            InspectorEvent::SendCommand(UiCommand::ReviewCommit {
                sha,
                instructions: Some(instr),
                request_seq,
            }) if sha == "deadbeef" && instr == "focus on concurrency" && *request_seq > first_seq
        ));
    }

    #[gpui::test]
    fn git_tab_emits_working_tree_stage_commit_and_push_commands(cx: &mut TestAppContext) {
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/repo"), cx));
        let inspector = cx.new(|cx| InspectorView::new(session.clone(), InspectorTab::Git, cx));

        let emitted: Rc<RefCell<Vec<InspectorEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_clone = Rc::clone(&emitted);
        let _sub = cx.update(|cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(BridgeEvent::GitOverviewUpdated(sample_git_overview()), cx);
            });
            cx.subscribe(&inspector, move |_view, event: &InspectorEvent, _cx| {
                emitted_clone.borrow_mut().push(event.clone());
            })
        });

        cx.update(|cx| {
            inspector.update(cx, |view, cx| view.stage_git_file("src/b.rs".into(), cx));
            session.update(cx, |vm, cx| {
                let ov = vm.model.git_overview.clone().unwrap();
                let _ = vm.apply_event(
                    BridgeEvent::GitActionFinished {
                        action: "stage".into(),
                        result: Ok(ov),
                    },
                    cx,
                );
            });
            inspector.update(cx, |view, cx| {
                view.git_state()
                    .commit_message_input
                    .update(cx, |ed, cx| ed.set_text("feat: stage test", cx));
                view.submit_git_commit(cx);
            });
            session.update(cx, |vm, cx| {
                let ov = vm.model.git_overview.clone().unwrap();
                let _ = vm.apply_event(
                    BridgeEvent::GitActionFinished {
                        action: "commit".into(),
                        result: Ok(ov),
                    },
                    cx,
                );
            });
            inspector.update(cx, InspectorView::push_git_branch);
        });

        let events = emitted.borrow();
        assert!(matches!(
            &events[0],
            InspectorEvent::SendCommand(UiCommand::GitStageFile { path }) if path == "src/b.rs"
        ));
        assert!(matches!(
            &events[1],
            InspectorEvent::SendCommand(UiCommand::GitCommit { message }) if message == "feat: stage test"
        ));
        assert!(matches!(
            &events[2],
            InspectorEvent::SendCommand(UiCommand::GitPush)
        ));
    }

    #[gpui::test]
    fn git_tab_renders_diff_loading_and_error_states_explicitly(cx: &mut TestAppContext) {
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/repo"), cx));
        let (inspector, vcx) =
            cx.add_window_view(|_, cx| InspectorView::new(session.clone(), InspectorTab::Git, cx));

        vcx.update(|_, cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::GitOverviewUpdated(GitOverviewView {
                        is_git_repo: true,
                        branches: vec!["main".into()],
                        branch: Some("main".into()),
                        upstream: None,
                        ahead: 0,
                        behind: 0,
                        files: vec![GitFileEntry {
                            path: "src/lib.rs".into(),
                            code: " M".into(),
                            kind: GitFileChangeKind::Modified,
                            staged: false,
                            untracked: false,
                        }],
                        commits: Vec::new(),
                        pr_state: GhAvailability::NoPr,
                    }),
                    cx,
                );
            });
            inspector.update(cx, |view, cx| {
                view.select_git_file_diff("src/lib.rs".into(), false, cx);
            });
        });
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("inspector-git-diff-loading").is_some());

        let req_id = vcx.update(|_, cx| session.read(cx).model.git_diff_request_id);
        vcx.update(|_, cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::GitDiffResult {
                        request_id: req_id,
                        title: "src/lib.rs".into(),
                        staged: Some(false),
                        result: Err("git diff timed out".into()),
                    },
                    cx,
                );
            });
        });
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("inspector-git-diff-loading").is_none());
        assert!(vcx.debug_bounds("inspector-git-diff-error").is_some());
    }

    #[gpui::test]
    fn git_tab_creates_pr_and_auto_closes_form(cx: &mut TestAppContext) {
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/repo"), cx));
        let inspector = cx.new(|cx| InspectorView::new(session.clone(), InspectorTab::Git, cx));

        let emitted: Rc<RefCell<Vec<InspectorEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_clone = Rc::clone(&emitted);
        let _sub = cx.update(|cx| {
            cx.subscribe(&inspector, move |_view, event: &InspectorEvent, _cx| {
                emitted_clone.borrow_mut().push(event.clone());
            })
        });

        cx.update(|cx| {
            inspector.update(cx, |view, cx| {
                view.toggle_pr_form(cx);
                view.toggle_pr_draft(cx);
                view.git_state()
                    .pr_title_input
                    .update(cx, |ed, cx| ed.set_text("  Add Git inspector  ", cx));
                view.git_state()
                    .pr_base_input
                    .update(cx, |ed, cx| ed.set_text("main", cx));
                view.git_state()
                    .pr_body_input
                    .update(cx, |ed, cx| ed.set_text("Summary body", cx));
                view.submit_create_pr(cx);
            });
        });

        {
            let events = emitted.borrow();
            assert_eq!(events.len(), 1);
            assert!(matches!(
                &events[0],
                InspectorEvent::SendCommand(UiCommand::CreateGitHubPr {
                    title,
                    body,
                    base: Some(base),
                    draft: true,
                }) if title == "Add Git inspector" && body == "Summary body" && base == "main"
            ));
        }

        // Receiving PrCreated(Ok(...)) closes and clears the Create PR form automatically.
        let url = "https://github.com/medal/medal/pull/99".to_owned();
        cx.update(|cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(BridgeEvent::PrCreated(Ok(url)), cx);
            });
        });
        cx.run_until_parked();

        cx.update(|cx| {
            let git = inspector.read(cx).git_state();
            assert_eq!(git.pr_form_mode, PrFormMode::Closed);
            assert_eq!(git.pr_title_input.read(cx).text(), "");
        });
    }

    fn seed_wide_long_git_diff(
        session: &Entity<SessionViewModel>,
        inspector: &Entity<InspectorView>,
        vcx: &mut gpui::VisualTestContext,
    ) {
        use std::fmt::Write as _;

        let mut wide_long_diff = String::from(
            "diff --git a/src/lib.rs b/src/lib.rs\n--- a/src/lib.rs\n+++ b/src/lib.rs\n@@ -1,1 +1,120 @@\n",
        );
        let long_tail = "segment_value_".repeat(16);
        for line_no in 1..=120 {
            let _ = writeln!(wide_long_diff, "+let line_{line_no} = \"{long_tail}\";");
        }

        vcx.update(|_, cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::GitOverviewUpdated(GitOverviewView {
                        is_git_repo: true,
                        branch: Some("main".into()),
                        upstream: None,
                        ahead: 0,
                        behind: 0,
                        branches: vec!["main".into()],
                        files: vec![
                            GitFileEntry {
                                path: "src/lib.rs".into(),
                                code: " M".into(),
                                kind: GitFileChangeKind::Modified,
                                staged: false,
                                untracked: false,
                            },
                            GitFileEntry {
                                path: "src/other.rs".into(),
                                code: " M".into(),
                                kind: GitFileChangeKind::Modified,
                                staged: false,
                                untracked: false,
                            },
                        ],
                        commits: Vec::new(),
                        pr_state: GhAvailability::NoPr,
                    }),
                    cx,
                );
            });
            inspector.update(cx, |view, cx| {
                view.select_git_file_diff("src/lib.rs".into(), false, cx);
            });
        });

        let req_id = vcx.update(|_, cx| session.read(cx).model.git_diff_request_id);
        vcx.update(|_, cx| {
            session.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::GitDiffResult {
                        request_id: req_id,
                        title: "src/lib.rs".into(),
                        staged: Some(false),
                        result: Ok(wide_long_diff),
                    },
                    cx,
                );
            });
        });
        vcx.run_until_parked();
    }

    #[gpui::test]
    fn git_diff_scrolls_independently_on_both_axes_and_supports_scrollbar_drag(
        cx: &mut TestAppContext,
    ) {
        use gpui::{
            Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ScrollDelta,
            ScrollWheelEvent, TouchPhase,
        };

        cx.update(|cx| cx.set_global(MedalTheme::dark()));
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/repo"), cx));
        let (inspector, vcx) = cx.add_window_view(|_window, cx| {
            InspectorView::new(session.clone(), InspectorTab::Git, cx)
        });
        seed_wide_long_git_diff(&session, &inspector, vcx);

        let viewport_bounds = vcx
            .debug_bounds("inspector-git-diff-scroll")
            .expect("git diff viewport bounds");
        let vertical_bar = vcx
            .debug_bounds("inspector-git-diff-scrollbar-y")
            .expect("vertical scrollbar bounds");
        let horizontal_bar = vcx
            .debug_bounds("inspector-git-diff-scrollbar-x")
            .expect("horizontal scrollbar bounds");

        let max_offset =
            vcx.update(|_, cx| inspector.read(cx).git_state().diff_scroll.max_offset());
        assert!(max_offset.height > px(50.0), "got {max_offset:?}");
        assert!(max_offset.width > px(50.0), "got {max_offset:?}");

        // Pure vertical wheel scroll must move only Y (never hijacked sideways).
        vcx.simulate_event(ScrollWheelEvent {
            position: viewport_bounds.center(),
            delta: ScrollDelta::Pixels(point(px(0.0), px(-80.0))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
        });
        vcx.run_until_parked();
        let after_vertical =
            vcx.update(|_, cx| inspector.read(cx).git_state().diff_scroll.offset());
        assert!(after_vertical.y < px(-10.0), "got {after_vertical:?}");
        assert_eq!(after_vertical.x, px(0.0));

        // Pure horizontal wheel scroll must move only X (never hijacked vertically).
        vcx.simulate_event(ScrollWheelEvent {
            position: viewport_bounds.center(),
            delta: ScrollDelta::Pixels(point(px(-60.0), px(0.0))),
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
        });
        vcx.run_until_parked();
        let after_horizontal =
            vcx.update(|_, cx| inspector.read(cx).git_state().diff_scroll.offset());
        assert!(after_horizontal.x < px(-10.0), "got {after_horizontal:?}");
        assert_eq!(after_horizontal.y, after_vertical.y);

        // Dragging the vertical scrollbar thumb scrolls further down.
        let drag_start = point(vertical_bar.center().x, vertical_bar.origin.y + px(10.0));
        let drag_end = point(drag_start.x, vertical_bar.bottom() - px(25.0));
        vcx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: drag_start,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });
        vcx.simulate_event(MouseMoveEvent {
            position: drag_end,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::default(),
        });
        vcx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position: drag_end,
            modifiers: Modifiers::default(),
            click_count: 1,
        });
        vcx.run_until_parked();
        let after_drag = vcx.update(|_, cx| inspector.read(cx).git_state().diff_scroll.offset());
        assert!(after_drag.y < after_horizontal.y - px(20.0));

        // Clicking near the right end of the horizontal scrollbar track jumps right.
        let track_click = point(horizontal_bar.right() - px(24.0), horizontal_bar.center().y);
        vcx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: track_click,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });
        vcx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position: track_click,
            modifiers: Modifiers::default(),
            click_count: 1,
        });
        vcx.run_until_parked();
        let after_jump = vcx.update(|_, cx| inspector.read(cx).git_state().diff_scroll.offset());
        assert!(after_jump.x < after_drag.x - px(20.0));

        // Switching to another file diff resets scroll offset back to top-left.
        vcx.update(|_, cx| {
            inspector.update(cx, |view, cx| {
                view.select_git_file_diff("src/other.rs".into(), false, cx);
            });
        });
        vcx.run_until_parked();
        assert_eq!(
            vcx.update(|_, cx| inspector.read(cx).git_state().diff_scroll.offset()),
            point(px(0.0), px(0.0))
        );
    }
}
