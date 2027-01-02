//! Modal overlay router hosting [`SettingsModal`], [`ModelPickerModal`], and [`ConfirmModal`]
//! atop a dimmed backdrop.
//!
//! [`ActiveModal::Auth`] routes directly into [`SettingsModal`] opened on
//! [`SettingsSection::Models`] so provider credentials and gateway setup share one unified UI.

pub mod auth;
pub mod confirm;
pub mod model_picker;
pub mod settings;

use std::fmt;
use std::path::PathBuf;

use gpui::{
    App, AppContext as _, Context, Empty, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, ParentElement as _, Render,
    Subscription, Window, div,
};
use medal_protocol::SessionId;

use crate::runtime::protocol::UiCommand;
use crate::state::types::{ActiveModal, ConfirmAction, SettingsSection, ThemePreference};
use crate::state::{AppState, SessionViewModel};
use crate::theme::MedalTheme;
use crate::ui::primitives::chrome;

pub use auth::{
    AuthFormDraft, AuthModal, AuthModalEvent, PROVIDER_PRESETS, ProbeUiState, ProviderAuthPanel,
    ProviderPreset, build_probe_provider_command, build_provider_auth_update, find_provider_preset,
};
pub use confirm::{
    ConfirmCopy, ConfirmModal, ConfirmModalEvent, ConfirmTone, confirm_copy_for_action,
    confirm_event_for_action,
};
pub use model_picker::{
    ModelPickerEvent, ModelPickerModal, ThinkingEffortChoice, filter_catalog_models,
    format_context_window, format_model_pricing, model_supports_prompt_cache,
};
pub use settings::{
    ApprovalPolicyDraft, ApproverKind, ApproverProfileForm, CustomModelDraft,
    RuntimePreferencesDraft, SandboxDefaultsDraft, SettingsModal, SettingsModalEvent, SettingsTab,
    build_approval_config_update, build_approver_profile_draft, build_custom_model_config,
    build_default_settings_patch, build_permission_rule, build_runtime_preferences_patch,
    build_sandbox_policy_config, parse_cli_args, parse_env_list,
};

/// High-level actions emitted by [`ModalHostView`] for the root workbench shell.
#[derive(Debug, Clone)]
pub enum ModalEvent {
    /// Forward a [`UiCommand`] to the active tab's background `SessionBridge`.
    SendCommand(UiCommand),
    /// Persist and apply a new [`ThemePreference`].
    SetThemePreference(ThemePreference),
    /// Permanently delete a persisted session from disk (after explicit confirmation).
    DeleteSession(SessionId),
    /// Permanently delete a workspace file or folder from disk (after explicit confirmation).
    DeleteWorkspacePath(PathBuf),
    /// Active modal overlay was dismissed.
    Close,
}

enum ActiveDialog {
    ModelPicker(Entity<ModelPickerModal>),
    Settings(Entity<SettingsModal>),
    Confirm(Entity<ConfirmModal>),
}

/// Top-level modal overlay host routing [`AppState::active_modal`] inside a dimmed backdrop.
pub struct ModalHostView {
    app_state: Entity<AppState>,
    session: Entity<SessionViewModel>,
    synced_modal: Option<ActiveModal>,
    active_dialog: Option<ActiveDialog>,
    dialog_subscription: Option<Subscription>,
    nested_confirm: Option<(Entity<ConfirmModal>, Subscription)>,
    needs_initial_focus: bool,
    last_session_revs: (u64, u64),
    last_provider_ready: bool,
    focus_handle: FocusHandle,
    _app_subscription: Subscription,
    session_subscription: Subscription,
}

impl fmt::Debug for ModalHostView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModalHostView")
            .field("synced_modal", &self.synced_modal)
            .field("has_nested_confirm", &self.nested_confirm.is_some())
            .finish_non_exhaustive()
    }
}

impl EventEmitter<ModalEvent> for ModalHostView {}

