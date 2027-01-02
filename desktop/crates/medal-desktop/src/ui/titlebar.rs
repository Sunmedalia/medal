//! macOS unified transparent `40px` [`TitlebarView`] with minimal single-window controls:
//! sidebar toggle, workspace switcher, Git branch pill, and
//! inspector toggle.

use std::fmt;
use std::path::{Path, PathBuf};

use gpui::{
    ClickEvent, Context, Div, Entity, EventEmitter, FontWeight, InteractiveElement as _,
    IntoElement, MouseButton, MouseDownEvent, ParentElement as _, Render, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, WindowControlArea, div, px,
};
use medal_protocol::{PolicyMode, ThinkingConfig, ThinkingMode};

use crate::state::app_state::AppState;
use crate::state::types::{InspectorTab, TabId};
use crate::theme::MedalTheme;
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::{BadgeTone, ButtonVariant, chrome};

/// Events emitted by [`TitlebarView`] for the root workbench shell to coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitlebarEvent {
    /// Toggle the left workspace/session sidebar (`Cmd+B`).
    ToggleSidebar,
    /// Start a fresh chat session in the current window (`Cmd+N`).
    NewSession,
    /// Toggle the right inspector drawer (`Cmd+I`).
    ToggleInspector,
    /// Open (or switch) the right inspector drawer to a specific [`InspectorTab`].
    OpenInspectorTab(InspectorTab),

    /// Open the native folder picker to switch workspace.
    OpenWorkspacePicker,
}

/// Snapshot of active-session metadata read by [`TitlebarView`] during rendering.
struct ActiveSessionSnapshot {
    workspace_name: String,
    git_branch: Option<String>,
}

/// Compact fingerprint of [`AppState`] fields that affect [`TitlebarView`] rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TitlebarAppSnapshot {
    sidebar_open: bool,
    sidebar_width_bits: u32,
    inspector_open: bool,
    active_tab: Option<TabId>,
    has_session: bool,
    tab_workspace: Option<PathBuf>,
    tab_branch: Option<String>,
}

impl TitlebarAppSnapshot {
    fn capture(state: &AppState) -> Self {
        let active_tab_entry = state.active_tab_entry();
        Self {
            sidebar_open: state.sidebar_open,
            sidebar_width_bits: state.preferences.sidebar_width.to_bits(),
            inspector_open: state.inspector_open,
            active_tab: state.active_tab,
            has_session: state.active_session().is_some(),
            tab_workspace: active_tab_entry.map(|t| t.workspace_root.clone()),
            tab_branch: active_tab_entry.and_then(|t| t.git_branch.clone()),
        }
    }
}

/// Custom macOS `40px` unified transparent titlebar view.
pub struct TitlebarView {
    app_state: Entity<AppState>,
    align_with_sidebar: bool,
    inspector_expanded: bool,
    observed_session_tab: Option<TabId>,
    observed_header_rev: u64,
    observed_workspace: PathBuf,
    observed_git_branch: Option<String>,
    last_app_snapshot: TitlebarAppSnapshot,
    _app_subscription: Subscription,
    session_subscription: Option<Subscription>,
}

impl fmt::Debug for TitlebarView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TitlebarView")
            .field("align_with_sidebar", &self.align_with_sidebar)
            .field("inspector_expanded", &self.inspector_expanded)
            .field("observed_session_tab", &self.observed_session_tab)
            .field("observed_header_rev", &self.observed_header_rev)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<TitlebarEvent> for TitlebarView {}

impl TitlebarView {
    /// Create a [`TitlebarView`] bound to `app_state`.
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let initial_snapshot = TitlebarAppSnapshot::capture(app_state.read(cx));
        let app_subscription = cx.observe(&app_state, |this, app_state, cx| {
            let rebound = this.sync_active_session_observer(cx);
            let next_snapshot = TitlebarAppSnapshot::capture(app_state.read(cx));
            if rebound || next_snapshot != this.last_app_snapshot {
                this.last_app_snapshot = next_snapshot;
                cx.notify();
            }
        });

