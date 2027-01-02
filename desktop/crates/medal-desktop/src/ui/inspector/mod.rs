//! Right-hand collapsible three-tab inspector drawer (`Changes`, `Context`, `Timeline`).

pub mod changes_tab;
pub mod context_tab;
pub mod timeline_tab;

use std::fmt;

use gpui::{
    AppContext as _, BoxShadow, Context, Div, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, hsla, point, px,
};

use crate::runtime::protocol::UiCommand;
use crate::state::SessionViewModel;
use crate::state::types::{ConfirmAction, InspectorTab};
use crate::theme::{MedalTheme, metrics};
use crate::ui::inspector::context_tab::TodoProgressSummary;
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, TextEditor, TextEditorEvent, chrome,
};

/// Events emitted by [`InspectorView`] for the root workbench shell to handle or dispatch.
#[derive(Debug, Clone)]
pub enum InspectorEvent {
    /// Forward a [`UiCommand`] to the active session's background bridge actor.
    SendCommand(UiCommand),
    /// Open the confirmation modal for a destructive or file-mutating action.
    RequestConfirm(ConfirmAction),
    /// Notify the shell that the user switched the active inspector drawer tab.
    TabChanged(InspectorTab),
    /// Notify the shell that the user dismissed the inspector drawer via its close button.
    Close,
}

/// Right-hand collapsible three-tab inspector drawer (`Changes`, `Context`, `Timeline`).
pub struct InspectorView {
    session: Entity<SessionViewModel>,
    active_tab: InspectorTab,
    width: f32,
    compact_input: Entity<TextEditor>,
    confirming_forget_restore: bool,
    session_subscription: Subscription,
    _compact_editor_subscription: Subscription,
}

impl fmt::Debug for InspectorView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InspectorView")
            .field("active_tab", &self.active_tab)
            .field("width", &self.width)
            .field("confirming_forget_restore", &self.confirming_forget_restore)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<InspectorEvent> for InspectorView {}

impl InspectorView {
    /// Construct a new [`InspectorView`] bound to `session` and initialized to `active_tab`.
    pub fn new(
        session: Entity<SessionViewModel>,
        active_tab: InspectorTab,
        cx: &mut Context<Self>,
    ) -> Self {
        let compact_input =
            cx.new(|cx| TextEditor::single_line("Optional focus instructions...", cx));

        let session_subscription = cx.observe(&session, |this, session, cx| {
            if !session.read(cx).model.changes.has_pending_restore {
                this.confirming_forget_restore = false;
            }
            cx.notify();
        });

        let compact_editor_subscription =
            cx.subscribe(&compact_input, |this, _editor, event, cx| {
                if matches!(event, TextEditorEvent::Submit) {
                    this.trigger_compact(cx);
                }
            });

        Self {
            session,
            active_tab,
            width: metrics::INSPECTOR_DEFAULT_WIDTH,
            compact_input,
            confirming_forget_restore: false,
            session_subscription,
            _compact_editor_subscription: compact_editor_subscription,
        }
    }

    /// Re-bind this inspector drawer to a different active workspace tab's [`SessionViewModel`].
    pub fn set_session(&mut self, session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        self.confirming_forget_restore = false;
        self.session_subscription = cx.observe(&session, |this, session, cx| {
            if !session.read(cx).model.changes.has_pending_restore {
                this.confirming_forget_restore = false;
            }
            cx.notify();
        });
        self.session = session;
        cx.notify();
    }

    /// Programmatically switch the active inspector drawer tab without re-emitting
    /// [`InspectorEvent::TabChanged`].
    pub fn set_tab(&mut self, tab: InspectorTab, cx: &mut Context<Self>) {
        if self.active_tab != tab {
            self.active_tab = tab;
            self.confirming_forget_restore = false;
            cx.notify();
        }
    }

    /// Currently active inspector tab.
    pub const fn active_tab(&self) -> InspectorTab {
        self.active_tab
    }

    /// Current drawer width in logical pixels.
    pub const fn width(&self) -> f32 {
        self.width
    }

