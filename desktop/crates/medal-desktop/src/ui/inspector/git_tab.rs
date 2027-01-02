//! Git & Pull Request inspector tab displaying branch/upstream status, GitHub PR status and
//! inline PR creation, AI code review triggers, working-tree file diffs, and recent commits.

use std::path::Path;

use gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _,
    div, px,
};

use crate::runtime::protocol::{
    GhAvailability, GitCommitEntry, GitFileChangeKind, GitFileEntry, GitOverviewView,
    PullRequestView, ReviewScope, UiCommand,
};
use crate::theme::MedalTheme;
use crate::ui::inspector::changes_tab::split_display_path;
use crate::ui::inspector::{InspectorEvent, InspectorView, disabled_button};
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, TextEditor, chrome, render_unified_diff,
};

/// Maximum diff lines displayed inside the Git inspector unified diff pane.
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
    pub fn to_review_scope(self, base_override: &str, pr_base_ref: Option<&str>) -> ReviewScope {
        match self {
            Self::Uncommitted => ReviewScope::Uncommitted,
            Self::Base => {
                let effective = Some(base_override.trim())
                    .filter(|s| !s.is_empty())
                    .or_else(|| pr_base_ref.map(str::trim).filter(|s| !s.is_empty()))
                    .unwrap_or("main");
                ReviewScope::BaseBranch(effective.to_owned())
            }
            Self::Head => ReviewScope::Commit("HEAD".to_owned()),
        }
    }
}

/// Currently selected working-tree file or commit in the Git inspector tab.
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
pub(super) struct GitTabState {
    pub(super) sub_section: GitSubSection,
    pub(super) review_scope: GitReviewScopeChoice,
    pub(super) review_submitting: bool,
    pub(super) review_error_seq: u64,
    pub(super) pr_submit_error_seq: u64,
    pub(super) pr_form_mode: PrFormMode,
    pub(super) pr_draft: bool,
    pub(super) copied_pr_url: Option<String>,
    pub(super) selected_diff: Option<GitDiffSelection>,
    pub(super) switch_requested: bool,
    pub(super) branch_input: Entity<TextEditor>,
    pub(super) pr_title_input: Entity<TextEditor>,
    pub(super) pr_base_input: Entity<TextEditor>,
    pub(super) pr_body_input: Entity<TextEditor>,
    pub(super) review_base_input: Entity<TextEditor>,
}

impl GitTabState {
    pub(super) fn new(cx: &mut Context<InspectorView>) -> Self {
        let pr_title_input = cx.new(|cx| TextEditor::single_line("PR title", cx));
        let pr_base_input = cx.new(|cx| TextEditor::single_line("Base branch (optional)", cx));
        let pr_body_input = cx.new(|cx| TextEditor::multiline("Description (optional)", 2, 5, cx));
        let review_base_input =
            cx.new(|cx| TextEditor::single_line("Base branch (default: main)", cx));

        Self {
            sub_section: GitSubSection::Files,
            review_scope: GitReviewScopeChoice::Uncommitted,
            review_submitting: false,
            review_error_seq: 0,
            pr_submit_error_seq: 0,
            pr_form_mode: PrFormMode::Closed,
            pr_draft: false,
            copied_pr_url: None,
            selected_diff: None,
            switch_requested: false,
            branch_input: cx.new(|cx| TextEditor::single_line("Find or create branch…", cx)),
            pr_title_input,
            pr_base_input,
            pr_body_input,
            review_base_input,
        }
    }

    pub(super) fn has_composing_editor(&self, cx: &App) -> bool {
        self.branch_input.read(cx).is_composing()
            || self.pr_title_input.read(cx).is_composing()
            || self.pr_base_input.read(cx).is_composing()
            || self.pr_body_input.read(cx).is_composing()
            || self.review_base_input.read(cx).is_composing()
    }

    pub(super) fn has_focused_editor(&self, window: &gpui::Window, cx: &App) -> bool {
        self.branch_input.read(cx).is_focused(window)
            || self.pr_title_input.read(cx).is_focused(window)
            || self.pr_base_input.read(cx).is_focused(window)
            || self.pr_body_input.read(cx).is_focused(window)
            || self.review_base_input.read(cx).is_focused(window)
    }