        let mut view = Self {
            app_state,
            align_with_sidebar: true,
            inspector_expanded: false,
            observed_session_tab: None,
            observed_header_rev: 0,
            observed_workspace: PathBuf::new(),
            observed_git_branch: None,
            last_app_snapshot: initial_snapshot,
            _app_subscription: app_subscription,
            session_subscription: None,
        };
        let _ = view.sync_active_session_observer(cx);
        view
    }

    /// Configure whether the titlebar spans full window width and aligns its leading divider with
    /// the open sidebar column (`true` by default for macOS unified window chrome).
    #[must_use]
    pub const fn with_sidebar_alignment(mut self, align_with_sidebar: bool) -> Self {
        self.align_with_sidebar = align_with_sidebar;
        self
    }

    /// Dynamically toggle unified sidebar-aligned titlebar chrome.
    pub fn set_sidebar_alignment(&mut self, align_with_sidebar: bool, cx: &mut Context<Self>) {
        if self.align_with_sidebar != align_with_sidebar {
            self.align_with_sidebar = align_with_sidebar;
            cx.notify();
        }
    }

    /// Inform the titlebar whether the right inspector drawer is currently expanded to full width
    /// (suppressing the sidebar column vertical divider while the sidebar is hidden).
    pub fn set_inspector_expanded(&mut self, expanded: bool, cx: &mut Context<Self>) {
        if self.inspector_expanded != expanded {
            self.inspector_expanded = expanded;
            cx.notify();
        }
    }

    fn sync_active_session_observer(&mut self, cx: &mut Context<Self>) -> bool {
        let (active_tab_id, active_session) = {
            let state = self.app_state.read(cx);
            (state.active_tab, state.active_session())
        };

        if self.observed_session_tab == active_tab_id
            && (active_session.is_some() == self.session_subscription.is_some())
        {
            return false;
        }

        self.observed_session_tab = active_tab_id;
        if let Some(session) = &active_session {
            let vm = session.read(cx);
            self.observed_header_rev = vm.revisions().header;
            self.observed_workspace.clone_from(&vm.model.workspace_root);
            self.observed_git_branch.clone_from(&vm.model.git_branch);
        } else {
            self.observed_header_rev = 0;
            self.observed_workspace.clear();
            self.observed_git_branch = None;
        }

        self.session_subscription = active_session.map(|session| {
            cx.observe(&session, |this, session, cx| {
                let vm = session.read(cx);
                let header_rev = vm.revisions().header;
                let changed = header_rev != this.observed_header_rev
                    || vm.model.workspace_root != this.observed_workspace
                    || vm.model.git_branch != this.observed_git_branch;
                if changed {
                    this.observed_header_rev = header_rev;
                    this.observed_workspace.clone_from(&vm.model.workspace_root);
                    this.observed_git_branch.clone_from(&vm.model.git_branch);
                    cx.notify();
                }
            })
        });
        true
    }

    fn read_active_snapshot(&self, cx: &Context<Self>) -> ActiveSessionSnapshot {
        let state = self.app_state.read(cx);
        let active_tab = state.active_tab_entry();

        if let Some(session_entity) = state.active_session() {
            let vm = session_entity.read(cx);
            let model = &vm.model;
            return ActiveSessionSnapshot {
                workspace_name: format_workspace_badge_name(&model.workspace_root),
                git_branch: model.git_branch.clone(),
            };
        }

        let workspace_name = active_tab.map_or_else(
            || "Choose project".to_owned(),
            |tab| format_workspace_badge_name(&tab.workspace_root),
        );
        let git_branch = active_tab.and_then(|tab| tab.git_branch.clone());

        ActiveSessionSnapshot {
            workspace_name,
            git_branch,
        }
    }

    fn render_left_section(
        &self,
        sidebar_open: bool,
        sidebar_width: f32,
        snapshot: &ActiveSessionSnapshot,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let sidebar_visible = sidebar_open && !self.inspector_expanded;
        let sidebar_toggle = render_panel_toggle_button(
            "titlebar-toggle-sidebar",
            true,
            sidebar_visible,
            theme,
            cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.emit(TitlebarEvent::ToggleSidebar);
            }),
        );

        let workspace_chip = Self::render_workspace_badge(&snapshot.workspace_name, theme, cx);
        let branch_chip = snapshot
            .git_branch
            .as_deref()
            .map(|branch| Self::render_git_branch_chip(branch, theme, cx));

        if self.align_with_sidebar && sidebar_visible {
            div()
                .flex()
                .items_center()
                .h_full()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .w(px(sidebar_width))
                        .h_full()
                        .pl(MedalTheme::traffic_light_inset_left())
                        .pr(MedalTheme::space_2())
                        .border_r_1()
                        .border_color(theme.border)
                        .window_control_area(WindowControlArea::Drag)
                        .child(sidebar_toggle),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .min_w_0()
                        .overflow_hidden()
                        .gap(px(6.0))
                        .pl(MedalTheme::space_3())
                        .child(workspace_chip)
                        .children(branch_chip),
                )
        } else {
            let leading_pad = if self.align_with_sidebar {
                MedalTheme::traffic_light_inset_left()
            } else {
                MedalTheme::space_3()
            };
            let new_chat_btn = chrome::svg_icon_button(
                "titlebar-new-chat",
                IconName::Plus,
                ButtonVariant::Ghost,
                theme,
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.emit(TitlebarEvent::NewSession);
            }));

            div()
                .flex()
                .items_center()
                .min_w_0()
                .overflow_hidden()
                .gap(px(6.0))
                .h_full()
                .pl(leading_pad)
                .child(sidebar_toggle)
                .child(new_chat_btn)
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(1.0))
                        .h(px(14.0))
                        .bg(theme.border),
                )
                .child(workspace_chip)
                .children(branch_chip)
        }
    }

    fn render_workspace_badge(
        workspace_name: &str,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let label = truncate_label(workspace_name, 26);
        let hover_bg = theme.bg_surface_hover;
        let active_bg = theme.bg_surface_active;
        let text_primary = theme.text_primary;

        div()
            .id("titlebar-workspace-badge")
            .flex()
            .items_center()
            .min_w_0()
            .max_w(px(220.0))
            .gap(px(6.0))
            .h(px(26.0))
            .px(px(8.0))
            .rounded(MedalTheme::radius_md())
            .text_size(MedalTheme::text_xs())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.text_primary)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(text_primary))
            .active(move |s| s.bg(active_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.emit(TitlebarEvent::OpenWorkspacePicker);
            }))
            .child(render_folder_glyph(theme))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(label),
            )
            .child(icons::icon_xs(IconName::ChevronDown, theme.text_muted))
    }

    fn render_git_branch_chip(
        branch: &str,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let label = truncate_label(branch, 22);
        let hover_bg = theme.bg_surface_hover;
        let text_primary = theme.text_primary;

        div()
            .id("titlebar-git-branch")
            .flex()
            .flex_shrink_0()
            .items_center()
            .h(px(24.0))
            .px(px(7.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_code.opacity(0.65))
            .border_1()
            .border_color(theme.border_subtle)
            .font_family(MedalTheme::mono_font())
            .text_size(MedalTheme::text_xs())
            .text_color(theme.text_secondary)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(text_primary))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.emit(TitlebarEvent::OpenInspectorTab(InspectorTab::Git));
            }))
            .gap(px(5.))
            .child(icons::icon_sm(IconName::GitBranch, theme.text_secondary))
            .child(label)
    }

    fn render_right_section(
        inspector_open: bool,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let inspector_toggle = render_panel_toggle_button(
            "titlebar-toggle-inspector",
            false,
            inspector_open,
            theme,
            cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.emit(TitlebarEvent::ToggleInspector);
            }),
        );

        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.0))
            .pr(MedalTheme::space_3())
            .child(inspector_toggle)
    }
}

