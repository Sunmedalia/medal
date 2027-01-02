//! Horizontal multi-workspace [`TabbarView`] strip with live status dots, workspace tags,
//! unread/attention badges, and hover close buttons.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use gpui::{
    ClickEvent, Context, Div, Entity, EventEmitter, FontWeight, InteractiveElement as _,
    IntoElement, MouseButton, MouseDownEvent, ParentElement as _, Render, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};

use crate::runtime::protocol::TabStatus;
use crate::state::app_state::{AppState, TabEntry};
use crate::state::types::TabId;
use crate::theme::MedalTheme;
use crate::ui::titlebar::truncate_label;

/// Fixed height of the horizontal workspace tab strip in logical pixels.
pub const TABBAR_HEIGHT: f32 = 32.0;

/// Events emitted by [`TabbarView`] for the root workbench shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabbarEvent {
    /// Switch focus to the selected tab.
    SelectTab(TabId),
    /// Close the tab and shut down its background bridge actor.
    CloseTab(TabId),
    /// Open a new workspace tab (`Cmd+N`).
    NewTab,
}

/// Visual status dot classification derived from a [`TabEntry`]'s runtime and unread state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TabDotKind {
    /// Session is idle with no unread activity (muted dot).
    Idle,
    /// Agent turn is actively streaming or running tools (amber active dot with glow halo).
    Running,
    /// Session is paused waiting for operator approval or question input (coral/orange alert dot).
    WaitingAttention,
    /// Session completed background activity while inactive or unfocused (emerald dot).
    CompletedUnread,
    /// Session encountered an error or cross-process lock conflict (`SessionBusy`).
    Error,
}

/// Sleek horizontal multi-workspace tab bar reading open tabs directly from [`AppState`].
pub struct TabbarView {
    app_state: Entity<AppState>,
    _app_subscription: Subscription,
}

impl fmt::Debug for TabbarView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TabbarView").finish_non_exhaustive()
    }
}

impl EventEmitter<TabbarEvent> for TabbarView {}

impl TabbarView {
    /// Create a [`TabbarView`] subscribed to [`AppState`] updates.
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let app_subscription = cx.observe(&app_state, |_this, _state, cx| {
            cx.notify();
        });
        Self {
            app_state,
            _app_subscription: app_subscription,
        }
    }

    fn render_tab(
        index: usize,
        tab: &TabEntry,
        is_active: bool,
        workspace_tag: Option<String>,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let tab_id = tab.id;
        let dot_kind = tab_dot_kind(tab);
        let group_name = SharedString::from(format!("tabbar-tab-group-{index}"));
        let tab_el_id = SharedString::from(format!("tabbar-tab-{tab_id}"));

        let bg = if is_active {
            theme.bg_elevated
        } else {
            theme.bg_canvas.opacity(0.0)
        };
        let border = if is_active {
            theme.border
        } else {
            theme.bg_canvas.opacity(0.0)
        };
        let text_color = if is_active {
            theme.text_primary
        } else {
            theme.text_secondary
        };
        let hover_bg = if is_active {
            theme.bg_elevated
        } else {
            theme.bg_surface_hover
        };
        let hover_text = theme.text_primary;
        let title = truncate_label(&tab.title, 28);

        let mut tab_el = div()
            .id(tab_el_id)
            .group(group_name.clone())
            .relative()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.0))
            .h(px(26.0))
            .max_w(px(250.0))
            .pl(px(9.0))
            .pr(px(5.0))
            .rounded(MedalTheme::radius_md())
            .bg(bg)
            .border_1()
            .border_color(border)
            .text_size(MedalTheme::text_xs())
            .font_weight(if is_active {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            })
            .text_color(text_color)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(hover_text))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(move |_this, _ev: &MouseDownEvent, _window, cx| {
                    cx.stop_propagation();
                    cx.emit(TabbarEvent::CloseTab(tab_id));
                }),
            )
            .on_click(cx.listener(move |_this, _ev: &ClickEvent, _window, cx| {
                cx.emit(TabbarEvent::SelectTab(tab_id));
            }))
            .child(render_tab_status_dot(dot_kind, theme))
            .child(div().overflow_hidden().child(title));

        if let Some(ws_tag) = workspace_tag {
            tab_el = tab_el.child(render_workspace_tag(&ws_tag, theme));
        }

        if let Some(badge) = render_tab_badge(tab.attention_count, tab.unread_count, theme) {
            tab_el = tab_el.child(badge);
        }

        tab_el = tab_el.child(Self::render_close_button(
            tab_id, group_name, is_active, theme, cx,
        ));

        if is_active {
            tab_el = tab_el.child(
                div()
                    .absolute()
                    .left(px(8.0))
                    .right(px(8.0))
                    .bottom(px(-1.0))
                    .h(px(2.0))
                    .rounded_full()
                    .bg(theme.accent),
            );
        }

        tab_el
    }

    fn render_close_button(
        tab_id: TabId,
        group_name: SharedString,
        is_active: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let close_el_id = SharedString::from(format!("tabbar-close-{tab_id}"));
        let close_hover_bg = theme.bg_surface_active;
        let close_hover_text = theme.text_primary;

        div()
            .id(close_el_id)
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(16.0))
            .rounded(px(4.0))
            .text_size(px(12.0))
            .text_color(theme.text_muted)
            .opacity(if is_active { 0.72 } else { 0.0 })
            .group_hover(group_name, |s| s.opacity(1.0))
            .hover(move |s| s.bg(close_hover_bg).text_color(close_hover_text))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |_this, _ev: &ClickEvent, _window, cx| {
                cx.stop_propagation();
                cx.emit(TabbarEvent::CloseTab(tab_id));
            }))
            .child("×")
    }
}

