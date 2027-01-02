//! macOS unified transparent `38px` [`TitlebarView`] with workspace/branch indicators,
//! model/effort & policy selectors, context/cost summary, and panel/theme controls.

use std::fmt;
use std::path::Path;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    ClickEvent, Context, Corner, Deferred, Div, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent, ParentElement as _, Render,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, Subscription, Window,
    WindowControlArea, anchored, deferred, div, px,
};
use medal_protocol::{PolicyMode, ThinkingConfig, ThinkingMode};

use crate::state::app_state::AppState;
use crate::state::types::{InspectorTab, TabId, ThemePreference};
use crate::theme::{MedalTheme, metrics};
use crate::ui::primitives::{BadgeTone, ButtonVariant, chrome};

/// All policy modes displayed in the titlebar policy selector popover in ascending permissiveness.
const POLICY_MENU_ORDER: [PolicyMode; 5] = [
    PolicyMode::Plan,
    PolicyMode::Standard,
    PolicyMode::AutoEdit,
    PolicyMode::BypassApprovals,
    PolicyMode::Yolo,
];

/// Events emitted by [`TitlebarView`] for the root workbench shell to coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TitlebarEvent {
    /// Toggle the left workspace/session sidebar (`Cmd+B`).
    ToggleSidebar,
    /// Toggle the right inspector drawer (`Cmd+I`).
    ToggleInspector,
    /// Open (or switch) the right inspector drawer to a specific [`InspectorTab`].
    OpenInspectorTab(InspectorTab),
    /// Open the `Cmd+P` fuzzy model and reasoning effort picker modal.
    OpenModelPicker,
    /// Open the provider authentication / API key setup modal.
    OpenAuthModal,
    /// Open the desktop settings modal.
    OpenSettings,
    /// Cycle the active session's [`PolicyMode`].
    CyclePolicyMode,
    /// Explicitly select a target [`PolicyMode`] from the policy selector popover.
    SelectPolicyMode(PolicyMode),
    /// Cycle the desktop [`ThemePreference`] (`System` -> `Dark` -> `Light` -> `System`).
    CycleTheme,
    /// Open the native folder picker or workspace switcher.
    OpenWorkspacePicker,
}

/// Snapshot of active-session metadata read by [`TitlebarView`] during rendering.
struct ActiveSessionSnapshot {
    workspace_name: String,
    git_branch: Option<String>,
    model_id: String,
    thinking: ThinkingConfig,
    policy_mode: PolicyMode,
    provider_ready: bool,
    utilization_percent: Option<u8>,
    needs_compaction: bool,
    estimated_cost_usd: Option<f64>,
}

/// Custom macOS `38px` unified transparent titlebar view.
///
/// Observes [`AppState`] and automatically tracks the currently active tab's
/// [`crate::state::SessionViewModel`] so model, thinking effort, policy mode, Git branch, and
/// context/cost indicators stay live across tab switches without manual external refreshes.
pub struct TitlebarView {
    app_state: Entity<AppState>,
    policy_menu_open: bool,
    align_with_sidebar: bool,
    observed_session_tab: Option<TabId>,
    _app_subscription: Subscription,
    session_subscription: Option<Subscription>,
}

impl fmt::Debug for TitlebarView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TitlebarView")
            .field("policy_menu_open", &self.policy_menu_open)
            .field("align_with_sidebar", &self.align_with_sidebar)
            .field("observed_session_tab", &self.observed_session_tab)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<TitlebarEvent> for TitlebarView {}