    /// Update the drawer width, clamped to `[INSPECTOR_MIN_WIDTH, INSPECTOR_MAX_WIDTH]`.
    pub fn set_width(&mut self, width: f32, cx: &mut Context<Self>) {
        let clamped = clamp_inspector_width(width);
        if (self.width - clamped).abs() > f32::EPSILON {
            self.width = clamped;
            cx.notify();
        }
    }

    /// Borrow the embedded manual-compaction [`TextEditor`] entity.
    pub const fn compact_editor(&self) -> &Entity<TextEditor> {
        &self.compact_input
    }

    pub(super) fn session(&self) -> &Entity<SessionViewModel> {
        &self.session
    }

    pub(super) const fn is_confirming_forget_restore(&self) -> bool {
        self.confirming_forget_restore
    }

    pub(super) fn set_confirming_forget_restore(
        &mut self,
        confirming: bool,
        cx: &mut Context<Self>,
    ) {
        if self.confirming_forget_restore != confirming {
            self.confirming_forget_restore = confirming;
            cx.notify();
        }
    }

    pub(super) fn trigger_compact(&mut self, cx: &mut Context<Self>) {
        if self.session.read(cx).model.is_busy {
            return;
        }
        let trimmed = self.compact_input.read(cx).text().trim().to_owned();
        let instructions = (!trimmed.is_empty()).then_some(trimmed);
        cx.emit(InspectorEvent::SendCommand(UiCommand::Compact {
            instructions,
        }));
        self.compact_input.update(cx, TextEditor::clear);
        cx.notify();
    }

    fn select_tab_from_ui(&mut self, tab: InspectorTab, cx: &mut Context<Self>) {
        if self.active_tab == tab {
            return;
        }
        self.active_tab = tab;
        self.confirming_forget_restore = false;
        self.session
            .update(cx, |session, cx| session.set_inspector_tab(tab, cx));
        cx.emit(InspectorEvent::TabChanged(tab));
        cx.notify();
    }

    fn render_header(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> Div {
        let (changes_count, todo_summary, rewind_count) = {
            let vm = self.session.read(cx);
            (
                vm.model.changes.rows.len(),
                TodoProgressSummary::from_todos(&vm.model.todos),
                vm.model.rewind_points.len(),
            )
        };

        let changes_badge = (changes_count > 0).then(|| changes_count.to_string());
        let context_badge = todo_summary.badge_label();
        let timeline_badge = (rewind_count > 0).then(|| rewind_count.to_string());

        let context_badge_tone = if todo_summary.is_all_done() {
            BadgeTone::Success
        } else if todo_summary.in_progress > 0 {
            BadgeTone::Accent
        } else {
            BadgeTone::Neutral
        };

        let tabs_track = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(2.0))
            .p(px(2.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_canvas)
            .border_1()
            .border_color(theme.border_subtle)
            .child(self.render_tab_segment(
                "inspector-tab-changes",
                InspectorTab::Changes,
                changes_badge.as_deref(),
                BadgeTone::Accent,
                theme,
                cx,
            ))
            .child(self.render_tab_segment(
                "inspector-tab-context",
                InspectorTab::Context,
                context_badge.as_deref(),
                context_badge_tone,
                theme,
                cx,
            ))
            .child(self.render_tab_segment(
                "inspector-tab-timeline",
                InspectorTab::Timeline,
                timeline_badge.as_deref(),
                BadgeTone::Neutral,
                theme,
                cx,
            ));

        let close_btn =
            chrome::icon_button("inspector-close-btn", "×", ButtonVariant::Ghost, theme).on_click(
                cx.listener(|_this, _ev, _window, cx| {
                    cx.emit(InspectorEvent::Close);
                }),
            );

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
            .child(tabs_track)
            .child(close_btn)
    }

    fn render_tab_segment(
        &self,
        id: &'static str,
        tab: InspectorTab,
        badge_text: Option<&str>,
        badge_tone: BadgeTone,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let active = self.active_tab == tab;
        let bg = if active {
            theme.bg_elevated
        } else {
            theme.bg_canvas.opacity(0.0)
        };
        let border = if active {
            theme.border
        } else {
            theme.bg_canvas.opacity(0.0)
        };
        let text_color = if active {
            theme.text_primary
        } else {
            theme.text_secondary
        };
        let hover_bg = if active {
            theme.bg_elevated
        } else {
            theme.bg_surface_hover
        };
        let hover_text = theme.text_primary;
        let active_bg = theme.bg_surface_active;

        let mut segment = div()
            .id(id)
            .flex_1()
            .min_w_0()
            .h(px(26.0))
            .px(px(6.0))
            .flex()
            .items_center()
            .justify_center()
            .gap(px(4.0))
            .rounded(MedalTheme::radius_sm())
            .bg(bg)
            .border_1()
            .border_color(border)
            .text_color(text_color)
            .text_size(MedalTheme::text_xs())
            .font_weight(if active {
                FontWeight::SEMIBOLD
            } else {
                FontWeight::MEDIUM
            })
            .whitespace_nowrap()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).text_color(hover_text))
            .active(move |s| s.bg(active_bg))
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                this.select_tab_from_ui(tab, cx);
            }))
            .child(tab.label());

        if active {
            segment = segment.shadow(vec![BoxShadow {
                color: if theme.is_dark {
                    hsla(0.0, 0.0, 0.0, 0.24)
                } else {
                    hsla(0.0, 0.0, 0.0, 0.07)
                },
                offset: point(px(0.0), px(1.0)),
                blur_radius: px(2.0),
                spread_radius: px(0.0),
            }]);
        }

        if let Some(count) = badge_text {
            let effective_tone = if active {
                badge_tone
            } else {
                BadgeTone::Neutral
            };
            segment = segment.child(render_compact_tab_badge(count, effective_tone, theme));
        }

        segment
    }
}

