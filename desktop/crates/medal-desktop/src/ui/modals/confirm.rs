//! Confirmation dialog for destructive and security-sensitive actions.

use std::fmt;
use std::path::PathBuf;

use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, FontWeight, InteractiveElement as _,
    IntoElement, KeyDownEvent, ParentElement as _, Render, StatefulInteractiveElement as _,
    Styled as _, Window, div, px, relative,
};
use medal_protocol::{PolicyMode, SessionId};

use crate::runtime::protocol::UiCommand;
use crate::state::types::ConfirmAction;
use crate::theme::{MedalTheme, metrics};
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::{BadgeTone, ButtonSize, ButtonVariant, chrome};

/// Visual severity tone rendered by [`ConfirmModal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfirmTone {
    /// Caution / reversible workspace impact (neutral accent).
    Warning,
    /// Destructive or security-weakening action (coral danger accent).
    Danger,
}

impl ConfirmTone {
    /// Map this confirmation tone to a semantic [`BadgeTone`].
    pub const fn badge_tone(self) -> BadgeTone {
        match self {
            Self::Warning => BadgeTone::Warning,
            Self::Danger => BadgeTone::Danger,
        }
    }

    /// Map this confirmation tone to the primary confirmation button [`ButtonVariant`].
    pub const fn confirm_button_variant(self) -> ButtonVariant {
        match self {
            Self::Warning => ButtonVariant::Primary,
            Self::Danger => ButtonVariant::Danger,
        }
    }
}

/// Pure presentation copy derived from a [`ConfirmAction`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmCopy {
    /// Primary modal heading.
    pub title: String,
    /// Concise semantic risk badge label.
    pub badge_label: &'static str,
    /// Impact summary explaining what will happen if confirmed.
    pub description: String,
    /// Optional highlighted target detail (path, session title, turn preview, or provider ID).
    pub detail: Option<String>,
    /// Explicit label for the confirmation CTA button.
    pub confirm_label: String,
    /// Visual tone (`Warning` or `Danger`).
    pub tone: ConfirmTone,
    /// Semantic Lucide icon paired with the dialog heading.
    pub icon: IconName,
}

/// Events emitted by [`ConfirmModal`] toward [`super::ModalHostView`].
#[derive(Debug, Clone)]
pub enum ConfirmModalEvent {
    /// Dispatch a confirmed [`UiCommand`] to the active tab's `SessionBridge`.
    SendCommand(UiCommand),
    /// Confirmed permanent deletion of a persisted session.
    DeleteSession(SessionId),
    /// Confirmed permanent deletion of a workspace file or folder.
    DeleteWorkspacePath(PathBuf),
    /// User cancelled or dismissed the confirmation sheet.
    Cancel,
}

