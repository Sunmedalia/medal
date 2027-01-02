//! macOS unified transparent `40px` [`TitlebarView`] with minimal single-window controls:
//! sidebar toggle, new-chat shortcut when collapsed, and inspector toggle.

use std::fmt;
use std::path::Path;

use gpui::{
    ClickEvent, Context, Div, Entity, EventEmitter, FontWeight, InteractiveElement as _,
    IntoElement, MouseButton, MouseDownEvent, ParentElement as _, Render, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, WindowControlArea, div, px,
};
use medal_protocol::{PolicyMode, ReasoningEffort, ThinkingConfig, ThinkingMode};

use crate::state::app_state::AppState;
use crate::state::types::TabId;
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
}

/// Compact fingerprint of [`AppState`] fields that affect [`TitlebarView`] rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TitlebarAppSnapshot {
    sidebar_open: bool,
    sidebar_width_bits: u32,
    inspector_open: bool,
    active_tab: Option<TabId>,
    has_session: bool,
    session_title: Option<String>,
}

impl TitlebarAppSnapshot {
    fn capture(state: &AppState) -> Self {
        Self {
            sidebar_open: state.sidebar_open,
            sidebar_width_bits: state.preferences.sidebar_width.to_bits(),
            inspector_open: state.inspector_open,
            active_tab: state.active_tab,
            has_session: state.active_session().is_some(),
            session_title: state
                .active_tab_entry()
                .and_then(|entry| entry.session_title.clone()),
        }
    }
}

/// Custom macOS `40px` unified transparent titlebar view.
pub struct TitlebarView {
    app_state: Entity<AppState>,
    align_with_sidebar: bool,
    inspector_expanded: bool,
    last_app_snapshot: TitlebarAppSnapshot,
    _app_subscription: Subscription,
}

impl fmt::Debug for TitlebarView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TitlebarView")
            .field("align_with_sidebar", &self.align_with_sidebar)
            .field("inspector_expanded", &self.inspector_expanded)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<TitlebarEvent> for TitlebarView {}

impl TitlebarView {
    /// Create a [`TitlebarView`] bound to `app_state`.
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        // The titlebar renders only app-level chrome state (no per-session workspace or branch
        // chips), so it gates repaints on a compact app-state fingerprint and never observes the
        // active session entity.
        let initial_snapshot = TitlebarAppSnapshot::capture(app_state.read(cx));
        let app_subscription = cx.observe(&app_state, |this, app_state, cx| {
            let next_snapshot = TitlebarAppSnapshot::capture(app_state.read(cx));
            if next_snapshot != this.last_app_snapshot {
                this.last_app_snapshot = next_snapshot;
                cx.notify();
            }
        });

        Self {
            app_state,
            align_with_sidebar: true,
            inspector_expanded: false,
            last_app_snapshot: initial_snapshot,
            _app_subscription: app_subscription,
        }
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

    fn render_left_section(
        &self,
        sidebar_open: bool,
        sidebar_width: f32,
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

        if self.align_with_sidebar && sidebar_visible {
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
                .child(sidebar_toggle)
                .child(
                    div()
                        .id("titlebar-sidebar-drag-spacer")
                        .debug_selector(|| "titlebar-sidebar-drag-spacer".into())
                        .flex_1()
                        .h_full()
                        .window_control_area(WindowControlArea::Drag)
                        .on_mouse_down(MouseButton::Left, |ev: &MouseDownEvent, window, _cx| {
                            if ev.click_count == 2 {
                                handle_titlebar_double_click(window);
                            }
                        }),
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
            .debug_selector(|| "titlebar-new-chat".into())
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
                cx.emit(TitlebarEvent::NewSession);
            }));

            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(6.0))
                .h_full()
                .pl(leading_pad)
                .child(sidebar_toggle)
                .child(new_chat_btn)
        }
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
        let (sidebar_open, sidebar_width, inspector_open, has_session, session_title) = {
            let state = self.app_state.read(cx);
            (
                state.sidebar_open,
                super::sidebar::visible_sidebar_width(state, window),
                state.inspector_open,
                state.active_session().is_some(),
                state
                    .active_tab_entry()
                    .and_then(|entry| entry.session_title.clone()),
            )
        };

        let left = self.render_left_section(sidebar_open, sidebar_width, &theme, cx);
        let right = has_session.then(|| Self::render_right_section(inspector_open, &theme, cx));
        let session_title_label = (has_session && !self.inspector_expanded)
            .then(|| format_titlebar_session_title(session_title.as_deref()));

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
                    .debug_selector(|| "titlebar-drag-spacer".into())
                    .flex_1()
                    .h_full()
                    .min_w(px(24.0))
                    .flex()
                    .items_center()
                    .pl(MedalTheme::space_4())
                    .pr(MedalTheme::space_3())
                    .overflow_hidden()
                    .window_control_area(WindowControlArea::Drag)
                    .on_mouse_down(MouseButton::Left, |ev: &MouseDownEvent, window, _cx| {
                        if ev.click_count == 2 {
                            handle_titlebar_double_click(window);
                        }
                    })
                    .children(session_title_label.map(|title| {
                        div()
                            .id("titlebar-session-title")
                            .debug_selector(|| "titlebar-session-title".into())
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_size(MedalTheme::text_sm())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_primary)
                            .child(SharedString::from(title))
                    })),
            )
            .children(right)
    }
}