    pub(super) fn reset_for_session(&mut self, cx: &mut Context<InspectorView>) {
        self.branch_input.update(cx, TextEditor::clear);
        self.switch_requested = false;
        self.sub_section = GitSubSection::Files;
        self.review_scope = GitReviewScopeChoice::Uncommitted;
        self.review_submitting = false;
        self.review_error_seq = 0;
        self.pr_submit_error_seq = 0;
        self.pr_form_mode = PrFormMode::Closed;
        self.pr_draft = false;
        self.copied_pr_url = None;
        self.selected_diff = None;
        self.pr_title_input.update(cx, TextEditor::clear);
        self.pr_base_input.update(cx, TextEditor::clear);
        self.pr_body_input.update(cx, TextEditor::clear);
        self.review_base_input.update(cx, TextEditor::clear);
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
    cx: &mut Context<InspectorView>,
) -> AnyElement {
    let (overview, fallback_branch, loaded_diff, last_pr_result, is_busy) = {
        let vm = view.session().read(cx);
        (
            vm.model.git_overview.clone(),
            vm.model.git_branch.clone(),
            vm.model.loaded_git_diff.clone(),
            vm.model.last_pr_result.clone(),
            vm.model.is_busy,
        )
    };

    let Some(overview) = overview else {
        return render_unloaded_state(fallback_branch.as_deref(), theme, cx);
    };

    if !overview.is_git_repo {
        return div()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .child(render_git_header(None, None, 0, 0, theme, cx))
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
            .into_any_element();
    }

    let header = render_git_header(
        overview.branch.as_deref().or(fallback_branch.as_deref()),
        overview.upstream.as_deref(),
        overview.ahead,
        overview.behind,
        theme,
        cx,
    );

    let pr_card = render_pr_card(view, &overview.pr_state, last_pr_result.as_ref(), theme, cx);
    let review_strip = render_review_strip(view, &overview, is_busy, theme, cx);
    let work_section = render_work_and_commits_section(view, &overview, theme, cx);

    let mut upper = div()
        .id("inspector-git-scroll")
        .w_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_2())
        .p(MedalTheme::space_2())
        .child(render_branch_picker(view, &overview, theme, cx))
        .child(pr_card)
        .child(review_strip)
        .child(work_section);

    if loaded_diff.is_some() {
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

    if let Some((title, diff_text)) = loaded_diff.as_ref() {
        root = root
            .child(chrome::divider(theme))
            .child(render_git_diff_pane(title, diff_text, theme, cx));
    }

    root.into_any_element()
}

fn render_branch_picker(
    view: &InspectorView,
    overview: &GitOverviewView,
    theme: &MedalTheme,
    cx: &Context<InspectorView>,
) -> Div {
    let model = &view.session().read(cx).model;
    let input = &view.git_state().branch_input;
    let name = input.read(cx).text().trim().to_owned();
    let needle = name.to_lowercase();
    let disabled = model.branch_pending || model.is_busy;
    let mut controls = div()
        .w_full()
        .flex()
        .items_center()
        .gap(px(6.))
        .child(div().flex_1().min_w_0().child(input.clone()));
    if !disabled
        && !name.is_empty()
        && !overview.branches.contains(&name)
        && overview.branch.as_ref() != Some(&name)
    {
        controls = controls.child(
            chrome::button(
                "git-create-branch",
                "+ Create",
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
        "Local branches"
    };
    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap(px(6.))
        .text_size(MedalTheme::text_xs())
        .text_color(theme.text_secondary)
        .child(div().font_weight(FontWeight::SEMIBOLD).child(label))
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
        .max_h(px(116.))
        .overflow_y_scroll();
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
            .h(px(28.))
            .px(px(7.))
            .gap(px(6.))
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
            row = row.bg(theme.bg_surface_active).child("✓");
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

fn render_unloaded_state(
    fallback_branch: Option<&str>,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> AnyElement {
    div()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(render_git_header(fallback_branch, None, 0, 0, theme, cx))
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
                    chrome::button(
                        "inspector-git-load-now",
                        "Refresh",
                        ButtonVariant::Secondary,
                        ButtonSize::Sm,
                        theme,
                    )
                    .on_click(cx.listener(|_this, _ev, _window, cx| {
                        cx.emit(InspectorEvent::SendCommand(UiCommand::RefreshGitOverview));
                    })),
                ),
        )
        .into_any_element()
}

fn render_git_header(
    branch: Option<&str>,
    upstream: Option<&str>,
    ahead: usize,
    behind: usize,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let branch_label = branch
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .map_or_else(|| "Git".to_owned(), |b| format!("⎇ {b}"));

    let mut left = div()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(6.0))
        .overflow_hidden()
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_sm())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_primary)
                .child(SharedString::from(branch_label)),
        );

    if let Some(ab) = format_ahead_behind(upstream, ahead, behind) {
        let tone = if ahead > 0 || behind > 0 {
            BadgeTone::Accent
        } else {
            BadgeTone::Neutral
        };
        left = left.child(chrome::pill(ab, tone, theme));
    }

    let refresh_btn =
        chrome::icon_button("inspector-git-refresh", "↻", ButtonVariant::Ghost, theme).on_click(
            cx.listener(|_this, _ev, _window, cx| {
                cx.emit(InspectorEvent::SendCommand(UiCommand::RefreshGitOverview));
            }),
        );

    div()
        .w_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(MedalTheme::space_2())
        .px(MedalTheme::space_3())
        .py(MedalTheme::space_2())
        .border_b_1()
        .border_color(theme.border_subtle)
        .child(left)
        .child(refresh_btn)
}