impl TitlebarView {
    /// Create a [`TitlebarView`] bound to `app_state`.
    pub fn new(app_state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let app_subscription = cx.observe(&app_state, |this, _app_state, cx| {
            this.sync_active_session_observer(cx);
            cx.notify();
        });

        let mut view = Self {
            app_state,
            policy_menu_open: false,
            align_with_sidebar: true,
            observed_session_tab: None,
            _app_subscription: app_subscription,
            session_subscription: None,
        };
        view.sync_active_session_observer(cx);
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

    /// Dismiss the policy selector popover if open.
    pub fn close_policy_menu(&mut self, cx: &mut Context<Self>) {
        if self.policy_menu_open {
            self.policy_menu_open = false;
            cx.notify();
        }
    }

    /// Whether the inline policy mode selector popover is currently open.
    pub const fn is_policy_menu_open(&self) -> bool {
        self.policy_menu_open
    }

    fn sync_active_session_observer(&mut self, cx: &mut Context<Self>) {
        let (active_tab_id, active_session) = {
            let state = self.app_state.read(cx);
            (state.active_tab, state.active_session())
        };

        if self.observed_session_tab == active_tab_id
            && (active_session.is_some() == self.session_subscription.is_some())
        {
            return;
        }

        self.observed_session_tab = active_tab_id;
        self.session_subscription =
            active_session.map(|session| cx.observe(&session, |_this, _session, cx| cx.notify()));
    }

    fn read_active_snapshot(&self, cx: &Context<Self>) -> ActiveSessionSnapshot {
        let state = self.app_state.read(cx);
        let active_tab = state.active_tab_entry();

        if let Some(session_entity) = state.active_session() {
            let vm = session_entity.read(cx);
            let model = &vm.model;
            let utilization_percent = model
                .status
                .as_ref()
                .map(|status| status.context.utilization_percent);
            let needs_compaction = model
                .status
                .as_ref()
                .is_some_and(|status| status.context.needs_compaction);

            return ActiveSessionSnapshot {
                workspace_name: format_workspace_badge_name(&model.workspace_root),
                git_branch: model.git_branch.clone(),
                model_id: model.model_id.clone(),
                thinking: model.thinking.clone(),
                policy_mode: model.policy_mode,
                provider_ready: model.provider_ready,
                utilization_percent,
                needs_compaction,
                estimated_cost_usd: model.estimated_cost_usd,
            };
        }

        let workspace_name = active_tab.map_or_else(
            || "No Workspace".to_owned(),
            |tab| format_workspace_badge_name(&tab.workspace_root),
        );
        let git_branch = active_tab.and_then(|tab| tab.git_branch.clone());

        ActiveSessionSnapshot {
            workspace_name,
            git_branch,
            model_id: String::new(),
            thinking: ThinkingConfig::disabled(),
            policy_mode: PolicyMode::Standard,
            provider_ready: true,
            utilization_percent: None,
            needs_compaction: false,
            estimated_cost_usd: None,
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
        let clamped_sidebar_w =
            sidebar_width.clamp(metrics::SIDEBAR_MIN_WIDTH, metrics::SIDEBAR_MAX_WIDTH);
        let sidebar_toggle = render_panel_toggle_button(
            "titlebar-toggle-sidebar",
            true,
            sidebar_open,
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

        if self.align_with_sidebar && sidebar_open {
            div()
                .flex()
                .items_center()
                .h_full()
                .flex_shrink_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .w(px(clamped_sidebar_w))
                        .h_full()
                        .pl(MedalTheme::traffic_light_inset_left())
                        .pr(MedalTheme::space_2())
                        .border_r_1()
                        .border_color(theme.border)
                        .window_control_area(WindowControlArea::Drag)
                        .child(sidebar_toggle)
                        .child(chrome::kbd_hint("⌘B", theme)),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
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
            div()
                .flex()
                .items_center()
                .gap(px(6.0))
                .h_full()
                .pl(leading_pad)
                .flex_shrink_0()
                .child(sidebar_toggle)
                .child(div().w(px(1.0)).h(px(14.0)).bg(theme.border))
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
            .gap(px(6.0))
            .h(px(24.0))
            .px(px(8.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_elevated.opacity(0.65))
            .border_1()
            .border_color(theme.border_subtle)
            .text_size(MedalTheme::text_xs())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.text_primary)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(text_primary))
            .active(move |s| s.bg(active_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                this.policy_menu_open = false;
                cx.emit(TitlebarEvent::OpenWorkspacePicker);
            }))
            .child(render_folder_glyph(theme))
            .child(label)
            .child(
                div()
                    .text_size(px(9.0))
                    .text_color(theme.text_muted)
                    .child("▾"),
            )
    }

    fn render_git_branch_chip(
        branch: &str,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let label = format!("⎇ {}", truncate_label(branch, 22));
        let hover_bg = theme.bg_surface_hover;
        let text_primary = theme.text_primary;

        div()
            .id("titlebar-git-branch")
            .flex()
            .items_center()
            .h(px(24.0))
            .px(px(7.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_code.opacity(0.75))
            .border_1()
            .border_color(theme.border_subtle)
            .font_family(MedalTheme::mono_font())
            .text_size(MedalTheme::text_xs())
            .text_color(theme.text_secondary)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(text_primary))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                this.policy_menu_open = false;
                cx.emit(TitlebarEvent::OpenInspectorTab(InspectorTab::Changes));
            }))
            .child(label)
    }

    fn render_right_section(
        &self,
        snapshot: &ActiveSessionSnapshot,
        theme_pref: ThemePreference,
        inspector_open: bool,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> Div {
        let model_or_auth = if snapshot.provider_ready {
            Self::render_model_pill(&snapshot.model_id, &snapshot.thinking, theme, cx)
                .into_any_element()
        } else {
            Self::render_sign_in_cta(theme, cx).into_any_element()
        };

        let policy_control = self.render_policy_control(snapshot.policy_mode, theme, cx);
        let context_pill = Self::render_context_cost_pill(snapshot, theme, cx);

        let hover_bg = theme.bg_surface_hover;
        let active_bg = theme.bg_surface_active;
        let hover_text = theme.text_primary;

        let theme_btn = div()
            .id("titlebar-cycle-theme")
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(4.0))
            .h(px(24.0))
            .px(px(7.0))
            .rounded(MedalTheme::radius_md())
            .text_size(MedalTheme::text_xs())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.text_secondary)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(hover_text))
            .active(move |s| s.bg(active_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                this.policy_menu_open = false;
                cx.emit(TitlebarEvent::CycleTheme);
            }))
            .child(theme_button_glyph(theme_pref))
            .child(theme_button_label(theme_pref));

        let settings_btn =
            chrome::icon_button("titlebar-open-settings", "⚙", ButtonVariant::Ghost, theme)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                    this.policy_menu_open = false;
                    cx.emit(TitlebarEvent::OpenSettings);
                }));

        let inspector_toggle = render_panel_toggle_button(
            "titlebar-toggle-inspector",
            false,
            inspector_open,
            theme,
            cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                this.policy_menu_open = false;
                cx.emit(TitlebarEvent::ToggleInspector);
            }),
        );

        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .pr(MedalTheme::space_3())
            .flex_shrink_0()
            .child(model_or_auth)
            .child(policy_control)
            .child(context_pill)
            .child(div().w(px(1.0)).h(px(14.0)).mx(px(2.0)).bg(theme.border))
            .child(theme_btn)
            .child(settings_btn)
            .child(inspector_toggle)
    }

    fn render_model_pill(
        model_id: &str,
        thinking: &ThinkingConfig,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let label = truncate_label(&format_model_effort_label(model_id, thinking), 34);
        let hover_bg = theme.bg_surface_hover;
        let active_bg = theme.bg_surface_active;
        let border_strong = theme.border_strong;

        div()
            .id("titlebar-model-picker")
            .flex()
            .items_center()
            .gap(px(6.0))
            .h(px(24.0))
            .px(px(8.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_elevated)
            .border_1()
            .border_color(theme.border)
            .text_size(MedalTheme::text_xs())
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.text_primary)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).border_color(border_strong))
            .active(move |s| s.bg(active_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                this.policy_menu_open = false;
                cx.emit(TitlebarEvent::OpenModelPicker);
            }))
            .child(chrome::status_dot(BadgeTone::Accent, theme))
            .child(label)
            .child(chrome::kbd_hint("⌘P", theme))
    }

    fn render_sign_in_cta(theme: &MedalTheme, cx: &Context<Self>) -> Stateful<Div> {
        let hover_bg = theme.accent_hover;
        let active_bg = theme.accent.opacity(0.86);

        div()
            .id("titlebar-sign-in-cta")
            .flex()
            .items_center()
            .gap(px(5.0))
            .h(px(24.0))
            .px(px(10.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.accent)
            .border_1()
            .border_color(theme.accent)
            .text_size(MedalTheme::text_xs())
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.text_inverse)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).border_color(hover_bg))
            .active(move |s| s.bg(active_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                this.policy_menu_open = false;
                cx.emit(TitlebarEvent::OpenAuthModal);
            }))
            .child("Sign in")
    }

    fn render_policy_control(
        &self,
        policy_mode: PolicyMode,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Div {
        let tone = policy_mode_tone(policy_mode);
        let (bg, border, text_color) = policy_pill_colors(tone, theme);
        let hover_bg = match tone {
            BadgeTone::Warning => theme.warning_subtle.opacity(1.0),
            BadgeTone::Danger => theme.danger_subtle.opacity(1.0),
            _ => theme.bg_surface_hover,
        };
        let label = policy_mode_label(policy_mode);

        let popover = self
            .policy_menu_open
            .then(|| Self::render_policy_popover(policy_mode, theme, cx));

        div()
            .relative()
            .flex()
            .items_center()
            .child(
                div()
                    .id("titlebar-policy-pill")
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .h(px(24.0))
                    .px(px(8.0))
                    .rounded(MedalTheme::radius_md())
                    .bg(bg)
                    .border_1()
                    .border_color(border)
                    .text_size(MedalTheme::text_xs())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(text_color)
                    .whitespace_nowrap()
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(|this, ev: &ClickEvent, _window, cx| {
                        if ev.modifiers().shift {
                            this.policy_menu_open = false;
                            cx.emit(TitlebarEvent::CyclePolicyMode);
                        } else {
                            this.policy_menu_open = !this.policy_menu_open;
                        }
                        cx.notify();
                    }))
                    .child(chrome::status_dot(tone, theme))
                    .child(label)
                    .child(div().text_size(px(9.0)).opacity(0.75).child("▾")),
            )
            .children(popover)
    }

    fn render_policy_popover(
        active_mode: PolicyMode,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Deferred {
        let mut menu = chrome::card_shell(theme)
            .id("titlebar-policy-popover")
            .w(px(268.0))
            .p(px(4.0))
            .gap(px(2.0))
            .on_mouse_down_out(cx.listener(|this, _ev: &MouseDownEvent, _window, cx| {
                if this.policy_menu_open {
                    this.policy_menu_open = false;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(8.0))
                    .py(px(4.0))
                    .child(
                        div()
                            .text_size(MedalTheme::text_xs())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_muted)
                            .child("POLICY MODE"),
                    )
                    .child(
                        div()
                            .id("titlebar-policy-cycle-link")
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_muted)
                            .cursor_pointer()
                            .hover({
                                let accent = theme.accent;
                                move |s| s.text_color(accent)
                            })
                            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                                this.policy_menu_open = false;
                                cx.emit(TitlebarEvent::CyclePolicyMode);
                                cx.notify();
                            }))
                            .child("Cycle ⇧Click"),
                    ),
            );

        for mode in POLICY_MENU_ORDER {
            menu = menu.child(Self::render_policy_option_row(
                mode,
                mode == active_mode,
                theme,
                cx,
            ));
        }

        deferred(
            anchored()
                .anchor(Corner::TopRight)
                .offset(gpui::point(px(0.0), px(28.0)))
                .child(menu),
        )
        .with_priority(2)
    }

    fn render_policy_option_row(
        mode: PolicyMode,
        is_active: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let tone = policy_mode_tone(mode);
        let row_bg = if is_active {
            theme.bg_surface_active
        } else {
            theme.bg_elevated.opacity(0.0)
        };
        let hover_bg = theme.bg_surface_hover;
        let row_id = SharedString::from(format!("policy-opt-{}", policy_mode_label(mode)));

        div()
            .id(row_id)
            .flex()
            .items_start()
            .justify_between()
            .gap(MedalTheme::space_2())
            .px(px(8.0))
            .py(px(6.0))
            .rounded(MedalTheme::radius_md())
            .bg(row_bg)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _ev: &ClickEvent, _window, cx| {
                this.policy_menu_open = false;
                cx.emit(TitlebarEvent::SelectPolicyMode(mode));
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(px(8.0))
                    .child(div().mt(px(4.0)).child(chrome::status_dot(tone, theme)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .child(
                                div()
                                    .text_size(MedalTheme::text_sm())
                                    .font_weight(if is_active {
                                        FontWeight::SEMIBOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(if matches!(mode, PolicyMode::Yolo) {
                                        theme.danger
                                    } else {
                                        theme.text_primary
                                    })
                                    .child(policy_mode_label(mode)),
                            )
                            .child(
                                div()
                                    .text_size(MedalTheme::text_xs())
                                    .text_color(theme.text_muted)
                                    .child(policy_mode_description(mode)),
                            ),
                    ),
            )
            .when(is_active, |el| {
                el.child(
                    div()
                        .text_size(MedalTheme::text_xs())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.accent)
                        .child("✓"),
                )
            })
    }

    fn render_context_cost_pill(
        snapshot: &ActiveSessionSnapshot,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let label =
            format_context_cost_pill(snapshot.utilization_percent, snapshot.estimated_cost_usd);
        let tone = context_pill_tone(snapshot.utilization_percent, snapshot.needs_compaction);
        let (bg, border, text_color) = policy_pill_colors(tone, theme);
        let hover_bg = theme.bg_surface_hover;

        div()
            .id("titlebar-context-cost")
            .flex()
            .items_center()
            .gap(px(5.0))
            .h(px(24.0))
            .px(px(8.0))
            .rounded(MedalTheme::radius_md())
            .bg(bg)
            .border_1()
            .border_color(border)
            .font_family(MedalTheme::mono_font())
            .text_size(MedalTheme::text_xs())
            .text_color(text_color)
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(|this, _ev: &ClickEvent, _window, cx| {
                this.policy_menu_open = false;
                cx.emit(TitlebarEvent::OpenInspectorTab(InspectorTab::Context));
            }))
            .child(label)
    }
}