/// Trigger the platform-native titlebar double-click action on empty drag regions.
fn handle_titlebar_double_click(window: &mut Window) {
    #[cfg(target_os = "macos")]
    window.titlebar_double_click();
    #[cfg(not(target_os = "macos"))]
    window.zoom_window();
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
        .debug_selector(move || id.into())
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
        .on_click(move |ev, window, cx| {
            cx.stop_propagation();
            on_click(ev, window, cx);
        })
        .child(icons::icon(icon_name, px(15.0), icon_color))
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

/// Format the active session title displayed at the top-left of the conversation header.
pub fn format_titlebar_session_title(session_title: Option<&str>) -> String {
    session_title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| "New Chat".to_owned(), |title| truncate_label(title, 48))
}

/// Format the standalone reasoning effort pill label (e.g. `"Off"`, `"Medium"`, `"High"`, `"8k"`).
pub fn format_effort_label(thinking: &ThinkingConfig) -> String {
    if let Some(effort) = thinking.effort {
        return match effort {
            ReasoningEffort::Low => "Low".to_owned(),
            ReasoningEffort::Medium => "Medium".to_owned(),
            ReasoningEffort::High => "High".to_owned(),
            ReasoningEffort::XHigh => "XHigh".to_owned(),
            ReasoningEffort::Max => "Max".to_owned(),
        };
    }
    match thinking.mode {
        ThinkingMode::Disabled => "Off".to_owned(),
        ThinkingMode::Adaptive { .. } => "Medium".to_owned(),
        ThinkingMode::Budget { budget_tokens } => {
            if budget_tokens >= 1000 && budget_tokens.is_multiple_of(1000) {
                format!("{}k", budget_tokens / 1000)
            } else {
                format!("{budget_tokens}t")
            }
        }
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
        assert_eq!(format_effort_label(&ThinkingConfig::disabled()), "Off");
        assert_eq!(
            format_effort_label(&ThinkingConfig::adaptive(ReasoningEffort::High)),
            "High"
        );
        assert_eq!(format_effort_label(&ThinkingConfig::budget(8000)), "8k");

        assert_eq!(format_titlebar_session_title(None), "New Chat");
        assert_eq!(format_titlebar_session_title(Some("   ")), "New Chat");
        assert_eq!(format_titlebar_session_title(Some("你好")), "你好");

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
        use crate::state::types::{DesktopPreferences, TabId};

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

        // The titlebar tracks app-level chrome only: an active session flips `has_session`, while
        // session-local streaming updates leave its app snapshot untouched.
        let snapshot_before = titlebar.read_with(cx, |tb, _| tb.last_app_snapshot.clone());
        assert!(snapshot_before.has_session);
        session.update(cx, |vm, cx| {
            vm.model.revisions.bump_streaming();
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(
            titlebar.read_with(cx, |tb, _| tb.last_app_snapshot.clone()),
            snapshot_before
        );

        // Inspector expanded state suppresses sidebar alignment cleanly.
        titlebar.update(cx, |tb, cx| tb.set_inspector_expanded(true, cx));
        cx.run_until_parked();
        assert!(titlebar.read_with(cx, |tb, _| tb.inspector_expanded));
        assert!(cx.debug_bounds("titlebar-session-title").is_none());

        // Collapsing inspector reveals the session title at top-left of the conversation.
        titlebar.update(cx, |tb, cx| tb.set_inspector_expanded(false, cx));
        cx.run_until_parked();
        assert!(cx.debug_bounds("titlebar-session-title").is_some());

        // Syncing a session title updates the titlebar snapshot.
        let active_tab = app_state.read_with(cx, |s, _| s.active_tab.expect("active tab"));
        let snap = session.update(cx, |vm, _cx| {
            vm.model.title = Some("你好".to_owned());
            vm.model.tab_meta_snapshot()
        });
        app_state.update(cx, |state, cx| {
            state.sync_tab_from_snapshot(active_tab, &snap, false, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            titlebar.read_with(cx, |tb, _| tb.last_app_snapshot.session_title.clone()),
            Some("你好".to_owned())
        );
    }

    #[gpui::test]
    fn sidebar_toggle_button_is_outside_drag_spacers_and_handles_double_click_as_toggle_only(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use gpui::{Modifiers, MouseUpEvent};

        use crate::state::types::DesktopPreferences;

        cx.update(|cx| cx.set_global(MedalTheme::dark()));
        let app_state = cx.update(|cx| AppState::create(DesktopPreferences::default(), cx));
        let events: Rc<RefCell<Vec<TitlebarEvent>>> = Rc::new(RefCell::new(Vec::new()));

        let (titlebar, cx) =
            cx.add_window_view(|_window, cx| TitlebarView::new(app_state.clone(), cx));
        let events_for_sub = Rc::clone(&events);
        let app_for_sub = app_state.clone();
        let _sub = cx.update(|_window, cx| {
            cx.subscribe(&titlebar, move |_view, event: &TitlebarEvent, cx| {
                events_for_sub.borrow_mut().push(*event);
                if *event == TitlebarEvent::ToggleSidebar {
                    app_for_sub.update(cx, AppState::toggle_sidebar);
                }
            })
        });
        cx.run_until_parked();

        let toggle_bounds_open = cx
            .debug_bounds("titlebar-toggle-sidebar")
            .expect("sidebar toggle button bounds when open");
        let sidebar_spacer = cx
            .debug_bounds("titlebar-sidebar-drag-spacer")
            .expect("sidebar drag spacer bounds when open");
        let main_spacer = cx
            .debug_bounds("titlebar-drag-spacer")
            .expect("main drag spacer bounds when open");

        assert!(
            !toggle_bounds_open.intersects(&sidebar_spacer),
            "sidebar toggle button must not overlap sidebar drag spacer"
        );
        assert!(
            !toggle_bounds_open.intersects(&main_spacer),
            "sidebar toggle button must not overlap main drag spacer"
        );

        let center = toggle_bounds_open.center();

        // Simulate a rapid double-click (click_count 1 followed by click_count 2) on the sidebar
        // toggle button: it must toggle closed then open without overlapping any drag spacer.
        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: center,
            modifiers: Modifiers::default(),
            click_count: 1,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position: center,
            modifiers: Modifiers::default(),
            click_count: 1,
        });
        cx.run_until_parked();

        assert!(
            !app_state.read_with(cx, |s, _| s.sidebar_open),
            "first click should collapse the sidebar"
        );

        let toggle_bounds_closed = cx
            .debug_bounds("titlebar-toggle-sidebar")
            .expect("sidebar toggle button bounds when closed");
        let main_spacer_closed = cx
            .debug_bounds("titlebar-drag-spacer")
            .expect("main drag spacer bounds when closed");
        assert_eq!(
            toggle_bounds_closed, toggle_bounds_open,
            "sidebar toggle button should stay pinned in place across collapse"
        );
        assert!(
            !toggle_bounds_closed.intersects(&main_spacer_closed),
            "sidebar toggle button must not overlap main drag spacer when collapsed"
        );

        cx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: center,
            modifiers: Modifiers::default(),
            click_count: 2,
            first_mouse: false,
        });
        cx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position: center,
            modifiers: Modifiers::default(),
            click_count: 2,
        });
        cx.run_until_parked();

        assert!(
            app_state.read_with(cx, |s, _| s.sidebar_open),
            "second click of a double-click should expand the sidebar back open"
        );
        assert_eq!(
            *events.borrow(),
            vec![TitlebarEvent::ToggleSidebar, TitlebarEvent::ToggleSidebar]
        );
    }
}
