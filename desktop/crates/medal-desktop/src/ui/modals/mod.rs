//! Modal overlay router hosting [`AuthModal`], [`ModelPickerModal`], [`SettingsModal`], and
//! [`ConfirmModal`] atop a dimmed backdrop.

pub mod auth;
pub mod confirm;
pub mod model_picker;
pub mod settings;

use std::fmt;

use gpui::{
    App, AppContext as _, Context, Empty, Entity, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, KeyDownEvent, MouseButton, ParentElement as _, Render,
    Subscription, Window, div,
};
use medal_protocol::SessionId;

use crate::runtime::protocol::UiCommand;
use crate::state::types::{ActiveModal, ThemePreference};
use crate::state::{AppState, SessionViewModel};
use crate::theme::MedalTheme;
use crate::ui::primitives::chrome;

pub use auth::{
    AuthFormDraft, AuthModal, AuthModalEvent, PROVIDER_PRESETS, ProbeUiState, ProviderPreset,
    build_probe_provider_command, build_provider_auth_update, find_provider_preset,
};
pub use confirm::{
    ConfirmCopy, ConfirmModal, ConfirmModalEvent, ConfirmTone, confirm_copy_for_action,
    confirm_event_for_action,
};
pub use model_picker::{
    ModelPickerEvent, ModelPickerModal, ThinkingEffortChoice, filter_catalog_models,
    format_context_window, format_model_pricing, model_supports_prompt_cache,
};
pub use settings::{SettingsModal, SettingsModalEvent, SettingsTab, build_permission_rule};

/// High-level actions emitted by [`ModalHostView`] for the root workbench shell.
#[derive(Debug, Clone)]
pub enum ModalEvent {
    /// Forward a [`UiCommand`] to the active tab's background `SessionBridge`.
    SendCommand(UiCommand),
    /// Persist and apply a new [`ThemePreference`].
    SetThemePreference(ThemePreference),
    /// Permanently delete a persisted session from disk (after explicit confirmation).
    DeleteSession(SessionId),
    /// Active modal overlay was dismissed.
    Close,
}

enum ActiveDialog {
    Auth(Entity<AuthModal>),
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
    needs_initial_focus: bool,
    focus_handle: FocusHandle,
    _app_subscription: Subscription,
    session_subscription: Subscription,
}