impl Focusable for ModalHostView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModalHostView {
    /// Construct a new [`ModalHostView`] observing `app_state` and bound to `session`.
    pub fn new(
        app_state: Entity<AppState>,
        session: Entity<SessionViewModel>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (last_session_revs, last_provider_ready) = {
            let model = &session.read(cx).model;
            (
                (model.revisions.config, model.revisions.modals),
                model.provider_ready,
            )
        };

        let app_subscription = cx.observe(&app_state, |this, state, cx| {
            // Only wake ModalHostView when `active_modal` actually changes; active dialogs
            // observe AppState themselves for section/preference/catalog updates.
            if state.read(cx).active_modal == this.synced_modal {
                return;
            }
            this.sync_active_modal(cx);
            cx.notify();
        });
        let session_subscription = Self::observe_session(&session, cx);

        let mut host = Self {
            app_state,
            session,
            synced_modal: None,
            active_dialog: None,
            dialog_subscription: None,
            nested_confirm: None,
            needs_initial_focus: false,
            last_session_revs,
            last_provider_ready,
            focus_handle: cx.focus_handle(),
            _app_subscription: app_subscription,
            session_subscription,
        };
        host.sync_active_modal(cx);
        host
    }

    fn observe_session(session: &Entity<SessionViewModel>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(session, |this, session, cx| {
            // Do zero work and skip `cx.notify()` when no modal is open (e.g. 60Hz streaming).
            if this.active_dialog.is_none() && this.nested_confirm.is_none() {
                return;
            }
            let (next_revs, provider_ready) = {
                let model = &session.read(cx).model;
                (
                    (model.revisions.config, model.revisions.modals),
                    model.provider_ready,
                )
            };
            if next_revs == this.last_session_revs && provider_ready == this.last_provider_ready {
                return;
            }
            this.last_session_revs = next_revs;
            this.last_provider_ready = provider_ready;
            cx.notify();
        })
    }

    /// Rebind the modal host and any currently open dialog to the newly active session.
    pub fn set_session(&mut self, session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        self.session_subscription = Self::observe_session(&session, cx);
        {
            let model = &session.read(cx).model;
            self.last_session_revs = (model.revisions.config, model.revisions.modals);
            self.last_provider_ready = model.provider_ready;
        }
        self.session = session.clone();

        // Dismiss any session-scoped confirmation dialog (top-level or nested over Settings)
        // when switching workspaces so it cannot target the newly bound workspace.
        let cleared_nested = self.nested_confirm.take().is_some();

        match &self.active_dialog {
            Some(ActiveDialog::ModelPicker(modal)) => {
                modal.update(cx, |m, cx| m.set_session(session, cx));
            }
            Some(ActiveDialog::Settings(modal)) => {
                modal.update(cx, |m, cx| m.set_session(session, cx));
                if cleared_nested {
                    self.needs_initial_focus = true;
                }
            }
            Some(ActiveDialog::Confirm(_)) => {
                self.dismiss(cx);
                return;
            }
            None => {}
        }

        if self.active_dialog.is_some() || cleared_nested {
            cx.notify();
        }
    }

    /// Whether a nested [`ConfirmModal`] is currently stacked above an open dialog (e.g. Settings).
    pub const fn has_nested_confirm(&self) -> bool {
        self.nested_confirm.is_some()
    }

    /// Whether the currently displayed modal allows backdrop-click / `Escape` dismissal.
    pub fn can_dismiss(&self, cx: &App) -> bool {
        if self.nested_confirm.is_some() {
            return true;
        }
        let Some(modal) = &self.synced_modal else {
            return false;
        };
        is_modal_dismissible(modal, self.session.read(cx).model.provider_ready)
    }

    /// Whether any active modal text editor currently has an in-progress macOS CJK IME composition.
    pub fn has_composing_editor(&self, cx: &App) -> bool {
        if self.nested_confirm.is_some() {
            return false;
        }
        match &self.active_dialog {
            Some(ActiveDialog::ModelPicker(modal)) => modal.read(cx).has_composing_editor(cx),
            Some(ActiveDialog::Settings(modal)) => modal.read(cx).has_composing_editor(cx),
            Some(ActiveDialog::Confirm(_)) | None => false,
        }
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.nested_confirm = None;
        self.app_state.update(cx, |state, cx| {
            state.close_modal(cx);
        });
        self.sync_active_modal(cx);
        cx.emit(ModalEvent::Close);
        cx.notify();
    }

