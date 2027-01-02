//! Application settings modal: Appearance, Sandbox Policy, and Permissions.

use std::fmt;
use std::path::PathBuf;

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use medal_app::sandbox::SandboxPolicyUpdate;
use medal_core::{PolicyAction, PolicyRule};
use medal_protocol::CapabilityKind;

use crate::runtime::protocol::UiCommand;
use crate::state::types::{ActiveModal, ThemePreference};
use crate::state::{AppState, SessionViewModel};
use crate::theme::{MedalTheme, metrics};
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, TextEditor, TextEditorEvent, chrome,
};

/// Active section tab displayed inside [`SettingsModal`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SettingsTab {
    /// Theme preference (`System` / `Dark` / `Light`) and session overview.
    #[default]
    Appearance,
    /// Session-scoped OS process sandbox controls (`SandboxPolicyUpdate`).
    Sandbox,
    /// Static permission rules (`PolicyRule`), disk config reload, and credentials link.
    Permissions,
}

impl SettingsTab {
    /// All settings tabs in display order.
    pub const ALL: [Self; 3] = [Self::Appearance, Self::Sandbox, Self::Permissions];

    /// Display label for the tab strip.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Appearance => "Appearance",
            Self::Sandbox => "Sandbox Policy",
            Self::Permissions => "Permissions",
        }
    }
}

/// Selectable permission capability option in the Quick Add Rule form.
const CAPABILITY_OPTIONS: &[(Option<CapabilityKind>, &str, &str)] = &[
    (None, "Any (*)", "any"),
    (Some(CapabilityKind::Pure), "Pure", "pure"),
    (Some(CapabilityKind::FsRead), "FS Read", "fs-read"),
    (Some(CapabilityKind::FsWrite), "FS Write", "fs-write"),
    (
        Some(CapabilityKind::ProcessExec),
        "Process Exec",
        "process-exec",
    ),
    (Some(CapabilityKind::Network), "Network", "network"),
    (Some(CapabilityKind::McpExternal), "MCP", "mcp-external"),
    (Some(CapabilityKind::Subagent), "Subagent", "subagent"),
];

/// Events emitted by [`SettingsModal`] toward [`super::ModalHostView`].
#[derive(Debug, Clone)]
pub enum SettingsModalEvent {
    /// Forward a [`UiCommand`] (`UpdateSandboxPolicy`, `AddPermissionRule`, `RemovePermissionRule`, `ReloadConfig`).
    SendCommand(UiCommand),
    /// Persist and apply a new [`ThemePreference`].
    SetThemePreference(ThemePreference),
    /// Switch directly to the provider authentication modal.
    OpenAuthModal,
    /// Dismiss the settings modal.
    Close,
}

/// Pure helper validating form fields and constructing a [`PolicyRule`].
pub fn build_permission_rule(
    action: PolicyAction,
    hard_deny: bool,
    capability: Option<CapabilityKind>,
    raw_tool_pattern: &str,
) -> Result<PolicyRule, String> {
    let tool_pattern = raw_tool_pattern.trim().to_owned();
    let tool_pattern = (!tool_pattern.is_empty() && tool_pattern != "*").then_some(tool_pattern);

    if capability.is_none() && tool_pattern.is_none() {
        return Err(
            "Wildcard capability '*' requires an explicit tool pattern (e.g. 'shell_*')."
                .to_owned(),
        );
    }

    let effective_hard_deny = action == PolicyAction::Deny && hard_deny;
    let action_slug = match action {
        PolicyAction::Allow => "allow",
        PolicyAction::Ask => "ask",
        PolicyAction::Deny if effective_hard_deny => "hard-deny",
        PolicyAction::Deny => "deny",
    };
    let cap_slug = capability_slug(capability);
    let id = match &tool_pattern {
        Some(pat) => {
            let safe_pat: String = pat
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect();
            format!("user-{action_slug}-{cap_slug}-{safe_pat}")
        }
        None => format!("user-{action_slug}-{cap_slug}"),
    };

    Ok(PolicyRule {
        id,
        tool_pattern,
        capability,
        action,
        hard_deny: effective_hard_deny,
        reason: Some("configured via Desktop Settings".to_owned()),
    })
}

const fn capability_slug(capability: Option<CapabilityKind>) -> &'static str {
    match capability {
        None => "any",
        Some(CapabilityKind::Pure) => "pure",
        Some(CapabilityKind::FsRead) => "fs-read",
        Some(CapabilityKind::FsWrite) => "fs-write",
        Some(CapabilityKind::ProcessExec) => "process-exec",
        Some(CapabilityKind::Network) => "network",
        Some(CapabilityKind::McpExternal) => "mcp-external",
        Some(CapabilityKind::Subagent) => "subagent",
        Some(_) => "other",
    }
}