/// Derive concise title, impact summary, CTA copy, and tone for any [`ConfirmAction`].
#[allow(clippy::too_many_lines)]
pub fn confirm_copy_for_action(action: &ConfirmAction) -> ConfirmCopy {
    match action {
        ConfirmAction::EnableYoloMode => ConfirmCopy {
            title: "Enable YOLO Mode?".to_owned(),
            badge_label: "Security",
            description: "Bypasses tool approvals and disables the OS sandbox for this session. \
                          Hard-deny rules stay active."
                .to_owned(),
            detail: Some("Policy mode -> Yolo".to_owned()),
            confirm_label: "Enable YOLO".to_owned(),
            tone: ConfirmTone::Danger,
            icon: IconName::ShieldAlert,
        },
        ConfirmAction::DeleteSession { session_id, title } => {
            let short_id: String = session_id.to_string().chars().take(8).collect();
            let clean_title = title.trim();
            let detail = if clean_title.is_empty() {
                format!("Session {short_id}")
            } else {
                format!("{clean_title} ({short_id})")
            };
            ConfirmCopy {
                title: "Delete Session?".to_owned(),
                badge_label: "Destructive",
                description: "Permanently deletes this session and its branch history from disk."
                    .to_owned(),
                detail: Some(detail),
                confirm_label: "Delete Session".to_owned(),
                tone: ConfirmTone::Danger,
                icon: IconName::Trash2,
            }
        }
        ConfirmAction::RestoreSingleFile {
            from_turn, path, ..
        } => ConfirmCopy {
            title: "Restore File?".to_owned(),
            badge_label: "Restore",
            description: format!(
                "Reverts tracked edits since turn {from_turn}. Newer changes to this file will be overwritten."
            ),
            detail: Some(path.clone()),
            confirm_label: "Restore File".to_owned(),
            tone: ConfirmTone::Warning,
            icon: IconName::RotateCcw,
        },
        ConfirmAction::RestoreAllFiles {
            from_turn,
            file_count,
        } => {
            let plural = if *file_count == 1 { "" } else { "s" };
            ConfirmCopy {
                title: format!("Restore All {file_count} Changed File{plural}?"),
                badge_label: "Restore",
                description: format!(
                    "Reverts all {file_count} tracked file{plural} edited since turn {from_turn} to pre-edit snapshots."
                ),
                detail: Some(format!(
                    "{file_count} tracked file{plural} from turn {from_turn}"
                )),
                confirm_label: "Restore All".to_owned(),
                tone: ConfirmTone::Danger,
                icon: IconName::AlertTriangle,
            }
        }
        ConfirmAction::RewindWithRestore { point } => {
            let preview = point.preview.trim();
            let detail = if preview.is_empty() {
                format!("Turn {}", point.turn_index)
            } else {
                format!("Turn {}: {preview}", point.turn_index)
            };
            ConfirmCopy {
                title: format!("Rewind to Turn {} & Restore Files?", point.turn_index),
                badge_label: "Rewind",
                description:
                    "Branches before this turn and restores tracked files edited from this turn onward."
                        .to_owned(),
                detail: Some(detail),
                confirm_label: "Rewind & Restore".to_owned(),
                tone: ConfirmTone::Warning,
                icon: IconName::History,
            }
        }
        ConfirmAction::RemoveProviderAuth { provider_id } => ConfirmCopy {
            title: format!("Remove '{provider_id}' Credentials?"),
            badge_label: "Credentials",
            description: "Deletes saved credentials for this provider from ~/.medal/auth.json."
                .to_owned(),
            detail: Some(provider_id.clone()),
            confirm_label: "Remove".to_owned(),
            tone: ConfirmTone::Danger,
            icon: IconName::Key,
        },
        ConfirmAction::DeleteWorkspacePath {
            relative_path,
            is_dir,
            ..
        } => {
            if *is_dir {
                ConfirmCopy {
                    title: "Delete Folder?".to_owned(),
                    badge_label: "Destructive",
                    description: "Permanently deletes this folder and all of its contents from disk. This action cannot be undone."
                        .to_owned(),
                    detail: Some(relative_path.clone()),
                    confirm_label: "Delete Folder".to_owned(),
                    tone: ConfirmTone::Danger,
                    icon: IconName::Trash2,
                }
            } else {
                ConfirmCopy {
                    title: "Delete File?".to_owned(),
                    badge_label: "Destructive",
                    description:
                        "Permanently deletes this file from disk. This action cannot be undone."
                            .to_owned(),
                    detail: Some(relative_path.clone()),
                    confirm_label: "Delete File".to_owned(),
                    tone: ConfirmTone::Danger,
                    icon: IconName::Trash2,
                }
            }
        }
    }
}

/// Convert a confirmed [`ConfirmAction`] into the corresponding [`ConfirmModalEvent`].
pub fn confirm_event_for_action(action: &ConfirmAction) -> ConfirmModalEvent {
    match action {
        ConfirmAction::EnableYoloMode => ConfirmModalEvent::SendCommand(UiCommand::SetPolicyMode {
            mode: PolicyMode::Yolo,
        }),
        ConfirmAction::DeleteSession { session_id, .. } => {
            ConfirmModalEvent::DeleteSession(*session_id)
        }
        ConfirmAction::RestoreSingleFile {
            from_turn,
            index,
            path,
        } => ConfirmModalEvent::SendCommand(UiCommand::RestoreChange {
            from_turn: *from_turn,
            index: Some(*index),
            expected_path: Some(PathBuf::from(path)),
        }),
        ConfirmAction::RestoreAllFiles { from_turn, .. } => {
            ConfirmModalEvent::SendCommand(UiCommand::RestoreChange {
                from_turn: *from_turn,
                index: None,
                expected_path: None,
            })
        }
        ConfirmAction::RewindWithRestore { point } => {
            ConfirmModalEvent::SendCommand(UiCommand::Rewind {
                point: point.clone(),
                restore_files: true,
            })
        }
        ConfirmAction::RemoveProviderAuth { provider_id } => {
            ConfirmModalEvent::SendCommand(UiCommand::RemoveProviderAuth {
                provider_id: provider_id.clone(),
            })
        }
        ConfirmAction::DeleteWorkspacePath { path, .. } => {
            ConfirmModalEvent::DeleteWorkspacePath(path.clone())
        }
    }
}