fn render_workspace_tag(ws_tag: &str, theme: &MedalTheme) -> Div {
    div()
        .flex_shrink_0()
        .px(px(5.0))
        .py(px(1.0))
        .rounded(MedalTheme::radius_sm())
        .bg(theme.bg_surface_active.opacity(0.85))
        .font_family(MedalTheme::mono_font())
        .text_size(px(10.0))
        .text_color(theme.text_muted)
        .child(truncate_label(ws_tag, 16))
}

fn render_tab_badge(
    attention_count: usize,
    unread_count: usize,
    theme: &MedalTheme,
) -> Option<Div> {
    if let Some(count) = format_badge_count(attention_count) {
        return Some(
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .min_w(px(16.0))
                .h(px(16.0))
                .px(px(4.0))
                .rounded_full()
                .bg(theme.danger_subtle)
                .border_1()
                .border_color(theme.danger.opacity(0.45))
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.danger)
                .child(count),
        );
    }

    format_badge_count(unread_count).map(|count| {
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .min_w(px(16.0))
            .h(px(16.0))
            .px(px(4.0))
            .rounded_full()
            .bg(theme.success_subtle)
            .border_1()
            .border_color(theme.success.opacity(0.40))
            .text_size(px(10.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.success)
            .child(count)
    })
}

impl Render for TabbarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.global::<MedalTheme>();
        let (tabs, active_tab) = {
            let state = self.app_state.read(cx);
            (state.tabs.clone(), state.active_tab)
        };

        let mut strip = div()
            .id("tabbar-tabs-strip")
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_center()
            .gap(px(4.0))
            .px(px(8.0))
            .overflow_x_scroll();

        for (idx, tab) in tabs.iter().enumerate() {
            let is_active = active_tab == Some(tab.id);
            let ws_tag = tab_workspace_tag(tab, &tabs);
            strip = strip.child(Self::render_tab(idx, tab, is_active, ws_tag, &theme, cx));
        }

        let hover_bg = theme.bg_surface_hover;
        let active_bg = theme.bg_surface_active;
        let hover_text = theme.text_primary;

        let new_tab_btn = div()
            .id("tabbar-new-tab")
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .gap(px(4.0))
            .h(px(24.0))
            .px(px(8.0))
            .rounded(MedalTheme::radius_md())
            .text_size(MedalTheme::text_sm())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.text_secondary)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(hover_text))
            .active(move |s| s.bg(active_bg))
            .on_click(cx.listener(|_this, _ev: &ClickEvent, _window, cx| {
                cx.emit(TabbarEvent::NewTab);
            }))
            .child("+");

        div()
            .id("medal-tabbar")
            .flex()
            .items_center()
            .w_full()
            .h(px(TABBAR_HEIGHT))
            .flex_shrink_0()
            .bg(theme.bg_sidebar)
            .border_b_1()
            .border_color(theme.border_subtle)
            .font_family(MedalTheme::ui_font())
            .child(strip)
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_shrink_0()
                    .gap(px(4.0))
                    .pr(MedalTheme::space_2())
                    .child(div().w(px(1.0)).h(px(16.0)).bg(theme.border_subtle))
                    .child(new_tab_btn),
            )
    }
}