impl Render for TitlebarView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = *cx.global::<MedalTheme>();
        let (sidebar_open, sidebar_width, inspector_open, theme_pref) = {
            let state = self.app_state.read(cx);
            (
                state.sidebar_open,
                state.preferences.sidebar_width,
                state.inspector_open,
                state.preferences.theme,
            )
        };
        let snapshot = self.read_active_snapshot(cx);

        let left = self.render_left_section(sidebar_open, sidebar_width, &snapshot, &theme, cx);
        let right = self.render_right_section(&snapshot, theme_pref, inspector_open, &theme, cx);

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
                    .min_w(px(16.0))
                    .window_control_area(WindowControlArea::Drag)
                    .on_mouse_down(MouseButton::Left, |ev: &MouseDownEvent, window, _cx| {
                        if ev.click_count == 2 {
                            window.zoom_window();
                        }
                    }),
            )
            .child(right)
    }
}

/// Render a sharp geometric left-sidebar or right-inspector toggle icon button.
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
    let pane_fill = if is_open {
        theme.accent
    } else {
        theme.text_muted.opacity(0.35)
    };
    let bg = if is_open {
        theme.bg_surface_active.opacity(0.65)
    } else {
        theme.bg_canvas.opacity(0.0)
    };
    let hover_bg = theme.bg_surface_hover;
    let active_bg = theme.bg_surface_active;

    let inner_pane = div().w(px(4.0)).h_full().bg(pane_fill);
    let inner_body = div().flex_1().h_full();

    let mut glyph = div()
        .flex()
        .w(px(14.0))
        .h(px(11.0))
        .rounded(px(2.5))
        .border_1()
        .border_color(icon_color)
        .overflow_hidden();

    glyph = if is_left_panel {
        glyph
            .child(inner_pane.border_r_1().border_color(icon_color))
            .child(inner_body)
    } else {
        glyph
            .child(inner_body)
            .child(inner_pane.border_l_1().border_color(icon_color))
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
        .child(glyph)
}