/// Confirmation modal GPUI view rendering any [`ConfirmAction`] with default-safe `Cancel`.
pub struct ConfirmModal {
    action: ConfirmAction,
    focus_handle: FocusHandle,
}

impl fmt::Debug for ConfirmModal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConfirmModal")
            .field("action", &self.action)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<ConfirmModalEvent> for ConfirmModal {}

impl Focusable for ConfirmModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ConfirmModal {
    /// Create a new [`ConfirmModal`] for the given [`ConfirmAction`].
    pub fn new(action: ConfirmAction, cx: &mut Context<Self>) -> Self {
        Self {
            action,
            focus_handle: cx.focus_handle(),
        }
    }

    /// Borrow the underlying [`ConfirmAction`].
    pub const fn action(&self) -> &ConfirmAction {
        &self.action
    }

    /// Focus this modal so `Escape` dismissal is active immediately.
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn cancel(cx: &mut Context<Self>) {
        cx.emit(ConfirmModalEvent::Cancel);
    }

    fn confirm(&mut self, cx: &mut Context<Self>) {
        cx.emit(confirm_event_for_action(&self.action));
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
            Self::cancel(cx);
        }
    }

    fn render_footer(
        confirm_label: String,
        confirm_variant: ButtonVariant,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        div()
            .flex()
            .items_center()
            .justify_end()
            .gap(MedalTheme::space_2())
            .px(px(metrics::SPACE_5))
            .py(MedalTheme::space_3())
            .bg(theme.bg_sidebar)
            .child(
                chrome::button(
                    "confirm-cancel-btn",
                    "Cancel",
                    ButtonVariant::Secondary,
                    ButtonSize::Md,
                    theme,
                )
                .on_click(cx.listener(|_this, _ev, _window, cx| Self::cancel(cx))),
            )
            .child(
                chrome::button(
                    "confirm-accept-btn",
                    confirm_label,
                    confirm_variant,
                    ButtonSize::Md,
                    theme,
                )
                .on_click(cx.listener(|this, _ev, _window, cx| this.confirm(cx))),
            )
    }
}

impl Render for ConfirmModal {
    #[allow(clippy::too_many_lines)]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
        let copy = confirm_copy_for_action(&self.action);
        let accent_border = match copy.tone {
            ConfirmTone::Warning => theme.warning.opacity(0.45),
            ConfirmTone::Danger => theme.danger.opacity(0.50),
        };
        let detail_bg = match copy.tone {
            ConfirmTone::Warning => theme.warning_subtle,
            ConfirmTone::Danger => theme.danger_subtle,
        };
        let detail_text = match copy.tone {
            ConfirmTone::Warning => theme.warning,
            ConfirmTone::Danger => theme.danger,
        };

        let mut body = div()
            .flex()
            .flex_col()
            .gap(MedalTheme::space_3())
            .px(px(metrics::SPACE_5))
            .py(MedalTheme::space_4())
            .child(
                div()
                    .text_size(MedalTheme::text_md())
                    .text_color(theme.text_secondary)
                    .child(copy.description),
            );

        if let Some(detail) = copy.detail {
            body = body.child(
                div()
                    .w_full()
                    .px(MedalTheme::space_3())
                    .py(MedalTheme::space_2())
                    .rounded(MedalTheme::radius_md())
                    .bg(detail_bg)
                    .border_1()
                    .border_color(accent_border)
                    .font_family(MedalTheme::mono_font())
                    .text_size(MedalTheme::text_sm())
                    .text_color(detail_text)
                    .child(detail),
            );
        }