fn render_pr_card(
    view: &InspectorView,
    pr_state: &GhAvailability,
    last_pr_result: Option<&Result<String, String>>,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    match pr_state {
        GhAvailability::Loading => render_quiet_pr_note("Checking pull request…", theme),
        GhAvailability::Ready(pr) => render_existing_pr_card(view, pr, theme, cx),
        GhAvailability::NoPr => render_no_pr_card(view, last_pr_result, theme, cx),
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
        .px(MedalTheme::space_2())
        .py(px(6.0))
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border_subtle)
        .text_size(MedalTheme::text_xs())
        .text_color(theme.text_muted)
        .child(message.into())
}

fn render_existing_pr_card(
    view: &InspectorView,
    pr: &PullRequestView,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let (state_label, state_tone) = format_pr_state_badge(pr);
    let checks_summary = format_pr_checks_summary(pr);
    let is_copied = view.git_state().copied_pr_url.as_deref() == Some(pr.url.as_str());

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

    let copy_label = if is_copied { "Copied" } else { "Copy URL" };
    let url_for_copy = pr.url.clone();
    let copy_btn = chrome::button(
        "inspector-git-copy-pr-url",
        copy_label,
        ButtonVariant::Ghost,
        ButtonSize::Sm,
        theme,
    )
    .on_click(cx.listener(move |this, _ev, _window, cx| {
        this.copy_pr_url(url_for_copy.clone(), cx);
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
                .items_start()
                .justify_between()
                .gap(px(6.0))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(MedalTheme::text_sm())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_primary)
                        .child(SharedString::from(format!("#{} {}", pr.number, pr.title))),
                )
                .child(copy_btn),
        )
        .child(badges);

    if !pr.head_ref.is_empty() && !pr.base_ref.is_empty() {
        card = card.child(
            div()
                .font_family(MedalTheme::mono_font())
                .text_size(px(10.5))
                .text_color(theme.text_muted)
                .overflow_hidden()
                .whitespace_nowrap()
                .child(SharedString::from(format!(
                    "{} → {}",
                    pr.head_ref, pr.base_ref
                ))),
        );
    }

    card
}

fn render_no_pr_card(
    view: &InspectorView,
    last_pr_result: Option<&Result<String, String>>,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let git = view.git_state();
    let form_open = git.pr_form_mode != PrFormMode::Closed;
    let submitting = git.pr_form_mode == PrFormMode::Submitting;

    let toggle_label = if form_open { "Close" } else { "Create PR" };
    let toggle_btn = chrome::button(
        "inspector-git-toggle-pr-form",
        toggle_label,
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
        card = card.child(render_pr_create_form(view, submitting, theme, cx));
    }

    if let Some(result) = last_pr_result {
        card = card.child(render_pr_result_banner(view, result, theme, cx));
    }

    card
}