/// Render a tab status indicator dot with a subtle live halo for active/attention states.
fn render_tab_status_dot(kind: TabDotKind, theme: &MedalTheme) -> Div {
    match kind {
        TabDotKind::Running => div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(11.0))
            .rounded_full()
            .bg(theme.accent_subtle)
            .child(div().size(px(6.5)).rounded_full().bg(theme.accent)),
        TabDotKind::WaitingAttention => div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(11.0))
            .rounded_full()
            .bg(theme.danger_subtle)
            .child(div().size(px(6.5)).rounded_full().bg(theme.danger)),
        TabDotKind::CompletedUnread => div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(11.0))
            .rounded_full()
            .bg(theme.success_subtle)
            .child(div().size(px(6.5)).rounded_full().bg(theme.success)),
        TabDotKind::Error => div()
            .flex_shrink_0()
            .size(px(7.0))
            .rounded_full()
            .bg(theme.danger),
        TabDotKind::Idle => div()
            .flex_shrink_0()
            .size(px(6.0))
            .rounded_full()
            .bg(theme.text_muted.opacity(0.45)),
    }
}

/// Classify a [`TabEntry`]'s status dot state for rendering and testing.
pub const fn tab_dot_kind(tab: &TabEntry) -> TabDotKind {
    if matches!(
        tab.status,
        TabStatus::AwaitingApproval | TabStatus::AwaitingQuestion
    ) || tab.attention_count > 0
    {
        return TabDotKind::WaitingAttention;
    }
    match tab.status {
        TabStatus::Running => TabDotKind::Running,
        TabStatus::Error => TabDotKind::Error,
        TabStatus::Idle => {
            if tab.unread_count > 0 {
                TabDotKind::CompletedUnread
            } else {
                TabDotKind::Idle
            }
        }
        TabStatus::AwaitingApproval | TabStatus::AwaitingQuestion => TabDotKind::WaitingAttention,
    }
}

/// Return `true` when open tabs span two or more distinct workspace root directories.
pub fn has_multiple_workspaces(tabs: &[TabEntry]) -> bool {
    let mut distinct: HashSet<&Path> = HashSet::new();
    for tab in tabs {
        distinct.insert(tab.workspace_root.as_path());
        if distinct.len() > 1 {
            return true;
        }
    }
    false
}

/// Compute a subtle workspace tag for `tab` when multiple workspaces are open simultaneously.
///
/// Suppresses redundant tags when `tab.title` already equals the workspace label, and disambiguates
/// duplicate folder basenames by prepending the immediate parent folder name.
pub fn tab_workspace_tag(tab: &TabEntry, all_tabs: &[TabEntry]) -> Option<String> {
    if !has_multiple_workspaces(all_tabs) {
        return None;
    }

    let basename = path_basename(&tab.workspace_root)?;
    let has_basename_collision = all_tabs.iter().any(|other| {
        other.workspace_root != tab.workspace_root
            && path_basename(&other.workspace_root).is_some_and(|b| b == basename)
    });

    let tag = if has_basename_collision {
        tab.workspace_root
            .parent()
            .and_then(path_basename)
            .map_or_else(
                || basename.to_owned(),
                |parent| format!("{parent}/{basename}"),
            )
    } else {
        basename.to_owned()
    };

    if tab.title.trim().eq_ignore_ascii_case(&tag) {
        return None;
    }
    Some(tag)
}

/// Format an unread or attention count badge, capping values above 99 to `"99+"`.
pub fn format_badge_count(count: usize) -> Option<String> {
    match count {
        0 => None,
        1..=99 => Some(count.to_string()),
        _ => Some("99+".to_owned()),
    }
}