impl Render for TitlebarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
        let (sidebar_open, sidebar_width, inspector_open) = {
            let state = self.app_state.read(cx);
            (
                state.sidebar_open,
                super::sidebar::visible_sidebar_width(state, window),
                state.inspector_open,
            )
        };
        let snapshot = self.read_active_snapshot(cx);

        let left = self.render_left_section(sidebar_open, sidebar_width, &snapshot, &theme, cx);
        let right = self
            .app_state
            .read(cx)
            .active_session()
            .is_some()
            .then(|| Self::render_right_section(inspector_open, &theme, cx));

        div()
            .id("medal-titlebar")
            .flex()
            .items_center()
            .justify_between()
            .w_full()
            .h(MedalTheme::titlebar_height())
            .flex_shrink_0()
            .bg(theme.bg_sidebar)
            .border_b_1()
            .border_color(theme.border_subtle)
            .text_color(theme.text_primary)
            .font_family(MedalTheme::ui_font())
            .child(left)
            .child(
                div()
                    .id("titlebar-drag-spacer")
                    .flex_1()
                    .h_full()
                    .min_w(px(24.0))
                    .window_control_area(WindowControlArea::Drag)
                    .on_mouse_down(MouseButton::Left, |ev: &MouseDownEvent, window, _cx| {
                        if ev.click_count == 2 {
                            window.zoom_window();
                        }
                    }),
            )
            .children(right)
    }
}