    fn open_nested_confirm(&mut self, action: ConfirmAction, cx: &mut Context<Self>) {
        let entity = cx.new(|cx| ConfirmModal::new(action, cx));
        let sub = cx.subscribe(
            &entity,
            |this, _modal, event: &ConfirmModalEvent, cx| match event {
                ConfirmModalEvent::SendCommand(cmd) => {
                    cx.emit(ModalEvent::SendCommand(cmd.clone()));
                    this.dismiss_nested_confirm(cx);
                }
                ConfirmModalEvent::DeleteSession(session_id) => {
                    cx.emit(ModalEvent::DeleteSession(*session_id));
                    this.dismiss_nested_confirm(cx);
                }
                ConfirmModalEvent::DeleteWorkspacePath(path) => {
                    cx.emit(ModalEvent::DeleteWorkspacePath(path.clone()));
                    this.dismiss_nested_confirm(cx);
                }
                ConfirmModalEvent::Cancel => this.dismiss_nested_confirm(cx),
            },
        );
        self.nested_confirm = Some((entity, sub));
        self.needs_initial_focus = true;
        cx.notify();
    }

    fn dismiss_nested_confirm(&mut self, cx: &mut Context<Self>) {
        if self.nested_confirm.take().is_some() {
            self.needs_initial_focus = true;
            cx.notify();
        }
    }

    fn open_settings_dialog(
        &mut self,
        initial_section: SettingsSection,
        initial_provider: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let app_state = self.app_state.clone();
        let session = self.session.clone();
        let entity = cx.new(|cx| {
            SettingsModal::new_for_section(
                app_state,
                session,
                initial_section,
                initial_provider,
                cx,
            )
        });
        let sub = cx.subscribe(
            &entity,
            |this, _modal, event: &SettingsModalEvent, cx| match event {
                SettingsModalEvent::SendCommand(cmd) => {
                    cx.emit(ModalEvent::SendCommand(cmd.clone()));
                }
                SettingsModalEvent::SetThemePreference(pref) => {
                    cx.emit(ModalEvent::SetThemePreference(*pref));
                }
                SettingsModalEvent::RequestConfirm(action) => {
                    // Stack ConfirmModal above SettingsModal so unsaved Settings edits survive.
                    this.open_nested_confirm(action.clone(), cx);
                }
                SettingsModalEvent::Close => {
                    if this.nested_confirm.is_some() {
                        this.dismiss_nested_confirm(cx);
                    } else if this.can_dismiss(cx) {
                        this.dismiss(cx);
                    }
                }
            },
        );
        self.active_dialog = Some(ActiveDialog::Settings(entity));
        self.dialog_subscription = Some(sub);
    }