/// Small geometric folder mark drawn purely with GPUI primitives (no icon font dependency).
fn render_folder_glyph(theme: &MedalTheme) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .w(px(12.0))
        .h(px(10.0))
        .child(
            div()
                .w(px(5.0))
                .h(px(2.5))
                .rounded_t(px(1.5))
                .bg(theme.accent.opacity(0.85)),
        )
        .child(
            div()
                .w_full()
                .h(px(7.5))
                .rounded_b(px(2.0))
                .rounded_tr(px(2.0))
                .bg(theme.accent.opacity(0.28))
                .border_1()
                .border_color(theme.accent.opacity(0.75)),
        )
}

fn policy_pill_colors(tone: BadgeTone, theme: &MedalTheme) -> (gpui::Hsla, gpui::Hsla, gpui::Hsla) {
    match tone {
        BadgeTone::Neutral => (theme.bg_elevated, theme.border, theme.text_secondary),
        BadgeTone::Accent => (theme.accent_subtle, theme.accent_border, theme.accent),
        BadgeTone::Success => (
            theme.success_subtle,
            theme.success.opacity(0.35),
            theme.success,
        ),
        BadgeTone::Warning => (
            theme.warning_subtle,
            theme.warning.opacity(0.45),
            theme.warning,
        ),
        BadgeTone::Danger => (
            theme.danger_subtle,
            theme.danger.opacity(0.50),
            theme.danger,
        ),
        BadgeTone::Info => (theme.info_subtle, theme.info.opacity(0.40), theme.info),
    }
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
        PolicyMode::Plan => "Read-only exploration; blocks writes & shell",
        PolicyMode::Standard => "Ask before file edits, shell, and network",
        PolicyMode::AutoEdit => "Auto-approve workspace edits; ask for shell",
        PolicyMode::BypassApprovals => "Auto-approve tools inside the OS sandbox",
        PolicyMode::Yolo => "No approvals or OS sandbox (use with care)",
        _ => "Custom policy mode",
    }
}