/// Render a crisp SVG left-sidebar or right-inspector toggle icon button.
fn render_panel_toggle_button(
    id: &'static str,
    is_left_panel: bool,
    is_open: bool,
    theme: &MedalTheme,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> Stateful<Div> {
    let icon_color = if is_open {
        theme.text_primary
    } else {
        theme.text_muted
    };
    let bg = if is_open {
        theme.bg_surface_active.opacity(0.65)
    } else {
        theme.bg_canvas.opacity(0.0)
    };
    let hover_bg = theme.bg_surface_hover;
    let active_bg = theme.bg_surface_active;
    let icon_name = if is_left_panel {
        IconName::PanelLeft
    } else {
        IconName::PanelRight
    };

    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .size(px(26.0))
        .rounded(MedalTheme::radius_md())
        .bg(bg)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .active(move |s| s.bg(active_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(on_click)
        .child(icons::icon(icon_name, px(15.0), icon_color))
}

/// Small crisp vector folder icon backed by [`crate::assets::MedalAssets`].
pub(crate) fn render_folder_glyph(theme: &MedalTheme) -> impl IntoElement {
    icons::icon_sm(IconName::Folder, theme.text_secondary)
}

/// Human-readable short pill label for a [`PolicyMode`].
pub const fn policy_mode_label(mode: PolicyMode) -> &'static str {
    match mode {
        PolicyMode::Plan => "Plan",
        PolicyMode::Standard => "Standard",
        PolicyMode::AutoEdit => "Auto-Edit",
        PolicyMode::BypassApprovals => "Auto",
        PolicyMode::Yolo => "YOLO",
        _ => "Custom",
    }
}

/// Concise 1-line explanation of a [`PolicyMode`] shown in the policy selector popover.
pub const fn policy_mode_description(mode: PolicyMode) -> &'static str {
    match mode {
        PolicyMode::Plan => "Read and search files only",
        PolicyMode::Standard => "Ask for edits, shell and network",
        PolicyMode::AutoEdit => "Allow edits, ask for shell",
        PolicyMode::BypassApprovals => "Allow tools in the OS sandbox",
        PolicyMode::Yolo => "No approvals or OS sandbox",
        _ => "Custom policy mode",
    }
}

/// Semantic [`BadgeTone`] for a [`PolicyMode`] pill (neutral for `Auto`, coral for `YOLO`).
pub const fn policy_mode_tone(mode: PolicyMode) -> BadgeTone {
    match mode {
        PolicyMode::Plan => BadgeTone::Info,
        PolicyMode::AutoEdit => BadgeTone::Accent,
        PolicyMode::BypassApprovals => BadgeTone::Warning,
        PolicyMode::Yolo => BadgeTone::Danger,
        PolicyMode::Standard | _ => BadgeTone::Neutral,
    }
}

/// Return the next [`PolicyMode`] in standard cycle order.
pub const fn next_policy_mode(mode: PolicyMode) -> PolicyMode {
    match mode {
        PolicyMode::Plan => PolicyMode::Standard,
        PolicyMode::Standard => PolicyMode::AutoEdit,
        PolicyMode::AutoEdit => PolicyMode::BypassApprovals,
        PolicyMode::BypassApprovals => PolicyMode::Yolo,
        PolicyMode::Yolo | _ => PolicyMode::Plan,
    }
}

/// Format the model + reasoning effort pill label (e.g. `"claude-sonnet-5-6 · high"`).
pub fn format_model_effort_label(model_id: &str, thinking: &ThinkingConfig) -> String {
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return "Select model".to_owned();
    }

    let effort_suffix = if let Some(effort) = thinking.effort {
        Some(effort.as_str().to_owned())
    } else {
        match thinking.mode {
            ThinkingMode::Disabled => None,
            ThinkingMode::Adaptive { .. } => Some("medium".to_owned()),
            ThinkingMode::Budget { budget_tokens } => {
                if budget_tokens >= 1000 && budget_tokens.is_multiple_of(1000) {
                    Some(format!("{}k", budget_tokens / 1000))
                } else {
                    Some(format!("{budget_tokens}t"))
                }
            }
        }
    };

    match effort_suffix {
        Some(suffix) => format!("{trimmed} · {suffix}"),
        None => trimmed.to_owned(),
    }
}