fn render_pr_create_form(
    view: &InspectorView,
    submitting: bool,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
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
        chrome::button(
            "inspector-git-submit-pr",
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
        .child(git.pr_base_input.clone())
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
    view: &InspectorView,
    result: &Result<String, String>,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    match result {
        Ok(url) => {
            let is_copied = view.git_state().copied_pr_url.as_deref() == Some(url.as_str());
            let copy_url = url.clone();
            let copy_btn = chrome::button(
                "inspector-git-copy-created-pr-url",
                if is_copied { "Copied" } else { "Copy" },
                ButtonVariant::Ghost,
                ButtonSize::Sm,
                theme,
            )
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                this.copy_pr_url(copy_url.clone(), cx);
            }));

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
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.success)
                        .child(SharedString::from(compact_single_line(url, 80))),
                )
                .child(copy_btn)
        }
        Err(err) => div()
            .w_full()
            .px(MedalTheme::space_2())
            .py(px(5.0))
            .rounded(MedalTheme::radius_sm())
            .bg(theme.danger_subtle)
            .border_1()
            .border_color(theme.danger.opacity(0.35))
            .text_size(MedalTheme::text_xs())
            .text_color(theme.danger)
            .child(SharedString::from(compact_single_line(err, 140))),
    }
}

fn render_review_strip(
    view: &InspectorView,
    overview: &GitOverviewView,
    is_busy: bool,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let selected_scope = view.git_state().review_scope;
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

    let review_btn: AnyElement = if is_busy || view.git_state().review_submitting {
        disabled_button(
            if view.git_state().review_submitting {
                "Reviewing…"
            } else {
                "Review with AI"
            },
            ButtonSize::Sm,
            theme,
        )
        .into_any_element()
    } else {
        chrome::button(
            "inspector-git-run-review",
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

    let mut strip = div()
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
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .child(scope_pills)
                .child(review_btn),
        );

    if selected_scope == GitReviewScopeChoice::Base {
        let pr_base_hint = match &overview.pr_state {
            GhAvailability::Ready(pr) if !pr.base_ref.trim().is_empty() => {
                format!("Base: {}", pr.base_ref)
            }
            _ => "Base: main".to_owned(),
        };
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
                        .child(view.git_state().review_base_input.clone()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(10.5))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(pr_base_hint)),
                ),
        );
    }

    strip
}

fn render_work_and_commits_section(
    view: &InspectorView,
    overview: &GitOverviewView,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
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
        GitSubSection::Files => render_git_files_list(view, &overview.files, theme, cx),
        GitSubSection::Commits => render_git_commits_list(view, &overview.commits, theme, cx),
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .child(switcher)
        .child(list)
}

fn render_git_files_list(
    view: &InspectorView,
    files: &[GitFileEntry],
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    if files.is_empty() {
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
            .child("Working tree clean.");
    }

    let selected = view.git_state().selected_diff.as_ref();
    let mut list = div().w_full().flex().flex_col().gap(px(3.0));

    for (idx, entry) in files.iter().enumerate() {
        let is_selected = matches!(
            selected,
            Some(GitDiffSelection::File { path, staged })
                if path == &entry.path && *staged == entry.staged
        );
        list = list.child(render_git_file_row(idx, entry, is_selected, theme, cx));
    }

    list
}

fn render_git_file_row(
    idx: usize,
    entry: &GitFileEntry,
    is_selected: bool,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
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

    let path_for_cmd = entry.path.clone();
    let staged_for_cmd = entry.staged;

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
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(SharedString::from(prefix)),
        );
    }

    div()
        .id(("inspector-git-file", idx))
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
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            this.select_git_file_diff(path_for_cmd.clone(), staged_for_cmd, cx);
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(6.0))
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
                .child(path_el),
        )
        .child(chrome::badge(status_label, status_tone, theme))
        .into_any_element()
}

fn render_git_commits_list(
    view: &InspectorView,
    commits: &[GitCommitEntry],
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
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
    let mut list = div().w_full().flex().flex_col().gap(px(3.0));

    for (idx, commit) in commits.iter().enumerate() {
        let is_selected = matches!(
            selected,
            Some(GitDiffSelection::Commit(sha)) if sha == &commit.sha
        );
        list = list.child(render_git_commit_row(idx, commit, is_selected, theme, cx));
    }

    list
}

fn render_git_commit_row(
    idx: usize,
    commit: &GitCommitEntry,
    is_selected: bool,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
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

    let sha_for_cmd = commit.sha.clone();
    let subject = compact_single_line(&commit.subject, 90);

    div()
        .id(("inspector-git-commit", idx))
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
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            this.select_git_commit_diff(sha_for_cmd.clone(), cx);
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(6.0))
                .overflow_hidden()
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
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.text_primary)
                        .child(SharedString::from(subject)),
                ),
        )
        .child(
            div()
                .flex_shrink_0()
                .whitespace_nowrap()
                .text_size(px(10.5))
                .text_color(theme.text_muted)
                .child(SharedString::from(commit.relative_time.clone())),
        )
        .into_any_element()
}