        let icon_badge = div()
            .size(px(28.0))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .rounded(MedalTheme::radius_md())
            .bg(detail_bg)
            .border_1()
            .border_color(accent_border)
            .child(icons::icon_sm(copy.icon, detail_text));

        chrome::card_shell(&theme)
            .id("confirm-modal-sheet")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|_this, event, window, cx| {
                Self::on_key_down(event, window, cx);
            }))
            .w(px(440.0))
            .max_w(relative(0.92))
            .rounded(MedalTheme::radius_xl())
            .border_color(accent_border)
            .overflow_hidden()
            .font_family(MedalTheme::ui_font())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(MedalTheme::space_2())
                    .px(px(metrics::SPACE_5))
                    .py(MedalTheme::space_4())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_2())
                            .min_w_0()
                            .child(icon_badge)
                            .child(
                                div().flex().flex_col().gap(px(2.0)).min_w_0().child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(MedalTheme::space_2())
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_size(MedalTheme::text_lg())
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.text_primary)
                                                .truncate()
                                                .child(copy.title),
                                        )
                                        .child(chrome::badge(
                                            copy.badge_label,
                                            copy.tone.badge_tone(),
                                            &theme,
                                        )),
                                ),
                            ),
                    )
                    .child(
                        chrome::svg_icon_button(
                            "confirm-close-btn",
                            IconName::X,
                            ButtonVariant::Ghost,
                            &theme,
                        )
                        .on_click(cx.listener(|_this, _ev, _window, cx| Self::cancel(cx))),
                    ),
            )
            .child(chrome::divider(&theme))
            .child(body)
            .child(chrome::divider(&theme))
            .child(Self::render_footer(
                copy.confirm_label,
                copy.tone.confirm_button_variant(),
                &theme,
                cx,
            ))
    }
}

#[cfg(test)]
mod tests {
    use medal_core::RewindPoint;
    use medal_protocol::EntryId;

    use super::*;

    #[test]
    #[allow(clippy::too_many_lines)]
    fn confirm_copy_and_events_cover_every_confirm_action_variant() {
        let yolo = confirm_copy_for_action(&ConfirmAction::EnableYoloMode);
        assert_eq!(yolo.tone, ConfirmTone::Danger);
        assert_eq!(yolo.tone.badge_tone(), BadgeTone::Danger);
        assert_eq!(yolo.tone.confirm_button_variant(), ButtonVariant::Danger);
        assert!(yolo.description.contains("sandbox"));
        assert!(matches!(
            confirm_event_for_action(&ConfirmAction::EnableYoloMode),
            ConfirmModalEvent::SendCommand(UiCommand::SetPolicyMode {
                mode: PolicyMode::Yolo
            })
        ));

        let sid = SessionId::new();
        let delete_action = ConfirmAction::DeleteSession {
            session_id: sid,
            title: "Refactor auth".to_owned(),
        };
        let delete_copy = confirm_copy_for_action(&delete_action);
        assert_eq!(delete_copy.tone, ConfirmTone::Danger);
        assert!(
            delete_copy
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("Refactor auth"))
        );
        assert!(matches!(
            confirm_event_for_action(&delete_action),
            ConfirmModalEvent::DeleteSession(id) if id == sid
        ));

        let restore_one = ConfirmAction::RestoreSingleFile {
            from_turn: 3,
            index: 2,
            path: "src/main.rs".to_owned(),
        };
        let restore_one_copy = confirm_copy_for_action(&restore_one);
        assert_eq!(restore_one_copy.tone, ConfirmTone::Warning);
        assert_eq!(
            restore_one_copy.tone.confirm_button_variant(),
            ButtonVariant::Primary
        );
        assert_eq!(restore_one_copy.detail.as_deref(), Some("src/main.rs"));
        assert!(matches!(
            confirm_event_for_action(&restore_one),
            ConfirmModalEvent::SendCommand(UiCommand::RestoreChange {
                from_turn: 3,
                index: Some(2),
                expected_path: Some(_),
            })
        ));