    fn sync_active_modal(&mut self, cx: &mut Context<Self>) {
        let desired = self.app_state.read(cx).active_modal.clone();
        if desired == self.synced_modal {
            return;
        }
        self.synced_modal.clone_from(&desired);
        self.dialog_subscription = None;
        self.nested_confirm = None;

        let Some(modal) = desired else {
            self.active_dialog = None;
            self.needs_initial_focus = false;
            return;
        };

        {
            let session_model = &self.session.read(cx).model;
            self.last_session_revs = (
                session_model.revisions.config,
                session_model.revisions.modals,
            );
            self.last_provider_ready = session_model.provider_ready;
        }

        let app_state = self.app_state.clone();
        let session = self.session.clone();

        match modal {
            ActiveModal::Auth {
                initial_provider, ..
            } => {
                // Route Auth directly into Settings -> Models & Providers so users have one unified UI.
                self.open_settings_dialog(SettingsSection::Models, initial_provider.as_deref(), cx);
            }
            ActiveModal::ModelPicker => {
                let entity = cx.new(|cx| ModelPickerModal::new(app_state, session, cx));
                let sub =
                    cx.subscribe(
                        &entity,
                        |this, _modal, event: &ModelPickerEvent, cx| match event {
                            ModelPickerEvent::SendCommand(cmd) => {
                                cx.emit(ModalEvent::SendCommand(cmd.clone()));
                            }
                            ModelPickerEvent::Close => this.dismiss(cx),
                        },
                    );
                self.active_dialog = Some(ActiveDialog::ModelPicker(entity));
                self.dialog_subscription = Some(sub);
            }
            ActiveModal::Settings => {
                let initial_section = self.app_state.read(cx).settings_section;
                self.open_settings_dialog(initial_section, None, cx);
            }
            ActiveModal::Confirm(action) => {
                let entity = cx.new(|cx| ConfirmModal::new(action, cx));
                let sub =
                    cx.subscribe(
                        &entity,
                        |this, _modal, event: &ConfirmModalEvent, cx| match event {
                            ConfirmModalEvent::SendCommand(cmd) => {
                                cx.emit(ModalEvent::SendCommand(cmd.clone()));
                                this.dismiss(cx);
                            }
                            ConfirmModalEvent::DeleteSession(session_id) => {
                                cx.emit(ModalEvent::DeleteSession(*session_id));
                                this.dismiss(cx);
                            }
                            ConfirmModalEvent::DeleteWorkspacePath(path) => {
                                cx.emit(ModalEvent::DeleteWorkspacePath(path.clone()));
                                this.dismiss(cx);
                            }
                            ConfirmModalEvent::Cancel => this.dismiss(cx),
                        },
                    );
                self.active_dialog = Some(ActiveDialog::Confirm(entity));
                self.dialog_subscription = Some(sub);
            }
        }
        self.needs_initial_focus = true;
    }

    fn apply_initial_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.needs_initial_focus {
            return;
        }
        self.needs_initial_focus = false;
        if let Some((confirm, _)) = &self.nested_confirm {
            confirm.update(cx, |m, cx| m.focus(window, cx));
            return;
        }
        match &self.active_dialog {
            Some(ActiveDialog::ModelPicker(modal)) => {
                modal.update(cx, |m, cx| m.focus_filter(window, cx));
            }
            Some(ActiveDialog::Settings(modal)) => {
                modal.update(cx, |m, cx| m.focus(window, cx));
            }
            Some(ActiveDialog::Confirm(modal)) => {
                modal.update(cx, |m, cx| m.focus(window, cx));
            }
            None => {}
        }
    }

    fn on_backdrop_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.has_composing_editor(cx) {
            return;
        }
        let mods = event.keystroke.modifiers;
        if event.keystroke.key == "escape"
            && !mods.platform
            && !mods.control
            && !mods.alt
            && !mods.shift
        {
            if self.nested_confirm.is_some() {
                cx.stop_propagation();
                self.dismiss_nested_confirm(cx);
            } else if self.can_dismiss(cx) {
                cx.stop_propagation();
                self.dismiss(cx);
            }
        }
    }
}

/// Pure helper determining whether `modal` can be dismissed via `Escape` or backdrop click.
pub const fn is_modal_dismissible(modal: &ActiveModal, provider_ready: bool) -> bool {
    match modal {
        ActiveModal::Auth { required: true, .. } => provider_ready,
        ActiveModal::Auth {
            required: false, ..
        }
        | ActiveModal::ModelPicker
        | ActiveModal::Settings
        | ActiveModal::Confirm(_) => true,
    }
}