const fn capability_display_label(capability: Option<CapabilityKind>) -> &'static str {
    match capability {
        None => "*",
        Some(CapabilityKind::Pure) => "pure",
        Some(CapabilityKind::FsRead) => "fs_read",
        Some(CapabilityKind::FsWrite) => "fs_write",
        Some(CapabilityKind::ProcessExec) => "process_exec",
        Some(CapabilityKind::Network) => "network",
        Some(CapabilityKind::McpExternal) => "mcp_external",
        Some(CapabilityKind::Subagent) => "subagent",
        Some(_) => "other",
    }
}

/// Three-tab desktop settings modal (Appearance, Sandbox Policy, Permissions).
pub struct SettingsModal {
    app_state: Entity<AppState>,
    session: Entity<SessionViewModel>,
    active_tab: SettingsTab,

    // Sandbox Policy controls
    git_write_enabled: bool,
    writable_path_editor: Entity<TextEditor>,
    read_path_editor: Entity<TextEditor>,
    socket_path_editor: Entity<TextEditor>,
    session_writable_paths: Vec<String>,
    session_read_paths: Vec<String>,
    session_sockets: Vec<String>,

    // Permissions form controls
    rule_action: PolicyAction,
    rule_hard_deny: bool,
    rule_capability: Option<CapabilityKind>,
    rule_pattern_editor: Entity<TextEditor>,
    remove_selector_editor: Entity<TextEditor>,

    feedback: Option<(String, bool)>,
    scroll_handle: ScrollHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
    session_subscription: Subscription,
}

impl fmt::Debug for SettingsModal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SettingsModal")
            .field("active_tab", &self.active_tab)
            .field("git_write_enabled", &self.git_write_enabled)
            .field("rule_action", &self.rule_action)
            .field("rule_capability", &self.rule_capability)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<SettingsModalEvent> for SettingsModal {}

impl Focusable for SettingsModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsModal {
    /// Construct a new [`SettingsModal`] bound to `app_state` and the active `session`.
    pub fn new(
        app_state: Entity<AppState>,
        session: Entity<SessionViewModel>,
        cx: &mut Context<Self>,
    ) -> Self {
        let writable_path_editor =
            cx.new(|cx| TextEditor::single_line("/path/to/writable/directory", cx));
        let read_path_editor =
            cx.new(|cx| TextEditor::single_line("~/.kube or ~/.docker/config.json", cx));
        let socket_path_editor = cx.new(|cx| TextEditor::single_line("/var/run/docker.sock", cx));
        let rule_pattern_editor =
            cx.new(|cx| TextEditor::single_line("Optional tool glob, e.g. shell_*", cx));
        let remove_selector_editor =
            cx.new(|cx| TextEditor::single_line("Rule ID or 1-based #index", cx));

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.observe(&app_state, |_this, _state, cx| cx.notify()));