/// Semantic [`BadgeTone`] for a [`PolicyMode`] pill (amber for `Auto`, coral for `YOLO`).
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

/// Return the next [`ThemePreference`] in cycle order (`System` -> `Dark` -> `Light` -> `System`).
pub const fn next_theme_preference(preference: ThemePreference) -> ThemePreference {
    match preference {
        ThemePreference::System => ThemePreference::Dark,
        ThemePreference::Dark => ThemePreference::Light,
        ThemePreference::Light => ThemePreference::System,
    }
}

/// Compact Unicode symbol representing a [`ThemePreference`].
pub const fn theme_button_glyph(preference: ThemePreference) -> &'static str {
    match preference {
        ThemePreference::System => "◐",
        ThemePreference::Dark => "☾",
        ThemePreference::Light => "☀",
    }
}

/// Short label representing a [`ThemePreference`].
pub const fn theme_button_label(preference: ThemePreference) -> &'static str {
    match preference {
        ThemePreference::System => "Auto",
        ThemePreference::Dark => "Dark",
        ThemePreference::Light => "Light",
    }
}

/// Format the model + reasoning effort titlebar pill label (e.g. `"claude-sonnet-5-6 · high"`).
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

/// Format the context utilization percentage and estimated USD cost pill (e.g. `"12% · $0.04"`).
pub fn format_context_cost_pill(
    utilization_percent: Option<u8>,
    estimated_cost_usd: Option<f64>,
) -> String {
    let pct = utilization_percent.map(|p| format!("{}%", p.min(100)));
    let cost = estimated_cost_usd.and_then(format_usd_cost);

    match (pct, cost) {
        (Some(p), Some(c)) => format!("{p} · {c}"),
        (Some(p), None) => p,
        (None, Some(c)) => c,
        (None, None) => "0%".to_owned(),
    }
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

fn format_usd_cost(usd: f64) -> Option<String> {
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    if usd == 0.0 {
        return Some("$0.00".to_owned());
    }
    if usd < 0.005 {
        return Some("<$0.01".to_owned());
    }
    Some(format!("${usd:.2}"))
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
    fn theme_cycle_and_labels() {
        assert_eq!(
            next_theme_preference(ThemePreference::System),
            ThemePreference::Dark
        );
        assert_eq!(
            next_theme_preference(ThemePreference::Dark),
            ThemePreference::Light
        );
        assert_eq!(
            next_theme_preference(ThemePreference::Light),
            ThemePreference::System
        );
        assert_eq!(theme_button_label(ThemePreference::System), "Auto");
        assert_eq!(theme_button_label(ThemePreference::Dark), "Dark");
        assert_eq!(theme_button_label(ThemePreference::Light), "Light");
    }

    #[test]
    fn formats_model_effort_and_context_cost_pills() {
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

        assert_eq!(
            format_context_cost_pill(Some(12), Some(0.04)),
            "12% · $0.04"
        );
        assert_eq!(
            format_context_cost_pill(Some(5), Some(0.001)),
            "5% · <$0.01"
        );
        assert_eq!(format_context_cost_pill(Some(42), None), "42%");
        assert_eq!(format_context_cost_pill(None, Some(1.25)), "$1.25");
        assert_eq!(format_context_cost_pill(None, None), "0%");
        assert_eq!(format_context_cost_pill(Some(120), Some(f64::NAN)), "100%");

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

        // Attach a live workspace tab + session and confirm TitlebarView tracks it without panic
        let session = cx.update(|_window, cx| {
            let tab_id = TabId::new();
            let vm = SessionViewModel::create(tab_id, PathBuf::from("/work/medal"), cx);
            app_state.update(cx, |state, cx| {
                state.open_tab_with_id(tab_id, PathBuf::from("/work/medal"), vm.clone(), cx);
            });
            vm
        });
        cx.run_until_parked();

        session.update(cx, |vm, cx| {
            vm.model.model_id = "claude-sonnet-5-6".to_owned();
            vm.model.provider_ready = false;
            vm.model.policy_mode = PolicyMode::BypassApprovals;
            vm.model.git_branch = Some("main".to_owned());
            cx.notify();
        });
        cx.run_until_parked();

        titlebar.read_with(cx, |view, _cx| {
            assert!(!view.is_policy_menu_open());
        });
    }
}