impl Render for ModalHostView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_active_modal(cx);
        self.apply_initial_focus(window, cx);

        let Some(dialog) = &self.active_dialog else {
            return Empty.into_any_element();
        };

        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
        let dialog_el = match dialog {
            ActiveDialog::ModelPicker(entity) => entity.clone().into_any_element(),
            ActiveDialog::Settings(entity) => entity.clone().into_any_element(),
            ActiveDialog::Confirm(entity) => entity.clone().into_any_element(),
        };

        let mut backdrop = chrome::modal_backdrop("modal-host-backdrop", &theme)
            .occlude()
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_backdrop_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _ev, _window, cx| {
                    if this.nested_confirm.is_some() {
                        cx.stop_propagation();
                        this.dismiss_nested_confirm(cx);
                    } else if this.can_dismiss(cx) {
                        cx.stop_propagation();
                        this.dismiss(cx);
                    }
                }),
            )
            .child(
                div()
                    .on_mouse_down(MouseButton::Left, |_ev, _window, cx| {
                        cx.stop_propagation();
                    })
                    .child(dialog_el),
            );

        if let Some((confirm, _)) = &self.nested_confirm {
            backdrop = backdrop.child(
                chrome::modal_backdrop("modal-nested-confirm-backdrop", &theme)
                    .occlude()
                    .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _ev, _window, cx| {
                            cx.stop_propagation();
                            this.dismiss_nested_confirm(cx);
                        }),
                    )
                    .child(
                        div()
                            .on_mouse_down(MouseButton::Left, |_ev, _window, cx| {
                                cx.stop_propagation();
                            })
                            .child(confirm.clone()),
                    ),
            );
        }

        backdrop.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    use gpui::TestAppContext;

    use super::*;
    use crate::state::types::{ConfirmAction, DesktopPreferences, TabId};

    #[test]
    fn dismissibility_allows_settings_model_picker_confirm_and_optional_auth() {
        let blocking = ActiveModal::Auth {
            initial_provider: Some("anthropic".to_owned()),
            required: true,
        };
        assert!(!is_modal_dismissible(&blocking, false));
        assert!(is_modal_dismissible(&blocking, true));

        let optional = ActiveModal::Auth {
            initial_provider: None,
            required: false,
        };
        assert!(is_modal_dismissible(&optional, false));
        assert!(is_modal_dismissible(&ActiveModal::ModelPicker, false));
        assert!(is_modal_dismissible(&ActiveModal::Settings, false));
        assert!(is_modal_dismissible(
            &ActiveModal::Confirm(ConfirmAction::EnableYoloMode),
            false
        ));
    }

    #[gpui::test]
    fn modal_host_routes_auth_into_settings_models_and_dismisses_cleanly(cx: &mut TestAppContext) {
        let events: Rc<RefCell<Vec<ModalEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = Rc::clone(&events);

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-test"), cx)
        });

        let app_for_view = app_state.clone();
        let session_for_view = session.clone();
        let (host, vcx) = cx.add_window_view(|window, cx| {
            let host = ModalHostView::new(app_for_view, session_for_view, cx);
            let entity = cx.entity();
            cx.subscribe(&entity, move |_this, _emitter, ev: &ModalEvent, _cx| {
                events_clone.borrow_mut().push(ev.clone());
            })
            .detach();
            window.activate_window();
            host
        });

        // Open ModelPicker -> Escape dismisses cleanly and emits ModalEvent::Close.
        app_state.update(vcx, |state, cx| {
            state.open_modal(ActiveModal::ModelPicker, cx);
        });
        vcx.run_until_parked();

        host.read_with(vcx, |h, cx| {
            assert!(!h.has_composing_editor(cx));
        });

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();

        app_state.read_with(vcx, |state, _| {
            assert_eq!(state.active_modal, None);
        });
        assert!(
            events
                .borrow()
                .iter()
                .any(|ev| matches!(ev, ModalEvent::Close))
        );

        // ActiveModal::Auth routes into SettingsModal on SettingsSection::Models with initial_provider.
        events.borrow_mut().clear();
        session.update(vcx, |s, cx| {
            s.model.provider_ready = false;
            cx.notify();
        });
        app_state.update(vcx, |state, cx| {
            state.open_modal(
                ActiveModal::Auth {
                    initial_provider: Some("openai".to_owned()),
                    required: false,
                },
                cx,
            );
        });
        vcx.run_until_parked();

        host.read_with(vcx, |h, cx| {
            assert!(h.can_dismiss(cx));
            assert!(!h.has_composing_editor(cx));
            match &h.active_dialog {
                Some(ActiveDialog::Settings(settings)) => {
                    assert_eq!(settings.read(cx).active_section(), SettingsSection::Models);
                    assert_eq!(
                        settings
                            .read(cx)
                            .auth_panel()
                            .expect("models auth panel initialized")
                            .read(cx)
                            .selected_preset(),
                        "openai"
                    );
                }
                _ => panic!("ActiveModal::Auth must route into SettingsModal"),
            }
        });

        // Escape dismisses Settings cleanly even when provider_ready == false.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();

        app_state.read_with(vcx, |state, _| {
            assert_eq!(state.active_modal, None);
        });
        assert!(
            events
                .borrow()
                .iter()
                .any(|ev| matches!(ev, ModalEvent::Close))
        );

        // open_settings(SettingsSection::Approver) opens Settings directly on Approver.
        app_state.update(vcx, |state, cx| {
            state.open_settings(SettingsSection::Approver, cx);
        });
        vcx.run_until_parked();

        host.read_with(vcx, |h, cx| {
            assert!(h.can_dismiss(cx));
            match &h.active_dialog {
                Some(ActiveDialog::Settings(settings)) => {
                    assert_eq!(
                        settings.read(cx).active_section(),
                        SettingsSection::Approver
                    );
                }
                _ => panic!("ActiveModal::Settings must render SettingsModal"),
            }
        });
    }

    #[gpui::test]
    fn nested_confirm_preserves_settings_modal_and_unsaved_drafts(cx: &mut TestAppContext) {
        let events: Rc<RefCell<Vec<ModalEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = Rc::clone(&events);

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-nested"), cx)
        });

        let app_for_view = app_state.clone();
        let session_for_view = session.clone();
        let (host, vcx) = cx.add_window_view(|window, cx| {
            let host = ModalHostView::new(app_for_view, session_for_view, cx);
            let entity = cx.entity();
            cx.subscribe(&entity, move |_this, _emitter, ev: &ModalEvent, _cx| {
                events_clone.borrow_mut().push(ev.clone());
            })
            .detach();
            window.activate_window();
            host
        });

        // Open Settings -> Models and record the SettingsModal entity identity.
        app_state.update(vcx, |state, cx| {
            state.open_settings(SettingsSection::Models, cx);
        });
        vcx.run_until_parked();

        let original_settings = host.read_with(vcx, |h, _| match &h.active_dialog {
            Some(ActiveDialog::Settings(entity)) => entity.clone(),
            _ => panic!("expected SettingsModal"),
        });

        // Emit RequestConfirm from SettingsModal -> ConfirmModal stacks over SettingsModal.
        original_settings.update(vcx, |_settings, cx| {
            cx.emit(SettingsModalEvent::RequestConfirm(
                ConfirmAction::RemoveProviderAuth {
                    provider_id: "anthropic".to_owned(),
                },
            ));
        });
        vcx.run_until_parked();

        host.read_with(vcx, |h, cx| {
            assert!(h.has_nested_confirm());
            assert_eq!(
                app_state.read(cx).active_modal,
                Some(ActiveModal::Settings),
                "Settings must remain the active modal underneath nested confirm"
            );
            match &h.active_dialog {
                Some(ActiveDialog::Settings(entity)) => assert_eq!(entity, &original_settings),
                _ => panic!("SettingsModal entity must be preserved"),
            }
        });

        // Pressing Escape dismisses ONLY the nested ConfirmModal, keeping SettingsModal alive.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();

        host.read_with(vcx, |h, cx| {
            assert!(!h.has_nested_confirm());
            assert_eq!(app_state.read(cx).active_modal, Some(ActiveModal::Settings));
            match &h.active_dialog {
                Some(ActiveDialog::Settings(entity)) => assert_eq!(entity, &original_settings),
                _ => panic!("SettingsModal must remain open after nested cancel"),
            }
        });
        assert!(events.borrow().is_empty());

        // Re-open nested confirm and accept it -> emits RemoveProviderAuth while keeping Settings alive.
        original_settings.update(vcx, |_settings, cx| {
            cx.emit(SettingsModalEvent::RequestConfirm(
                ConfirmAction::RemoveProviderAuth {
                    provider_id: "openai".to_owned(),
                },
            ));
        });
        vcx.run_until_parked();

        let confirm_entity = host.read_with(vcx, |h, _| {
            h.nested_confirm
                .as_ref()
                .map(|(entity, _)| entity.clone())
                .expect("nested confirm entity")
        });
        confirm_entity.update(vcx, |_confirm, cx| {
            cx.emit(ConfirmModalEvent::SendCommand(
                UiCommand::RemoveProviderAuth {
                    provider_id: "openai".to_owned(),
                },
            ));
        });
        vcx.run_until_parked();

        host.read_with(vcx, |h, _| {
            assert!(!h.has_nested_confirm());
            match &h.active_dialog {
                Some(ActiveDialog::Settings(entity)) => assert_eq!(entity, &original_settings),
                _ => panic!("SettingsModal must remain intact after confirming nested modal"),
            }
        });
        assert!(events.borrow().iter().any(|ev| matches!(
            ev,
            ModalEvent::SendCommand(UiCommand::RemoveProviderAuth { provider_id })
                if provider_id == "openai"
        )));
    }

    #[gpui::test]
    fn modal_host_skips_notifications_when_closed_during_streaming_deltas(cx: &mut TestAppContext) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use medal_protocol::TurnId;

        use crate::runtime::protocol::BridgeEvent;

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-gate"), cx)
        });

        let notify_count = Arc::new(AtomicUsize::new(0));
        let notify_clone = Arc::clone(&notify_count);

        let app_for_view = app_state.clone();
        let session_for_view = session.clone();
        let (_host, vcx) = cx.add_window_view(|_window, cx| {
            let host = ModalHostView::new(app_for_view, session_for_view, cx);
            let entity = cx.entity();
            cx.observe(&entity, move |_this, _host, _cx| {
                notify_clone.fetch_add(1, Ordering::Relaxed);
            })
            .detach();
            host
        });
        vcx.run_until_parked();
        notify_count.store(0, Ordering::Relaxed);

        // Emit streaming deltas and unrelated AppState search updates while no modal is open.
        let turn_id = TurnId::new();
        for _ in 0..5 {
            session.update(vcx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::StreamBatch {
                        turn_id,
                        text_delta: "chunk ".to_owned(),
                        thinking_delta: String::new(),
                    },
                    cx,
                );
            });
        }
        app_state.update(vcx, |state, cx| {
            state.set_session_search("foo".to_owned(), cx);
        });
        vcx.run_until_parked();

        assert_eq!(
            notify_count.load(Ordering::Relaxed),
            0,
            "closed ModalHostView must not re-notify on streaming chunks or unrelated AppState updates"
        );
    }

    #[test]
    fn no_modal_source_renders_visible_keyboard_shortcut_hints() {
        let sources = [
            include_str!("mod.rs"),
            include_str!("settings.rs"),
            include_str!("auth.rs"),
            include_str!("model_picker.rs"),
            include_str!("confirm.rs"),
        ];
        // Strip test modules so this assertion itself does not trip on literals.
        for src in sources {
            let prod = src.split("#[cfg(test)]").next().unwrap_or(src);
            assert!(
                !prod.contains("kbd_hint("),
                "modal production code must not call kbd_hint()"
            );
            assert!(
                !prod.contains("shortcut_legend"),
                "modal production code must not render shortcut legends"
            );
            assert!(
                !prod.contains("to close"),
                "modal production code must not render 'to close' shortcut hint"
            );
            assert!(
                !prod.contains("to cancel"),
                "modal production code must not render 'to cancel' shortcut hint"
            );
        }
    }
}