        subscriptions.push(cx.subscribe(
            &writable_path_editor,
            |this, _ed, event: &TextEditorEvent, cx| match event {
                TextEditorEvent::Submit => this.add_writable_path(cx),
                TextEditorEvent::Cancel => cx.emit(SettingsModalEvent::Close),
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe(
            &read_path_editor,
            |this, _ed, event: &TextEditorEvent, cx| match event {
                TextEditorEvent::Submit => this.add_read_path(cx),
                TextEditorEvent::Cancel => cx.emit(SettingsModalEvent::Close),
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe(
            &socket_path_editor,
            |this, _ed, event: &TextEditorEvent, cx| match event {
                TextEditorEvent::Submit => this.add_unix_socket(cx),
                TextEditorEvent::Cancel => cx.emit(SettingsModalEvent::Close),
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe(
            &rule_pattern_editor,
            |this, _ed, event: &TextEditorEvent, cx| match event {
                TextEditorEvent::Submit => this.add_permission_rule(cx),
                TextEditorEvent::Cancel => cx.emit(SettingsModalEvent::Close),
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe(
            &remove_selector_editor,
            |this, _ed, event: &TextEditorEvent, cx| match event {
                TextEditorEvent::Submit => this.remove_permission_rule_from_input(cx),
                TextEditorEvent::Cancel => cx.emit(SettingsModalEvent::Close),
                _ => {}
            },
        ));

        let session_subscription = cx.observe(&session, |_this, _session, cx| cx.notify());

        Self {
            app_state,
            session,
            active_tab: SettingsTab::Appearance,
            git_write_enabled: false,
            writable_path_editor,
            read_path_editor,
            socket_path_editor,
            session_writable_paths: Vec::new(),
            session_read_paths: Vec::new(),
            session_sockets: Vec::new(),
            rule_action: PolicyAction::Allow,
            rule_hard_deny: false,
            rule_capability: Some(CapabilityKind::FsWrite),
            rule_pattern_editor,
            remove_selector_editor,
            feedback: None,
            scroll_handle: ScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
            session_subscription,
        }
    }

    /// Rebind the modal to a newly active tab's [`SessionViewModel`].
    pub fn set_session(&mut self, session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        self.session_subscription = cx.observe(&session, |_this, _session, cx| cx.notify());
        self.session = session;
        cx.notify();
    }

    /// Move keyboard focus to this modal so `Escape` dismissal works immediately.
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle);
        cx.notify();
    }

    /// Switch the active [`SettingsTab`].
    pub fn select_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        if self.active_tab != tab {
            self.active_tab = tab;
            self.feedback = None;
            cx.notify();
        }
    }

    fn permission_rules<'a>(&self, cx: &'a App) -> &'a [PolicyRule] {
        let from_app = &self.app_state.read(cx).permission_rules;
        if from_app.is_empty() {
            &self.session.read(cx).model.permission_rules
        } else {
            from_app
        }
    }

    fn toggle_git_write(&mut self, allow: bool, cx: &mut Context<Self>) {
        self.git_write_enabled = allow;
        self.feedback = Some((
            if allow {
                "Enabled session .git write access (.git/hooks and .git/config stay locked)."
                    .to_owned()
            } else {
                "Restricted .git directory back to read-only for this session.".to_owned()
            },
            false,
        ));
        cx.emit(SettingsModalEvent::SendCommand(
            UiCommand::UpdateSandboxPolicy {
                update: SandboxPolicyUpdate::SetGitWrite(allow),
            },
        ));
        cx.notify();
    }

    fn add_writable_path(&mut self, cx: &mut Context<Self>) {
        let raw = self.writable_path_editor.read(cx).text().trim().to_owned();
        if raw.is_empty() {
            self.feedback = Some(("Enter a directory path to allow writes.".to_owned(), true));
            cx.notify();
            return;
        }
        if !self.session_writable_paths.contains(&raw) {
            self.session_writable_paths.push(raw.clone());
        }
        self.writable_path_editor.update(cx, TextEditor::clear);
        self.feedback = Some((format!("Added writable sandbox path '{raw}'."), false));
        cx.emit(SettingsModalEvent::SendCommand(
            UiCommand::UpdateSandboxPolicy {
                update: SandboxPolicyUpdate::AllowWrite(PathBuf::from(raw)),
            },
        ));
        cx.notify();
    }

    fn add_read_path(&mut self, cx: &mut Context<Self>) {
        let raw = self.read_path_editor.read(cx).text().trim().to_owned();
        if raw.is_empty() {
            self.feedback = Some((
                "Enter a path to exempt from sensitive read blocking.".to_owned(),
                true,
            ));
            cx.notify();
            return;
        }
        if !self.session_read_paths.contains(&raw) {
            self.session_read_paths.push(raw.clone());
        }
        self.read_path_editor.update(cx, TextEditor::clear);
        self.feedback = Some((format!("Added read-exempt path '{raw}'."), false));
        cx.emit(SettingsModalEvent::SendCommand(
            UiCommand::UpdateSandboxPolicy {
                update: SandboxPolicyUpdate::AllowRead(PathBuf::from(raw)),
            },
        ));
        cx.notify();
    }

    fn add_unix_socket(&mut self, cx: &mut Context<Self>) {
        let raw = self.socket_path_editor.read(cx).text().trim().to_owned();
        if raw.is_empty() {
            self.feedback = Some(("Enter a Unix domain socket path to allow.".to_owned(), true));
            cx.notify();
            return;
        }
        if !self.session_sockets.contains(&raw) {
            self.session_sockets.push(raw.clone());
        }
        self.socket_path_editor.update(cx, TextEditor::clear);
        self.feedback = Some((format!("Allowed Unix socket '{raw}'."), false));
        cx.emit(SettingsModalEvent::SendCommand(
            UiCommand::UpdateSandboxPolicy {
                update: SandboxPolicyUpdate::AllowSocket(PathBuf::from(raw)),
            },
        ));
        cx.notify();
    }

    fn reset_sandbox_policy(&mut self, cx: &mut Context<Self>) {
        self.git_write_enabled = false;
        self.session_writable_paths.clear();
        self.session_read_paths.clear();
        self.session_sockets.clear();
        self.feedback = Some((
            "Reset session sandbox policy back to disk configuration baseline.".to_owned(),
            false,
        ));
        cx.emit(SettingsModalEvent::SendCommand(
            UiCommand::UpdateSandboxPolicy {
                update: SandboxPolicyUpdate::Reset,
            },
        ));
        cx.notify();
    }

    fn add_permission_rule(&mut self, cx: &mut Context<Self>) {
        let pattern = self.rule_pattern_editor.read(cx).text().to_owned();
        match build_permission_rule(
            self.rule_action,
            self.rule_hard_deny,
            self.rule_capability,
            &pattern,
        ) {
            Ok(rule) => {
                let id = rule.id.clone();
                self.rule_pattern_editor.update(cx, TextEditor::clear);
                self.feedback = Some((format!("Requested permission rule '{id}'."), false));
                cx.emit(SettingsModalEvent::SendCommand(
                    UiCommand::AddPermissionRule { rule },
                ));
                cx.notify();
            }
            Err(err) => {
                self.feedback = Some((err, true));
                cx.notify();
            }
        }
    }

    fn remove_permission_rule(&mut self, selector: &str, cx: &mut Context<Self>) {
        let cleaned = selector.trim().to_owned();
        if cleaned.is_empty() {
            self.feedback = Some((
                "Enter a rule ID or 1-based index to remove.".to_owned(),
                true,
            ));
            cx.notify();
            return;
        }
        self.feedback = Some((format!("Removing permission rule '{cleaned}'..."), false));
        cx.emit(SettingsModalEvent::SendCommand(
            UiCommand::RemovePermissionRule { selector: cleaned },
        ));
        cx.notify();
    }

    fn remove_permission_rule_from_input(&mut self, cx: &mut Context<Self>) {
        let selector = self.remove_selector_editor.read(cx).text().to_owned();
        if !selector.trim().is_empty() {
            self.remove_selector_editor.update(cx, TextEditor::clear);
        }
        self.remove_permission_rule(&selector, cx);
    }

    fn open_auth_modal(&mut self, cx: &mut Context<Self>) {
        self.app_state.update(cx, |state, cx| {
            state.open_modal(
                ActiveModal::Auth {
                    initial_provider: None,
                    required: false,
                },
                cx,
            );
        });
        cx.emit(SettingsModalEvent::OpenAuthModal);
    }

    fn on_key_down(event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let mods = event.keystroke.modifiers;
        if event.keystroke.key == "escape"
            && !mods.platform
            && !mods.control
            && !mods.alt
            && !mods.shift
        {
            cx.stop_propagation();
            cx.emit(SettingsModalEvent::Close);
        }
    }

    fn render_tab_bar(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> impl IntoElement {
        let mut bar = div()
            .flex()
            .items_center()
            .gap(MedalTheme::space_2())
            .px(px(metrics::SPACE_5))
            .py(MedalTheme::space_2())
            .bg(theme.bg_sidebar);

        for tab in SettingsTab::ALL {
            let active = self.active_tab == tab;
            bar = bar.child(
                chrome::interactive_pill(
                    SharedString::from(format!("settings-tab-{}", tab.label())),
                    tab.label(),
                    BadgeTone::Accent,
                    active,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.select_tab(tab, cx);
                })),
            );
        }
        bar
    }

    #[allow(clippy::too_many_lines)]
    fn render_appearance_tab(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> gpui::Div {
        let current_pref = self.app_state.read(cx).preferences.theme;
        let model = &self.session.read(cx).model;
        let active_model = if model.model_id.is_empty() {
            "Unconfigured".to_owned()
        } else if model.provider_id.is_empty() {
            model.model_id.clone()
        } else {
            format!("{}/{}", model.provider_id, model.model_id)
        };
        let provider_count = if self.app_state.read(cx).auth_summaries.is_empty() {
            model.configured_providers.len()
        } else {
            self.app_state.read(cx).auth_summaries.len()
        };

        let mut theme_cards = div().flex().items_center().gap(MedalTheme::space_2());
        for (pref, desc) in [
            (ThemePreference::System, "Match macOS live"),
            (ThemePreference::Dark, "Obsidian + Amber"),
            (ThemePreference::Light, "Porcelain + Amber"),
        ] {
            let selected = current_pref == pref;
            theme_cards = theme_cards.child(
                div()
                    .id(SharedString::from(format!(
                        "settings-theme-{}",
                        pref.label()
                    )))
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .p(MedalTheme::space_3())
                    .rounded(MedalTheme::radius_md())
                    .bg(if selected {
                        theme.accent_subtle
                    } else {
                        theme.bg_input
                    })
                    .border_1()
                    .border_color(if selected {
                        theme.accent_border
                    } else {
                        theme.border_subtle
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.bg_surface_hover))
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.feedback =
                            Some((format!("Theme preference set to {}.", pref.label()), false));
                        cx.emit(SettingsModalEvent::SetThemePreference(pref));
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(MedalTheme::text_sm())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(if selected {
                                        theme.accent
                                    } else {
                                        theme.text_primary
                                    })
                                    .child(pref.label()),
                            )
                            .child(if selected {
                                chrome::badge("Active", BadgeTone::Accent, theme)
                            } else {
                                div()
                            }),
                    )
                    .child(
                        div()
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_muted)
                            .child(desc),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(MedalTheme::space_4())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(MedalTheme::space_2())
                    .child(section_title("Theme", theme))
                    .child(theme_cards),
            )
            .child(chrome::divider(theme))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(MedalTheme::space_3())
                    .p(MedalTheme::space_3())
                    .rounded(MedalTheme::radius_md())
                    .bg(theme.bg_input)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(MedalTheme::text_sm())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text_primary)
                                    .child("Provider Credentials"),
                            )
                            .child(
                                div()
                                    .text_size(MedalTheme::text_xs())
                                    .text_color(theme.text_muted)
                                    .child(format!(
                                        "{provider_count} saved provider credential(s) · Active: {active_model}"
                                    )),
                            ),
                    )
                    .child(
                        chrome::button(
                            "settings-appearance-auth-btn",
                            "Manage Provider Credentials",
                            ButtonVariant::Secondary,
                            ButtonSize::Md,
                            theme,
                        )
                        .on_click(cx.listener(|this, _ev, _window, cx| this.open_auth_modal(cx))),
                    ),
            )
    }

    #[allow(clippy::too_many_lines)]
    fn render_sandbox_tab(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> gpui::Div {
        let sandbox_enabled = self.session.read(cx).model.sandbox_enabled;
        let status_badge = if sandbox_enabled {
            chrome::badge("Sandbox Active", BadgeTone::Success, theme)
        } else {
            chrome::badge("Sandbox Disabled", BadgeTone::Danger, theme)
        };

        div()
            .flex()
            .flex_col()
            .gap(MedalTheme::space_4())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(MedalTheme::space_3())
                    .p(MedalTheme::space_3())
                    .rounded(MedalTheme::radius_md())
                    .bg(theme.bg_input)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(MedalTheme::space_2())
                                    .child(
                                        div()
                                            .text_size(MedalTheme::text_sm())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.text_primary)
                                            .child("OS Process Sandbox"),
                                    )
                                    .child(status_badge),
                            )
                            .child(
                                div()
                                    .text_size(MedalTheme::text_xs())
                                    .text_color(theme.text_muted)
                                    .child(
                                        "Overrides apply live to this session without weakening disk config.",
                                    ),
                            ),
                    )
                    .child(
                        chrome::button(
                            "sandbox-reset-btn",
                            "Reset Session Sandbox",
                            ButtonVariant::Secondary,
                            ButtonSize::Sm,
                            theme,
                        )
                        .on_click(
                            cx.listener(|this, _ev, _window, cx| this.reset_sandbox_policy(cx)),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(MedalTheme::space_3())
                    .p(MedalTheme::space_3())
                    .rounded(MedalTheme::radius_md())
                    .bg(theme.bg_input)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(MedalTheme::text_sm())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text_primary)
                                    .child(".git Directory Write Access"),
                            )
                            .child(
                                div()
                                    .text_size(MedalTheme::text_xs())
                                    .text_color(theme.text_muted)
                                    .child(".git/hooks and .git/config remain hard-protected."),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_1())
                            .child(
                                chrome::interactive_pill(
                                    "sandbox-git-ro",
                                    "Read-only",
                                    BadgeTone::Neutral,
                                    !self.git_write_enabled,
                                    theme,
                                )
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.toggle_git_write(false, cx);
                                })),
                            )
                            .child(
                                chrome::interactive_pill(
                                    "sandbox-git-rw",
                                    "Allow .git Write",
                                    BadgeTone::Warning,
                                    self.git_write_enabled,
                                    theme,
                                )
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.toggle_git_write(true, cx);
                                })),
                            ),
                    ),
            )
            .child(render_path_input_group(
                "Extra Writable Paths (extra_writable_paths)",
                "sandbox-add-write-btn",
                self.writable_path_editor.clone(),
                &self.session_writable_paths,
                BadgeTone::Accent,
                theme,
                cx.listener(|this, _ev, _window, cx| this.add_writable_path(cx)),
            ))
            .child(render_path_input_group(
                "Read-Exempt Host Paths (allow_read_paths)",
                "sandbox-add-read-btn",
                self.read_path_editor.clone(),
                &self.session_read_paths,
                BadgeTone::Info,
                theme,
                cx.listener(|this, _ev, _window, cx| this.add_read_path(cx)),
            ))
            .child(render_path_input_group(
                "Allowed Unix Domain Sockets (allow_unix_sockets)",
                "sandbox-add-socket-btn",
                self.socket_path_editor.clone(),
                &self.session_sockets,
                BadgeTone::Warning,
                theme,
                cx.listener(|this, _ev, _window, cx| this.add_unix_socket(cx)),
            ))
    }

    #[allow(clippy::too_many_lines)]
    fn render_permissions_tab(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> gpui::Div {
        let rules: Vec<PolicyRule> = self.permission_rules(cx).to_vec();

        let mut action_row = div().flex().flex_wrap().gap(MedalTheme::space_2());
        for (action, hard_deny, label, tone) in [
            (PolicyAction::Allow, false, "Allow", BadgeTone::Success),
            (PolicyAction::Ask, false, "Ask", BadgeTone::Warning),
            (PolicyAction::Deny, false, "Deny", BadgeTone::Danger),
            (PolicyAction::Deny, true, "Hard Deny", BadgeTone::Danger),
        ] {
            let active = self.rule_action == action && self.rule_hard_deny == hard_deny;
            action_row = action_row.child(
                chrome::interactive_pill(
                    SharedString::from(format!("perm-action-{label}")),
                    label,
                    tone,
                    active,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.rule_action = action;
                    this.rule_hard_deny = hard_deny;
                    cx.notify();
                })),
            );
        }

        let mut cap_row = div().flex().flex_wrap().gap(MedalTheme::space_1());
        for &(cap, label, slug) in CAPABILITY_OPTIONS {
            let active = self.rule_capability == cap;
            cap_row = cap_row.child(
                chrome::interactive_pill(
                    SharedString::from(format!("perm-cap-{slug}")),
                    label,
                    BadgeTone::Info,
                    active,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.rule_capability = cap;
                    cx.notify();
                })),
            );
        }

        let mut rule_list = div().flex().flex_col().gap(MedalTheme::space_1());
        if rules.is_empty() {
            rule_list = rule_list.child(
                div()
                    .px(MedalTheme::space_3())
                    .py(MedalTheme::space_2())
                    .rounded(MedalTheme::radius_md())
                    .bg(theme.bg_input)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .text_size(MedalTheme::text_sm())
                    .text_color(theme.text_muted)
                    .child("No custom permission rules configured. Using safe policy defaults."),
            );
        } else {
            for (idx, rule) in rules.iter().enumerate() {
                let rule_id = rule.id.clone();
                let (action_label, action_tone) = match rule.action {
                    PolicyAction::Allow => ("Allow", BadgeTone::Success),
                    PolicyAction::Ask => ("Ask", BadgeTone::Warning),
                    PolicyAction::Deny if rule.hard_deny => ("Hard Deny", BadgeTone::Danger),
                    PolicyAction::Deny => ("Deny", BadgeTone::Danger),
                };

                let mut tags = div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(MedalTheme::space_1())
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .font_family(MedalTheme::mono_font())
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_muted)
                            .child(format!("#{}", idx + 1)),
                    )
                    .child(chrome::badge(action_label, action_tone, theme))
                    .child(chrome::badge(
                        capability_display_label(rule.capability),
                        BadgeTone::Info,
                        theme,
                    ));

                if let Some(pat) = &rule.tool_pattern {
                    tags = tags.child(chrome::badge(pat.clone(), BadgeTone::Neutral, theme));
                }
                tags = tags.child(
                    div()
                        .font_family(MedalTheme::mono_font())
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.text_secondary)
                        .truncate()
                        .child(rule.id.clone()),
                );

                rule_list = rule_list.child(
                    div()
                        .id(("perm-rule-row", idx))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(MedalTheme::space_2())
                        .px(MedalTheme::space_3())
                        .py(MedalTheme::space_2())
                        .rounded(MedalTheme::radius_md())
                        .bg(theme.bg_input)
                        .border_1()
                        .border_color(theme.border_subtle)
                        .child(tags)
                        .child(
                            chrome::button(
                                ("perm-remove-row", idx),
                                "Remove",
                                ButtonVariant::Ghost,
                                ButtonSize::Sm,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |this, _ev, _window, cx| {
                                    this.remove_permission_rule(&rule_id, cx);
                                },
                            )),
                        ),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .gap(MedalTheme::space_4())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(MedalTheme::space_2())
                    .p(MedalTheme::space_3())
                    .rounded(MedalTheme::radius_md())
                    .bg(theme.bg_input)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .child(section_title("Add Permission Rule", theme))
                    .child(action_row)
                    .child(cap_row)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_2())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(self.rule_pattern_editor.clone()),
                            )
                            .child(
                                chrome::button(
                                    "perm-add-rule-btn",
                                    "Add Rule",
                                    ButtonVariant::Primary,
                                    ButtonSize::Md,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |this, _ev, _window, cx| {
                                        this.add_permission_rule(cx);
                                    },
                                )),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(MedalTheme::space_2())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(section_title("Active Permission Rules", theme))
                            .child(chrome::badge(
                                format!("{}", rules.len()),
                                BadgeTone::Neutral,
                                theme,
                            )),
                    )
                    .child(rule_list)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_2())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(self.remove_selector_editor.clone()),
                            )
                            .child(
                                chrome::button(
                                    "perm-remove-selector-btn",
                                    "Remove Selector",
                                    ButtonVariant::Secondary,
                                    ButtonSize::Md,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |this, _ev, _window, cx| {
                                        this.remove_permission_rule_from_input(cx);
                                    },
                                )),
                            ),
                    ),
            )
            .child(chrome::divider(theme))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(MedalTheme::space_2())
                    .child(
                        chrome::button(
                            "perm-reload-config-btn",
                            "Reload Disk Config",
                            ButtonVariant::Secondary,
                            ButtonSize::Md,
                            theme,
                        )
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.feedback = Some((
                                "Reloading config.toml & credentials from disk...".to_owned(),
                                false,
                            ));
                            cx.emit(SettingsModalEvent::SendCommand(UiCommand::ReloadConfig {
                                trust_project: None,
                            }));
                            cx.notify();
                        })),
                    )
                    .child(
                        chrome::button(
                            "perm-manage-auth-btn",
                            "Manage Provider Credentials",
                            ButtonVariant::Secondary,
                            ButtonSize::Md,
                            theme,
                        )
                        .on_click(cx.listener(|this, _ev, _window, cx| this.open_auth_modal(cx))),
                    ),
            )
    }
}