impl Render for InspectorView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
        let header = self.render_header(&theme, cx);
        let body = match self.active_tab {
            InspectorTab::Changes => changes_tab::render_changes_tab(self, &theme, cx),
            InspectorTab::Git | InspectorTab::Terminal => div()
                .id("inspector-tab-placeholder")
                .flex_1()
                .into_any_element(),
            InspectorTab::Context => context_tab::render_context_tab(self, &theme, cx),
            InspectorTab::Timeline => timeline_tab::render_timeline_tab(self, &theme, cx),
        };

        div()
            .id("inspector-drawer")
            .flex()
            .flex_col()
            .flex_shrink_0()
            .w(px(self.width))
            .min_w(px(metrics::INSPECTOR_MIN_WIDTH))
            .max_w(px(metrics::INSPECTOR_MAX_WIDTH))
            .h_full()
            .bg(theme.bg_sidebar)
            .border_l_1()
            .border_color(theme.border)
            .text_color(theme.text_primary)
            .font_family(MedalTheme::ui_font())
            .overflow_hidden()
            .child(header)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(body),
            )
    }
}

/// Render a visually muted, non-interactive disabled button matching [`chrome::button`] sizing.
pub(super) fn disabled_button(
    label: impl Into<SharedString>,
    size: ButtonSize,
    theme: &MedalTheme,
) -> Div {
    let (height, pad_x, text_size, radius) = match size {
        ButtonSize::Sm => (
            px(24.0),
            px(8.0),
            MedalTheme::text_xs(),
            MedalTheme::radius_sm(),
        ),
        ButtonSize::Md => (
            px(30.0),
            MedalTheme::space_3(),
            MedalTheme::text_sm(),
            MedalTheme::radius_md(),
        ),
        ButtonSize::Lg => (
            px(36.0),
            MedalTheme::space_4(),
            MedalTheme::text_md(),
            MedalTheme::radius_md(),
        ),
    };

    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .h(height)
        .px(pad_x)
        .rounded(radius)
        .bg(theme.bg_elevated.opacity(0.55))
        .border_1()
        .border_color(theme.border_subtle)
        .text_color(theme.text_muted)
        .text_size(text_size)
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .opacity(0.6)
        .child(label.into())
}