        let restore_all = ConfirmAction::RestoreAllFiles {
            from_turn: 1,
            file_count: 4,
        };
        let restore_all_copy = confirm_copy_for_action(&restore_all);
        assert_eq!(restore_all_copy.tone, ConfirmTone::Danger);
        assert!(restore_all_copy.title.contains("4 Changed Files"));
        assert!(matches!(
            confirm_event_for_action(&restore_all),
            ConfirmModalEvent::SendCommand(UiCommand::RestoreChange {
                from_turn: 1,
                index: None,
                expected_path: None,
            })
        ));

        let point = RewindPoint {
            turn_index: 5,
            user_entry_id: EntryId::new(),
            parent_entry_id: None,
            preview: "Add retry loop".to_owned(),
            raw_input: "Add retry loop".to_owned(),
            timestamp_ms: 1_700_000_000_000,
        };
        let rewind_action = ConfirmAction::RewindWithRestore { point };
        let rewind_copy = confirm_copy_for_action(&rewind_action);
        assert_eq!(rewind_copy.tone, ConfirmTone::Warning);
        assert!(rewind_copy.title.contains("Turn 5"));
        assert!(matches!(
            confirm_event_for_action(&rewind_action),
            ConfirmModalEvent::SendCommand(UiCommand::Rewind {
                restore_files: true,
                ..
            })
        ));

        let remove_auth = ConfirmAction::RemoveProviderAuth {
            provider_id: "anthropic".to_owned(),
        };
        let remove_copy = confirm_copy_for_action(&remove_auth);
        assert_eq!(remove_copy.tone, ConfirmTone::Danger);
        assert!(remove_copy.title.contains("anthropic"));
        assert!(matches!(
            confirm_event_for_action(&remove_auth),
            ConfirmModalEvent::SendCommand(UiCommand::RemoveProviderAuth { provider_id })
                if provider_id == "anthropic"
        ));

        let delete_file = ConfirmAction::DeleteWorkspacePath {
            path: PathBuf::from("/work/src/old.rs"),
            relative_path: "src/old.rs".to_owned(),
            is_dir: false,
        };
        let delete_file_copy = confirm_copy_for_action(&delete_file);
        assert_eq!(delete_file_copy.tone, ConfirmTone::Danger);
        assert_eq!(delete_file_copy.title, "Delete File?");
        assert_eq!(delete_file_copy.detail.as_deref(), Some("src/old.rs"));
        assert!(matches!(
            confirm_event_for_action(&delete_file),
            ConfirmModalEvent::DeleteWorkspacePath(p) if p.as_path() == std::path::Path::new("/work/src/old.rs")
        ));

        let delete_dir = ConfirmAction::DeleteWorkspacePath {
            path: PathBuf::from("/work/old_dir"),
            relative_path: "old_dir".to_owned(),
            is_dir: true,
        };
        let delete_dir_copy = confirm_copy_for_action(&delete_dir);
        assert_eq!(delete_dir_copy.title, "Delete Folder?");
        assert_eq!(delete_dir_copy.confirm_label, "Delete Folder");
    }

    #[gpui::test]
    fn confirm_modal_escape_cancels_safely_and_enter_does_not_confirm(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        let events: Rc<RefCell<Vec<ConfirmModalEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = Rc::clone(&events);

        cx.update(|cx| cx.set_global(MedalTheme::dark()));
        let (_modal, vcx) = cx.add_window_view(|window, cx| {
            let modal = ConfirmModal::new(ConfirmAction::EnableYoloMode, cx);
            let entity = cx.entity();
            cx.subscribe(
                &entity,
                move |_this, _emitter, ev: &ConfirmModalEvent, _cx| {
                    events_clone.borrow_mut().push(ev.clone());
                },
            )
            .detach();
            window.activate_window();
            modal.focus(window, cx);
            modal
        });
        vcx.run_until_parked();

        // Enter must NOT accidentally trigger YOLO mode.
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert!(events.borrow().is_empty());

        // Escape cancels cleanly without rendering any shortcut hint.
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(matches!(
            events.borrow().as_slice(),
            [ConfirmModalEvent::Cancel]
        ));
    }
}