fn render_git_diff_pane(
    title: &str,
    diff_text: &str,
    theme: &MedalTheme,
    cx: &mut Context<InspectorView>,
) -> Div {
    let close_btn =
        chrome::icon_button("inspector-git-diff-close", "×", ButtonVariant::Ghost, theme).on_click(
            cx.listener(|this, _ev, _window, cx| {
                this.clear_git_diff_preview(cx);
            }),
        );

    let header = div()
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
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_secondary)
                .child(SharedString::from(title.to_owned())),
        )
        .child(close_btn);

    let body: AnyElement = if diff_text.trim().is_empty() {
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
    } else {
        div()
            .id("inspector-git-diff-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .p(MedalTheme::space_2())
            .child(render_unified_diff(
                "git-diff",
                diff_text,
                Some(GIT_DIFF_MAX_LINES),
                theme,
            ))
            .into_any_element()
    };

    div()
        .flex_1()
        .min_h(px(160.0))
        .w_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(header)
        .child(body)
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

    #[gpui::test]
    fn git_tab_emits_diff_and_review_commands(cx: &mut TestAppContext) {
        let session =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/repo"), cx));
        let inspector = cx.new(|cx| InspectorView::new(session, InspectorTab::Git, cx));

        let emitted: Rc<RefCell<Vec<InspectorEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_clone = Rc::clone(&emitted);
        let _sub = cx.update(|cx| {
            cx.subscribe(&inspector, move |_view, event: &InspectorEvent, _cx| {
                emitted_clone.borrow_mut().push(event.clone());
            })
        });

        cx.update(|cx| {
            inspector.update(cx, |view, cx| {
                view.select_git_file_diff("src/main.rs".to_owned(), true, cx);
                view.select_git_commit_diff("abcdef123456".to_owned(), cx);
                view.set_git_review_scope(GitReviewScopeChoice::Uncommitted, cx);
                view.trigger_code_review(cx);
                view.set_git_review_scope(GitReviewScopeChoice::Head, cx);
                view.trigger_code_review(cx);
                view.set_git_review_scope(GitReviewScopeChoice::Base, cx);
                view.git_state()
                    .review_base_input
                    .update(cx, |ed, cx| ed.set_text("release/v2", cx));
                view.trigger_code_review(cx);
            });
        });

        let events = emitted.borrow();
        assert_eq!(events.len(), 5);
        assert!(matches!(
            &events[0],
            InspectorEvent::SendCommand(UiCommand::LoadGitFileDiff { path, staged: true })
                if path == "src/main.rs"
        ));
        assert!(matches!(
            &events[1],
            InspectorEvent::SendCommand(UiCommand::LoadGitCommitDiff { sha })
                if sha == "abcdef123456"
        ));
        assert!(matches!(
            &events[2],
            InspectorEvent::SendCommand(UiCommand::RunCodeReview {
                scope: ReviewScope::Uncommitted,
                instructions: None,
            })
        ));
        assert!(matches!(
            &events[3],
            InspectorEvent::SendCommand(UiCommand::RunCodeReview {
                scope: ReviewScope::Commit(sha),
                instructions: None,
            }) if sha == "HEAD"
        ));
        assert!(matches!(
            &events[4],
            InspectorEvent::SendCommand(UiCommand::RunCodeReview {
                scope: ReviewScope::BaseBranch(base),
                instructions: None,
            }) if base == "release/v2"
        ));
    }

    #[gpui::test]
    fn git_tab_creates_pr_auto_closes_form_and_copies_url(cx: &mut TestAppContext) {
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
                let _ = vm.apply_event(BridgeEvent::PrCreated(Ok(url.clone())), cx);
            });
        });
        cx.run_until_parked();

        cx.update(|cx| {
            let git = inspector.read(cx).git_state();
            assert_eq!(git.pr_form_mode, PrFormMode::Closed);
            assert_eq!(git.pr_title_input.read(cx).text(), "");

            inspector.update(cx, |view, cx| view.copy_pr_url(url.clone(), cx));
            assert_eq!(
                inspector.read(cx).git_state().copied_pr_url.as_deref(),
                Some(url.as_str())
            );
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some(url)
            );
        });
    }
}