fn render_compact_tab_badge(text: &str, tone: BadgeTone, theme: &MedalTheme) -> Div {
    let (bg, fg) = match tone {
        BadgeTone::Accent => (theme.accent_subtle, theme.accent),
        BadgeTone::Success => (theme.success_subtle, theme.success),
        BadgeTone::Warning => (theme.warning_subtle, theme.warning),
        BadgeTone::Danger => (theme.danger_subtle, theme.danger),
        BadgeTone::Info => (theme.info_subtle, theme.info),
        BadgeTone::Neutral => (theme.bg_surface_active, theme.text_muted),
    };
    div()
        .flex_shrink_0()
        .px(px(5.0))
        .py(px(1.0))
        .rounded_full()
        .bg(bg)
        .text_color(fg)
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .child(SharedString::from(text.to_owned()))
}

/// Clamp an inspector drawer width into the allowed layout bounds.
pub fn clamp_inspector_width(width: f32) -> f32 {
    if !width.is_finite() {
        return metrics::INSPECTOR_DEFAULT_WIDTH;
    }
    width.clamp(metrics::INSPECTOR_MIN_WIDTH, metrics::INSPECTOR_MAX_WIDTH)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::path::PathBuf;
    use std::rc::Rc;

    use gpui::TestAppContext;

    use super::*;
    use crate::state::types::TabId;

    #[test]
    fn clamp_inspector_width_bounds_and_handles_non_finite() {
        assert!((clamp_inspector_width(360.0) - 360.0).abs() < f32::EPSILON);
        assert!((clamp_inspector_width(100.0) - metrics::INSPECTOR_MIN_WIDTH).abs() < f32::EPSILON);
        assert!((clamp_inspector_width(900.0) - metrics::INSPECTOR_MAX_WIDTH).abs() < f32::EPSILON);
        assert!(
            (clamp_inspector_width(f32::NAN) - metrics::INSPECTOR_DEFAULT_WIDTH).abs()
                < f32::EPSILON
        );
    }

    #[gpui::test]
    fn inspector_view_lifecycle_tab_switch_and_compaction_events(cx: &mut TestAppContext) {
        let session_a =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/a"), cx));
        let session_b =
            cx.update(|cx| SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/b"), cx));

        let inspector =
            cx.new(|cx| InspectorView::new(session_a.clone(), InspectorTab::Changes, cx));
        let emitted: Rc<RefCell<Vec<InspectorEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let emitted_clone = Rc::clone(&emitted);

        let _sub = cx.update(|cx| {
            cx.subscribe(&inspector, move |_entity, event: &InspectorEvent, _cx| {
                emitted_clone.borrow_mut().push(event.clone());
            })
        });

        cx.update(|cx| {
            assert_eq!(inspector.read(cx).active_tab(), InspectorTab::Changes);
            assert!(
                (inspector.read(cx).width() - metrics::INSPECTOR_DEFAULT_WIDTH).abs()
                    < f32::EPSILON
            );

            inspector.update(cx, |view, cx| {
                view.set_tab(InspectorTab::Context, cx);
                view.set_width(370.0, cx);
            });
            assert_eq!(inspector.read(cx).active_tab(), InspectorTab::Context);
            assert!((inspector.read(cx).width() - 370.0).abs() < f32::EPSILON);

            // Enter compaction focus text and trigger compact while idle.
            let editor = inspector.read(cx).compact_editor().clone();
            editor.update(cx, |ed, cx| ed.set_text("  preserve API types  ", cx));
            inspector.update(cx, InspectorView::trigger_compact);
            assert_eq!(editor.read(cx).text(), "");
        });

        {
            let events = emitted.borrow();
            assert_eq!(events.len(), 1);
            assert!(matches!(
                &events[0],
                InspectorEvent::SendCommand(UiCommand::Compact {
                    instructions: Some(text),
                }) if text == "preserve API types"
            ));
        }

        // While busy, trigger_compact must be a no-op and preserve input text.
        cx.update(|cx| {
            session_b.update(cx, |vm, cx| {
                vm.model.is_busy = true;
                cx.notify();
            });
            inspector.update(cx, |view, cx| view.set_session(session_b.clone(), cx));
            let editor = inspector.read(cx).compact_editor().clone();
            editor.update(cx, |ed, cx| ed.set_text("wait until idle", cx));
            inspector.update(cx, InspectorView::trigger_compact);
            assert_eq!(editor.read(cx).text(), "wait until idle");
        });

        assert_eq!(emitted.borrow().len(), 1);
    }
}