fn path_basename(path: &Path) -> Option<&str> {
    path.file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn make_tab(path: &str, title: &str, status: TabStatus) -> TabEntry {
        let mut entry = TabEntry::new(TabId::new(), PathBuf::from(path), None);
        entry.title = title.to_owned();
        entry.status = status;
        entry
    }

    #[test]
    fn maps_tab_status_and_unread_to_dot_kind() {
        let idle = make_tab("/work/a", "a", TabStatus::Idle);
        assert_eq!(tab_dot_kind(&idle), TabDotKind::Idle);

        let mut unread = make_tab("/work/a", "a", TabStatus::Idle);
        unread.unread_count = 2;
        assert_eq!(tab_dot_kind(&unread), TabDotKind::CompletedUnread);

        let running = make_tab("/work/a", "a", TabStatus::Running);
        assert_eq!(tab_dot_kind(&running), TabDotKind::Running);

        let approval = make_tab("/work/a", "a", TabStatus::AwaitingApproval);
        assert_eq!(tab_dot_kind(&approval), TabDotKind::WaitingAttention);

        let question = make_tab("/work/a", "a", TabStatus::AwaitingQuestion);
        assert_eq!(tab_dot_kind(&question), TabDotKind::WaitingAttention);

        let err = make_tab("/work/a", "a", TabStatus::Error);
        assert_eq!(tab_dot_kind(&err), TabDotKind::Error);

        // Pending attention count wins even if status is still Running
        let mut running_with_attention = make_tab("/work/a", "a", TabStatus::Running);
        running_with_attention.attention_count = 1;
        assert_eq!(
            tab_dot_kind(&running_with_attention),
            TabDotKind::WaitingAttention
        );
    }

    #[test]
    fn computes_workspace_tags_and_disambiguates_collisions() {
        let t1 = make_tab("/work/alpha", "Refactor parser", TabStatus::Idle);
        let t2 = make_tab("/work/alpha", "Fix tests", TabStatus::Idle);
        assert!(!has_multiple_workspaces(&[t1.clone(), t2.clone()]));
        assert_eq!(tab_workspace_tag(&t1, &[t1.clone(), t2]), None);

        let t3 = make_tab("/work/beta", "beta", TabStatus::Idle);
        let multi = vec![t1.clone(), t3.clone()];
        assert!(has_multiple_workspaces(&multi));
        assert_eq!(tab_workspace_tag(&t1, &multi).as_deref(), Some("alpha"));
        // Suppress redundant tag when tab title already equals workspace basename
        assert_eq!(tab_workspace_tag(&t3, &multi), None);

        // Colliding basenames across different parent directories get parent/basename tags
        let c1 = make_tab("/clients/acme/app", "Fix billing", TabStatus::Idle);
        let c2 = make_tab("/clients/nova/app", "Add tests", TabStatus::Idle);
        let colliding = vec![c1.clone(), c2.clone()];
        assert_eq!(
            tab_workspace_tag(&c1, &colliding).as_deref(),
            Some("acme/app")
        );
        assert_eq!(
            tab_workspace_tag(&c2, &colliding).as_deref(),
            Some("nova/app")
        );
    }

    #[test]
    fn formats_badge_counts_with_cap() {
        assert_eq!(format_badge_count(0), None);
        assert_eq!(format_badge_count(1).as_deref(), Some("1"));
        assert_eq!(format_badge_count(99).as_deref(), Some("99"));
        assert_eq!(format_badge_count(100).as_deref(), Some("99+"));
    }

    #[gpui::test]
    fn tabbar_view_renders_multi_workspace_tabs(cx: &mut gpui::TestAppContext) {
        use crate::state::types::DesktopPreferences;

        cx.update(|cx| cx.set_global(MedalTheme::dark()));
        let app_state = cx.update(|cx| AppState::create(DesktopPreferences::default(), cx));

        let (_tabbar, cx) =
            cx.add_window_view(|_window, cx| TabbarView::new(app_state.clone(), cx));

        app_state.update(cx, |state, cx| {
            let t1 = state.open_tab_pure(PathBuf::from("/work/alpha"), None);
            let t2 = state.open_tab_pure(PathBuf::from("/work/beta"), None);
            let _ = state.update_tab_status_pure(t1, TabStatus::AwaitingApproval, 1, true);
            let _ = state.update_tab_status_pure(t2, TabStatus::Running, 0, false);
            cx.notify();
        });
        cx.run_until_parked();

        app_state.read_with(cx, |state, _cx| {
            assert_eq!(state.tabs.len(), 2);
            assert!(has_multiple_workspaces(&state.tabs));
        });
    }
}