impl Render for SettingsModal {
    #[allow(clippy::too_many_lines)]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();

        let tab_body = match self.active_tab {
            SettingsTab::Appearance => self.render_appearance_tab(&theme, cx),
            SettingsTab::Sandbox => self.render_sandbox_tab(&theme, cx),
            SettingsTab::Permissions => self.render_permissions_tab(&theme, cx),
        };

        let mut content = div()
            .id("settings-modal-scroll-body")
            .overflow_y_scroll()
            .track_scroll(&self.scroll_handle)
            .max_h(px(480.0))
            .flex()
            .flex_col()
            .gap(MedalTheme::space_3())
            .px(px(metrics::SPACE_5))
            .py(MedalTheme::space_4())
            .child(tab_body);

        if let Some((msg, is_error)) = &self.feedback {
            let (bg, border, text_color, badge_label, tone) = if *is_error {
                (
                    theme.danger_subtle,
                    theme.danger.opacity(0.4),
                    theme.danger,
                    "Error",
                    BadgeTone::Danger,
                )
            } else {
                (
                    theme.success_subtle,
                    theme.success.opacity(0.4),
                    theme.success,
                    "Updated",
                    BadgeTone::Success,
                )
            };
            content = content.child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(MedalTheme::space_2())
                    .px(MedalTheme::space_3())
                    .py(MedalTheme::space_2())
                    .rounded(MedalTheme::radius_md())
                    .bg(bg)
                    .border_1()
                    .border_color(border)
                    .child(chrome::badge(badge_label, tone, &theme))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(MedalTheme::text_sm())
                            .text_color(text_color)
                            .child(msg.clone()),
                    ),
            );
        }

        chrome::card_shell(&theme)
            .id("settings-modal-sheet")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|_this, event, window, cx| {
                Self::on_key_down(event, window, cx);
            }))
            .w(px(640.0))
            .max_w(px(680.0))
            .rounded(MedalTheme::radius_xl())
            .overflow_hidden()
            .font_family(MedalTheme::ui_font())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(metrics::SPACE_5))
                    .py(MedalTheme::space_4())
                    .child(
                        div()
                            .text_size(MedalTheme::text_lg())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary)
                            .child("Settings"),
                    )
                    .child(
                        chrome::icon_button(
                            "settings-close-btn",
                            "×",
                            ButtonVariant::Ghost,
                            &theme,
                        )
                        .on_click(cx.listener(
                            |_this, _ev, _window, cx| {
                                cx.emit(SettingsModalEvent::Close);
                            },
                        )),
                    ),
            )
            .child(chrome::divider(&theme))
            .child(self.render_tab_bar(&theme, cx))
            .child(chrome::divider(&theme))
            .child(content)
            .child(chrome::divider(&theme))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(metrics::SPACE_5))
                    .py(MedalTheme::space_3())
                    .bg(theme.bg_sidebar)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_1())
                            .child(chrome::kbd_hint("Esc", &theme))
                            .child(
                                div()
                                    .text_size(MedalTheme::text_xs())
                                    .text_color(theme.text_muted)
                                    .child("to close"),
                            ),
                    )
                    .child(
                        chrome::button(
                            "settings-done-btn",
                            "Done",
                            ButtonVariant::Primary,
                            ButtonSize::Md,
                            &theme,
                        )
                        .on_click(cx.listener(
                            |_this, _ev, _window, cx| {
                                cx.emit(SettingsModalEvent::Close);
                            },
                        )),
                    ),
            )
    }
}