impl fmt::Debug for ModalHostView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModalHostView")
            .field("synced_modal", &self.synced_modal)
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
        let app_subscription = cx.observe(&app_state, |this, _state, cx| {
            this.sync_active_modal(cx);
            cx.notify();
        });
        let session_subscription = cx.observe(&session, |_this, _session, cx| cx.notify());

        let mut host = Self {
            app_state,
            session,
            synced_modal: None,
            active_dialog: None,
            dialog_subscription: None,
            needs_initial_focus: false,
            focus_handle: cx.focus_handle(),
            _app_subscription: app_subscription,
            session_subscription,
        };
        host.sync_active_modal(cx);
        host
    }

    /// Rebind the modal host and any currently open dialog to the newly active tab's session.
    pub fn set_session(&mut self, session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        self.session_subscription = cx.observe(&session, |_this, _session, cx| cx.notify());
        self.session = session.clone();

        match &self.active_dialog {
            Some(ActiveDialog::Auth(modal)) => {
                modal.update(cx, |m, cx| m.set_session(session, cx));
            }
            Some(ActiveDialog::ModelPicker(modal)) => {
                modal.update(cx, |m, cx| m.set_session(session, cx));
            }
            Some(ActiveDialog::Settings(modal)) => {
                modal.update(cx, |m, cx| m.set_session(session, cx));
            }
            Some(ActiveDialog::Confirm(_)) | None => {}
        }
        cx.notify();
    }

    /// Whether the currently displayed modal allows `Escape` / backdrop-click dismissal.
    pub fn can_dismiss(&self, cx: &App) -> bool {
        let Some(modal) = &self.synced_modal else {
            return false;
        };
        is_modal_dismissible(modal, self.session.read(cx).model.provider_ready)
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.app_state.update(cx, |state, cx| {
            state.close_modal(cx);
        });
        self.sync_active_modal(cx);
        cx.emit(ModalEvent::Close);
        cx.notify();
    }

    fn sync_active_modal(&mut self, cx: &mut Context<Self>) {
        let desired = self.app_state.read(cx).active_modal.clone();
        if desired == self.synced_modal {
            return;
        }
        self.synced_modal.clone_from(&desired);
        self.dialog_subscription = None;

        let Some(modal) = desired else {
            self.active_dialog = None;
            self.needs_initial_focus = false;
            return;
        };

        let app_state = self.app_state.clone();
        let session = self.session.clone();

        match modal {
            ActiveModal::Auth {
                initial_provider,
                required,
            } => {
                let entity = cx.new(|cx| {
                    AuthModal::new(
                        app_state,
                        session,
                        initial_provider.as_deref(),
                        required,
                        cx,
                    )
                });
                let sub =
                    cx.subscribe(
                        &entity,
                        |this, _modal, event: &AuthModalEvent, cx| match event {
                            AuthModalEvent::SendCommand(cmd) => {
                                cx.emit(ModalEvent::SendCommand(cmd.clone()));
                            }
                            AuthModalEvent::Close => this.dismiss(cx),
                        },
                    );
                self.active_dialog = Some(ActiveDialog::Auth(entity));
                self.dialog_subscription = Some(sub);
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
                let entity = cx.new(|cx| SettingsModal::new(app_state, session, cx));
                let sub =
                    cx.subscribe(
                        &entity,
                        |this, _modal, event: &SettingsModalEvent, cx| match event {
                            SettingsModalEvent::SendCommand(cmd) => {
                                cx.emit(ModalEvent::SendCommand(cmd.clone()));
                            }
                            SettingsModalEvent::SetThemePreference(pref) => {
                                cx.emit(ModalEvent::SetThemePreference(*pref));
                            }
                            SettingsModalEvent::OpenAuthModal => {
                                this.sync_active_modal(cx);
                            }
                            SettingsModalEvent::Close => this.dismiss(cx),
                        },
                    );
                self.active_dialog = Some(ActiveDialog::Settings(entity));
                self.dialog_subscription = Some(sub);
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
        match &self.active_dialog {
            Some(ActiveDialog::Auth(modal)) => {
                modal.update(cx, |m, cx| m.focus_primary_input(window, cx));
            }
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
        let mods = event.keystroke.modifiers;
        if event.keystroke.key == "escape"
            && !mods.platform
            && !mods.control
            && !mods.alt
            && !mods.shift
            && self.can_dismiss(cx)
        {
            cx.stop_propagation();
            self.dismiss(cx);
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
            ActiveDialog::Auth(entity) => entity.clone().into_any_element(),
            ActiveDialog::ModelPicker(entity) => entity.clone().into_any_element(),
            ActiveDialog::Settings(entity) => entity.clone().into_any_element(),
            ActiveDialog::Confirm(entity) => entity.clone().into_any_element(),
        };

        chrome::modal_backdrop("modal-host-backdrop", &theme)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_backdrop_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _ev, _window, cx| {
                    if this.can_dismiss(cx) {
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
            )
            .into_any_element()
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
    fn blocking_onboarding_disallows_backdrop_dismiss_until_provider_ready() {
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
    fn modal_host_routes_modals_and_dismisses_on_escape(cx: &mut TestAppContext) {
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
        let (_host, vcx) = cx.add_window_view(|window, cx| {
            let host = ModalHostView::new(app_for_view, session_for_view, cx);
            let entity = cx.entity();
            cx.subscribe(&entity, move |_this, _emitter, ev: &ModalEvent, _cx| {
                events_clone.borrow_mut().push(ev.clone());
            })
            .detach();
            window.activate_window();
            host
        });

        // Open ModelPicker -> Escape dismisses cleanly and emits ModalEvent::Close
        app_state.update(vcx, |state, cx| {
            state.open_modal(ActiveModal::ModelPicker, cx);
        });
        vcx.run_until_parked();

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

        // Blocking Auth onboarding ignores Escape while provider_ready == false
        events.borrow_mut().clear();
        session.update(vcx, |s, cx| {
            s.model.provider_ready = false;
            cx.notify();
        });
        app_state.update(vcx, |state, cx| {
            state.open_modal(
                ActiveModal::Auth {
                    initial_provider: Some("anthropic".to_owned()),
                    required: true,
                },
                cx,
            );
        });
        vcx.run_until_parked();

        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();

        app_state.read_with(vcx, |state, _| {
            assert!(matches!(
                state.active_modal,
                Some(ActiveModal::Auth { required: true, .. })
            ));
        });
    }
}