/// Format the minimal context utilization percentage pill (e.g. `"12%"`).
pub fn format_context_percent_pill(utilization_percent: Option<u8>) -> String {
    utilization_percent.map_or_else(|| "0%".to_owned(), |p| format!("{}%", p.min(100)))
}

/// Determine the semantic tone for the context usage pill based on utilization & compaction flags.
pub const fn context_pill_tone(
    utilization_percent: Option<u8>,
    needs_compaction: bool,
) -> BadgeTone {
    if needs_compaction {
        return BadgeTone::Danger;
    }
    match utilization_percent {
        Some(pct) if pct >= 85 => BadgeTone::Danger,
        Some(pct) if pct >= 65 => BadgeTone::Warning,
        _ => BadgeTone::Neutral,
    }
}

/// Extract a concise workspace folder name for the titlebar workspace badge.
pub fn format_workspace_badge_name(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .map_or_else(
            || {
                let raw = path.display().to_string();
                if raw.trim().is_empty() {
                    "Workspace".to_owned()
                } else {
                    raw
                }
            },
            str::to_owned,
        )
}

/// Truncate a string safely at UTF-8 character boundaries, appending `"…"` when trimmed.
pub fn truncate_label(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let mut out: String = text.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use medal_protocol::ReasoningEffort;

    use super::*;

    #[test]
    fn policy_mode_labels_tones_and_cycle_order() {
        assert_eq!(policy_mode_label(PolicyMode::Plan), "Plan");
        assert_eq!(policy_mode_label(PolicyMode::Standard), "Standard");
        assert_eq!(policy_mode_label(PolicyMode::AutoEdit), "Auto-Edit");
        assert_eq!(policy_mode_label(PolicyMode::BypassApprovals), "Auto");
        assert_eq!(policy_mode_label(PolicyMode::Yolo), "YOLO");

        assert_eq!(
            policy_mode_tone(PolicyMode::BypassApprovals),
            BadgeTone::Warning
        );
        assert_eq!(policy_mode_tone(PolicyMode::Yolo), BadgeTone::Danger);

        assert_eq!(next_policy_mode(PolicyMode::Plan), PolicyMode::Standard);
        assert_eq!(next_policy_mode(PolicyMode::Standard), PolicyMode::AutoEdit);
        assert_eq!(
            next_policy_mode(PolicyMode::AutoEdit),
            PolicyMode::BypassApprovals
        );
        assert_eq!(
            next_policy_mode(PolicyMode::BypassApprovals),
            PolicyMode::Yolo
        );
        assert_eq!(next_policy_mode(PolicyMode::Yolo), PolicyMode::Plan);
    }

    #[test]
    fn formats_model_effort_and_context_percent_pills() {
        assert_eq!(
            format_model_effort_label(
                "claude-sonnet-5-6",
                &ThinkingConfig::adaptive(ReasoningEffort::High)
            ),
            "claude-sonnet-5-6 · high"
        );
        assert_eq!(
            format_model_effort_label("gpt-6.3", &ThinkingConfig::disabled()),
            "gpt-6.3"
        );
        assert_eq!(
            format_model_effort_label("claude-4", &ThinkingConfig::budget(8000)),
            "claude-4 · 8k"
        );
        assert_eq!(
            format_model_effort_label("   ", &ThinkingConfig::disabled()),
            "Select model"
        );

        assert_eq!(format_context_percent_pill(Some(12)), "12%");
        assert_eq!(format_context_percent_pill(Some(120)), "100%");
        assert_eq!(format_context_percent_pill(None), "0%");

        assert_eq!(context_pill_tone(Some(20), false), BadgeTone::Neutral);
        assert_eq!(context_pill_tone(Some(70), false), BadgeTone::Warning);
        assert_eq!(context_pill_tone(Some(90), false), BadgeTone::Danger);
        assert_eq!(context_pill_tone(Some(10), true), BadgeTone::Danger);
    }

    #[test]
    fn workspace_badge_and_unicode_label_truncation() {
        assert_eq!(
            format_workspace_badge_name(&PathBuf::from("/Users/dev/medal")),
            "medal"
        );
        assert_eq!(format_workspace_badge_name(&PathBuf::from("/")), "/");
        assert_eq!(truncate_label("medal", 10), "medal");
        assert_eq!(truncate_label("hello-world", 6), "hello…");
        assert_eq!(truncate_label("中文工作区路径名称", 5), "中文工作…");
    }

    #[gpui::test]
    fn titlebar_view_renders_and_tracks_active_session_changes(cx: &mut gpui::TestAppContext) {
        use crate::state::SessionViewModel;
        use crate::state::types::DesktopPreferences;

        cx.update(|cx| cx.set_global(MedalTheme::dark()));
        let app_state = cx.update(|cx| AppState::create(DesktopPreferences::default(), cx));

        let (titlebar, cx) =
            cx.add_window_view(|_window, cx| TitlebarView::new(app_state.clone(), cx));
        cx.run_until_parked();

        let session = cx.update(|_window, cx| {
            let tab_id = TabId::new();
            let vm = SessionViewModel::create(tab_id, PathBuf::from("/work/medal"), cx);
            app_state.update(cx, |state, cx| {
                state.set_active_session(PathBuf::from("/work/medal"), vm.clone(), cx);
            });
            vm
        });
        cx.run_until_parked();

        session.update(cx, |vm, cx| {
            vm.model.provider_ready = false;
            vm.model.git_branch = Some("main".to_owned());
            vm.model.revisions.bump_header();
            cx.notify();
        });
        cx.run_until_parked();

        // Streaming-only revision bumps must not advance the titlebar's observed header revision.
        let rev_before = titlebar.read_with(cx, |tb, _| tb.observed_header_rev);
        session.update(cx, |vm, cx| {
            vm.model.revisions.bump_streaming();
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(
            titlebar.read_with(cx, |tb, _| tb.observed_header_rev),
            rev_before
        );

        // Inspector expanded state suppresses sidebar alignment cleanly.
        titlebar.update(cx, |tb, cx| tb.set_inspector_expanded(true, cx));
        cx.run_until_parked();
        assert!(titlebar.read_with(cx, |tb, _| tb.inspector_expanded));
    }
}