fn section_title(title: &'static str, theme: &MedalTheme) -> gpui::Div {
    div()
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.text_secondary)
        .child(title)
}

fn render_path_input_group(
    label: &'static str,
    button_id: &'static str,
    editor: Entity<TextEditor>,
    added_paths: &[String],
    chip_tone: BadgeTone,
    theme: &MedalTheme,
    on_add: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Div {
    let mut group = div()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_2())
        .child(section_title(label, theme))
        .child(
            div()
                .flex()
                .items_center()
                .gap(MedalTheme::space_2())
                .child(div().flex_1().min_w_0().child(editor))
                .child(
                    chrome::button(
                        button_id,
                        "Add",
                        ButtonVariant::Secondary,
                        ButtonSize::Md,
                        theme,
                    )
                    .on_click(on_add),
                ),
        );

    if !added_paths.is_empty() {
        let mut chips = div().flex().flex_wrap().gap(MedalTheme::space_1());
        for path in added_paths {
            chips = chips.child(chrome::pill(path.clone(), chip_tone, theme));
        }
        group = group.child(chips);
    }

    group
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_permission_rule_validates_wildcard_and_constructs_deterministic_ids() {
        let allow_write = build_permission_rule(
            PolicyAction::Allow,
            false,
            Some(CapabilityKind::FsWrite),
            "edit_file",
        )
        .expect("allow fs_write rule");
        assert_eq!(allow_write.id, "user-allow-fs-write-edit_file");
        assert_eq!(allow_write.action, PolicyAction::Allow);
        assert_eq!(allow_write.capability, Some(CapabilityKind::FsWrite));
        assert_eq!(allow_write.tool_pattern.as_deref(), Some("edit_file"));
        assert!(!allow_write.hard_deny);

        let hard_deny =
            build_permission_rule(PolicyAction::Deny, true, None, "shell_*").expect("hard deny");
        assert_eq!(hard_deny.id, "user-hard-deny-any-shell_-");
        assert_eq!(hard_deny.action, PolicyAction::Deny);
        assert_eq!(hard_deny.capability, None);
        assert_eq!(hard_deny.tool_pattern.as_deref(), Some("shell_*"));
        assert!(hard_deny.hard_deny);

        // Wildcard capability without an explicit pattern must fail
        assert!(build_permission_rule(PolicyAction::Allow, false, None, "").is_err());
        assert!(build_permission_rule(PolicyAction::Allow, false, None, " * ").is_err());
    }

    #[gpui::test]
    fn settings_modal_emits_sandbox_and_permission_commands(cx: &mut gpui::TestAppContext) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use crate::state::types::{DesktopPreferences, TabId};

        let events: Rc<RefCell<Vec<SettingsModalEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = Rc::clone(&events);

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-settings"), cx)
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (modal, vcx) = cx.add_window_view(|window, cx| {
            let settings = SettingsModal::new(app_clone, session_clone, cx);
            let entity = cx.entity();
            cx.subscribe(
                &entity,
                move |_this, _emitter, ev: &SettingsModalEvent, _cx| {
                    events_clone.borrow_mut().push(ev.clone());
                },
            )
            .detach();
            window.activate_window();
            settings
        });
        vcx.run_until_parked();

        // Sandbox policy mutations
        modal.update(vcx, |m, cx| {
            m.select_tab(SettingsTab::Sandbox, cx);
            m.toggle_git_write(true, cx);
            m.writable_path_editor
                .update(cx, |ed, cx| ed.set_text("/tmp/cache", cx));
            m.add_writable_path(cx);
            m.read_path_editor
                .update(cx, |ed, cx| ed.set_text("~/.kube", cx));
            m.add_read_path(cx);
            m.socket_path_editor
                .update(cx, |ed, cx| ed.set_text("/var/run/docker.sock", cx));
            m.add_unix_socket(cx);
            m.reset_sandbox_policy(cx);
        });
        vcx.run_until_parked();

        // Permission rule add & remove + opening Auth modal
        modal.update(vcx, |m, cx| {
            m.select_tab(SettingsTab::Permissions, cx);
            m.rule_pattern_editor
                .update(cx, |ed, cx| ed.set_text("write_file", cx));
            m.add_permission_rule(cx);
            m.remove_permission_rule("user-allow-fs-write-write_file", cx);
            m.open_auth_modal(cx);
        });
        vcx.run_until_parked();

        app_state.read_with(vcx, |state, _| {
            assert!(matches!(
                state.active_modal,
                Some(ActiveModal::Auth {
                    required: false,
                    ..
                })
            ));
        });

        let captured = events.borrow();
        let has_sandbox = |expected: SandboxPolicyUpdate| {
            captured.iter().any(|ev| {
                matches!(
                    ev,
                    SettingsModalEvent::SendCommand(UiCommand::UpdateSandboxPolicy { update })
                        if *update == expected
                )
            })
        };
        assert!(has_sandbox(SandboxPolicyUpdate::SetGitWrite(true)));
        assert!(has_sandbox(SandboxPolicyUpdate::AllowWrite(PathBuf::from(
            "/tmp/cache"
        ))));
        assert!(has_sandbox(SandboxPolicyUpdate::AllowRead(PathBuf::from(
            "~/.kube"
        ))));
        assert!(has_sandbox(SandboxPolicyUpdate::AllowSocket(
            PathBuf::from("/var/run/docker.sock")
        )));
        assert!(has_sandbox(SandboxPolicyUpdate::Reset));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::AddPermissionRule { rule })
                if rule.id == "user-allow-fs-write-write_file"
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::RemovePermissionRule { selector })
                if selector == "user-allow-fs-write-write_file"
        )));
    }
}
