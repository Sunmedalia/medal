//! Docked `ask_user` interactive clarification card rendered above the composer.

use std::collections::BTreeSet;
use std::fmt;

use gpui::{
    App, AppContext as _, BoxShadow, Context, ElementId, Entity, EventEmitter, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, ScrollHandle, SharedString,
    Stateful, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, hsla, point,
    px,
};
use medal_protocol::{ToolCallId, UserQuestionOption, UserQuestionRequest, UserQuestionResponse};

use crate::state::SessionViewModel;
use crate::theme::{MedalTheme, metrics};
use crate::ui::approval_card::escape_untrusted_text;
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::scrollbar::{
    SCROLLBAR_TRACK_THICKNESS, ScrollbarAxis, ScrollbarState, render_scrollbar,
};
use crate::ui::primitives::{BadgeTone, ButtonVariant, TextEditor, TextEditorEvent, chrome};

/// Events emitted by [`QuestionCardView`] when the operator submits or skips a question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionCardEvent {
    /// Operator submitted an answer or cancelled the pending `ask_user` prompt.
    Respond {
        /// Target tool call identifier.
        call_id: ToolCallId,
        /// Structured response dispatched via [`crate::runtime::protocol::UiCommand::AnswerQuestion`].
        response: UserQuestionResponse,
    },
}

/// Pure selection model for [`QuestionCardView`] supporting single-select radio, multi-select
/// checkboxes, and freeform custom answers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuestionSelectionState {
    /// Selected preset option indices in ascending option order.
    pub selected_indices: BTreeSet<usize>,
}

impl QuestionSelectionState {
    /// Toggle or select option `index` according to `multi_select` semantics.
    pub fn toggle_option(&mut self, index: usize, option_count: usize, multi_select: bool) {
        if index >= option_count {
            return;
        }
        if multi_select {
            if !self.selected_indices.remove(&index) {
                self.selected_indices.insert(index);
            }
        } else if self.selected_indices.contains(&index) && self.selected_indices.len() == 1 {
            self.selected_indices.clear();
        } else {
            self.selected_indices.clear();
            self.selected_indices.insert(index);
        }
    }

    /// Clear all selected options.
    pub fn clear(&mut self) {
        self.selected_indices.clear();
    }

    /// Whether option `index` is currently selected.
    pub fn is_selected(&self, index: usize) -> bool {
        self.selected_indices.contains(&index)
    }

    /// Number of currently selected preset options.
    pub fn selected_count(&self) -> usize {
        self.selected_indices.len()
    }

    /// Whether the operator has provided a valid non-empty answer for `request`.
    pub fn can_submit(&self, request: &UserQuestionRequest, freeform_text: &str) -> bool {
        let has_preset = self
            .selected_indices
            .iter()
            .any(|&idx| idx < request.options.len());
        let has_freeform = request.allow_freeform && !freeform_text.trim().is_empty();
        has_preset || has_freeform
    }

    /// Construct the [`UserQuestionResponse`] for the current selection and freeform input.
    pub fn build_response(
        &self,
        request: &UserQuestionRequest,
        freeform_text: &str,
    ) -> UserQuestionResponse {
        let mut selected_options = Vec::new();
        for &idx in &self.selected_indices {
            if let Some(opt) = request.options.get(idx) {
                selected_options.push(opt.label.clone());
                if !request.multi_select {
                    break;
                }
            }
        }

        let freeform_text = if request.allow_freeform {
            let trimmed = freeform_text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        } else {
            None
        };

        UserQuestionResponse {
            selected_options,
            freeform_text,
            cancelled: false,
        }
    }

    /// Construct a cancelled/skipped [`UserQuestionResponse`].
    pub const fn build_cancelled_response() -> UserQuestionResponse {
        UserQuestionResponse {
            selected_options: Vec::new(),
            freeform_text: None,
            cancelled: true,
        }
    }
}

/// Docked GPUI entity rendering the active [`crate::state::types::PendingQuestionView`] from
/// [`SessionViewModel`].
pub struct QuestionCardView {
    session: Entity<SessionViewModel>,
    session_subscription: Subscription,
    freeform_editor: Entity<TextEditor>,
    _freeform_subscription: Subscription,
    selection: QuestionSelectionState,
    active_call_id: Option<ToolCallId>,
    last_question_rev: u64,
    body_scroll_handle: ScrollHandle,
    body_scrollbar: ScrollbarState,
}

impl fmt::Debug for QuestionCardView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuestionCardView")
            .field("selection", &self.selection)
            .field("active_call_id", &self.active_call_id)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<QuestionCardEvent> for QuestionCardView {}

impl QuestionCardView {
    /// Construct a [`QuestionCardView`] observing `session`.
    pub fn new(session: Entity<SessionViewModel>, cx: &mut Context<Self>) -> Self {
        let freeform_editor = cx.new(|cx| TextEditor::single_line("Type a custom answer...", cx));

        let freeform_subscription = cx.subscribe(
            &freeform_editor,
            |this, _editor, event: &TextEditorEvent, cx| match event {
                TextEditorEvent::Submit => this.submit_answer(cx),
                TextEditorEvent::Change(_) => cx.notify(),
                _ => {}
            },
        );

        let (active_call_id, last_question_rev) = {
            let vm = session.read(cx);
            (
                vm.model
                    .pending_question
                    .as_ref()
                    .map(|q| q.call_id.clone()),
                vm.revisions().question,
            )
        };
        let session_subscription = Self::observe_session(&session, cx);

        let view = Self {
            session,
            session_subscription,
            freeform_editor,
            _freeform_subscription: freeform_subscription,
            selection: QuestionSelectionState::default(),
            active_call_id,
            last_question_rev,
            body_scroll_handle: ScrollHandle::new(),
            body_scrollbar: ScrollbarState::new(),
        };
        if view.active_call_id.is_some() {
            view.sync_freeform_placeholder(cx);
        }
        view
    }

    fn reset_body_scroll(&self) {
        self.body_scroll_handle.set_offset(point(px(0.0), px(0.0)));
        self.body_scrollbar.reset();
    }

    /// Rebind this question card to a different active tab's [`SessionViewModel`].
    pub fn set_session(&mut self, session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        self.session = session;
        self.last_question_rev = self.session.read(cx).revisions().question;
        self.reset_body_scroll();
        self.session_subscription = Self::observe_session(&self.session, cx);
        self.sync_active_question(cx);
        cx.notify();
    }

    /// Whether the observed session currently has a pending `ask_user` question to display.
    pub fn has_pending(&self, cx: &App) -> bool {
        self.session.read(cx).model.pending_question.is_some()
    }

    fn observe_session(session: &Entity<SessionViewModel>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(session, |this, session, cx| {
            let (rev, has_call_change) = {
                let vm = session.read(cx);
                let next_id = vm.model.pending_question.as_ref().map(|q| &q.call_id);
                (
                    vm.revisions().question,
                    this.active_call_id.as_ref() != next_id,
                )
            };
            if rev == this.last_question_rev && !has_call_change {
                return;
            }
            this.last_question_rev = rev;
            this.sync_active_question(cx);
            cx.notify();
        })
    }

    fn sync_active_question(&mut self, cx: &mut Context<Self>) {
        let next_call_id = self
            .session
            .read(cx)
            .model
            .pending_question
            .as_ref()
            .map(|q| q.call_id.clone());

        if self.active_call_id != next_call_id {
            self.active_call_id = next_call_id;
            self.selection.clear();
            self.reset_body_scroll();
            self.freeform_editor.update(cx, TextEditor::clear);
            if self.active_call_id.is_some() {
                self.sync_freeform_placeholder(cx);
            }
        }
    }

    fn sync_freeform_placeholder(&self, cx: &mut Context<Self>) {
        let placeholder = self
            .session
            .read(cx)
            .model
            .pending_question
            .as_ref()
            .map_or("Type a custom answer...", |q| {
                if q.request.options.is_empty() {
                    "Type your answer..."
                } else if q.request.multi_select {
                    "Optional custom answer or notes..."
                } else {
                    "Or type a custom answer..."
                }
            });
        self.freeform_editor
            .update(cx, |ed, cx| ed.set_placeholder(placeholder, cx));
    }

    fn submit_answer(&mut self, cx: &mut Context<Self>) {
        let Some(pending) = self.session.read(cx).model.pending_question.clone() else {
            return;
        };
        let freeform = self.freeform_editor.read(cx).text().to_owned();
        if !self.selection.can_submit(&pending.request, &freeform) {
            return;
        }
        let response = self.selection.build_response(&pending.request, &freeform);
        self.finish_question(pending.call_id, response, cx);
    }

    fn cancel_question(&mut self, cx: &mut Context<Self>) {
        let Some(call_id) = self
            .session
            .read(cx)
            .model
            .pending_question
            .as_ref()
            .map(|q| q.call_id.clone())
        else {
            return;
        };
        self.finish_question(
            call_id,
            QuestionSelectionState::build_cancelled_response(),
            cx,
        );
    }

    /// Whether the inline freeform answer editor currently has active IME preedit text.
    pub fn is_composing(&self, cx: &App) -> bool {
        self.freeform_editor.read(cx).is_composing()
    }

    /// Whether the freeform answer editor currently holds window focus.
    pub fn has_focused_editor(&self, window: &Window, cx: &App) -> bool {
        self.freeform_editor.read(cx).is_focused(window)
    }

    fn finish_question(
        &mut self,
        call_id: ToolCallId,
        response: UserQuestionResponse,
        cx: &mut Context<Self>,
    ) {
        let clear_id = call_id.clone();
        let cleared = self.session.update(cx, |session, cx| {
            session.clear_pending_question(Some(&clear_id), cx)
        });
        if !cleared {
            return;
        }
        self.selection.clear();
        self.freeform_editor.update(cx, TextEditor::clear);
        cx.emit(QuestionCardEvent::Respond { call_id, response });
        cx.notify();
    }

    fn render_option_row(
        &self,
        index: usize,
        option: &UserQuestionOption,
        request: &UserQuestionRequest,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let option_count = request.options.len();
        let multi_select = request.multi_select;
        let selected = self.selection.is_selected(index);
        let row_bg = if selected {
            theme.accent_subtle
        } else {
            theme.bg_input
        };
        let row_border = if selected {
            theme.accent_border
        } else {
            theme.border_subtle
        };
        let hover_bg = if selected {
            theme.accent_subtle
        } else {
            theme.bg_surface_hover
        };
        let hover_border = if selected { theme.accent } else { theme.border };

        let indicator = if multi_select {
            render_checkbox_indicator(selected, theme)
        } else {
            render_radio_indicator(selected, theme)
        };

        let mut text_col = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .child(
                div()
                    .text_size(MedalTheme::text_sm())
                    .font_weight(if selected {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(theme.text_primary)
                    .child(SharedString::from(escape_untrusted_text(&option.label))),
            );

        if let Some(desc) = option
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            text_col = text_col.child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_secondary)
                    .child(SharedString::from(escape_untrusted_text(desc))),
            );
        }

        div()
            .id(("question-option-row", index))
            .w_full()
            .flex()
            .items_start()
            .gap(MedalTheme::space_2())
            .px(MedalTheme::space_3())
            .py(px(8.0))
            .rounded(MedalTheme::radius_md())
            .bg(row_bg)
            .border_1()
            .border_color(row_border)
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg).border_color(hover_border))
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                this.selection
                    .toggle_option(index, option_count, multi_select);
                cx.notify();
            }))
            .child(div().pt(px(2.0)).child(indicator))
            .child(text_col)
    }

    fn render_footer(
        &self,
        request: &UserQuestionRequest,
        freeform_text: &str,
        can_submit: bool,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let status_summary = if self.selection.selected_count() > 0 {
            format!("{} selected", self.selection.selected_count())
        } else if request.allow_freeform && !freeform_text.trim().is_empty() {
            "Custom answer ready".to_owned()
        } else if request.options.is_empty() {
            "Enter an answer or skip".to_owned()
        } else if request.multi_select {
            "Select one or more options".to_owned()
        } else {
            "Choose an option".to_owned()
        };

        let submit_btn = render_icon_button(
            "question-submit",
            IconName::Check,
            "Submit Answer",
            ButtonVariant::Primary,
            !can_submit,
            theme,
        )
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.submit_answer(cx);
        }));

        let skip_btn = render_icon_button(
            "question-skip",
            IconName::X,
            "Skip / Cancel",
            ButtonVariant::Ghost,
            false,
            theme,
        )
        .on_click(cx.listener(|this, _ev, _window, cx| {
            this.cancel_question(cx);
        }));

        div()
            .w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(MedalTheme::space_2())
            .child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .child(SharedString::from(status_summary)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(MedalTheme::space_2())
                    .child(skip_btn)
                    .child(submit_btn),
            )
    }
}

impl QuestionCardView {
    fn render_scrollable_body(
        &self,
        request: &UserQuestionRequest,
        body_max_h: f32,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut body_content = div().w_full().flex().flex_col().gap(px(10.0)).child(
            div()
                .w_full()
                .text_size(MedalTheme::text_lg())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_primary)
                .child(SharedString::from(escape_untrusted_text(&request.question))),
        );

        if !request.options.is_empty() {
            let mut options_list = div().w_full().flex().flex_col().gap(px(6.0));
            for (idx, opt) in request.options.iter().enumerate() {
                options_list =
                    options_list.child(self.render_option_row(idx, opt, request, theme, cx));
            }
            body_content = body_content.child(options_list);
        }

        if request.allow_freeform {
            let field_label = if request.options.is_empty() {
                "Your answer"
            } else {
                "Custom answer"
            };
            body_content = body_content.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(MedalTheme::text_xs())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_muted)
                            .child(field_label),
                    )
                    .child(self.freeform_editor.clone()),
            );
        }

        let mut scroll_inner = div()
            .id("question-card-scroll")
            .w_full()
            .max_h(px(body_max_h))
            .overflow_y_scroll()
            .track_scroll(&self.body_scroll_handle)
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .pl(MedalTheme::space_4())
            .pr(px(metrics::SPACE_4 + SCROLLBAR_TRACK_THICKNESS))
            .pb(px(10.0))
            .child(body_content);
        scroll_inner.style().restrict_scroll_to_axis = Some(true);

        div()
            .relative()
            .w_full()
            .min_w_0()
            .child(scroll_inner)
            .child(render_scrollbar(
                "question-card-scrollbar",
                "question-card-scrollbar",
                ScrollbarAxis::Vertical,
                self.body_scroll_handle.clone(),
                self.body_scrollbar.clone(),
                theme,
            ))
    }
}

impl Render for QuestionCardView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (pending, queued_more) = {
            let state = self.session.read(cx);
            (
                state.model.pending_question.clone(),
                state.model.question_queue.len(),
            )
        };

        let Some(pending) = pending else {
            return div();
        };

        let theme = cx
            .try_global::<MedalTheme>()
            .copied()
            .unwrap_or_else(MedalTheme::dark);

        let request = &pending.request;
        let freeform_text = self.freeform_editor.read(cx).text().to_owned();
        let can_submit = self.selection.can_submit(request, &freeform_text);

        let viewport_h = f32::from(window.viewport_size().height);
        let body_max_h = if viewport_h.is_finite() && viewport_h > 0.0 {
            (viewport_h - 420.0).clamp(110.0, 260.0)
        } else {
            240.0
        };

        let header_section = div()
            .w_full()
            .flex_shrink_0()
            .px(MedalTheme::space_4())
            .pt(MedalTheme::space_3())
            .pb(px(8.0))
            .child(render_question_header(request, queued_more, &theme));
        let body_section = self.render_scrollable_body(request, body_max_h, &theme, cx);
        let footer_section = div()
            .w_full()
            .flex_shrink_0()
            .px(MedalTheme::space_4())
            .pt(px(8.0))
            .pb(MedalTheme::space_3())
            .border_t_1()
            .border_color(theme.border_subtle)
            .child(self.render_footer(request, &freeform_text, can_submit, &theme, cx));

        let card = chrome::card_shell(&theme)
            .w_full()
            .overflow_hidden()
            .border_color(theme.info.opacity(0.55))
            .child(header_section)
            .child(body_section)
            .child(footer_section);

        div()
            .w_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .items_center()
            .px(MedalTheme::space_4())
            .pt(MedalTheme::space_2())
            .pb(MedalTheme::space_1())
            .child(
                div()
                    .w_full()
                    .max_w(px(860.0))
                    .flex()
                    .flex_col()
                    .child(card),
            )
    }
}

fn render_question_header(
    request: &UserQuestionRequest,
    queued_more: usize,
    theme: &MedalTheme,
) -> gpui::Div {
    let mode_pill = if request.options.is_empty() {
        chrome::pill("Freeform", BadgeTone::Info, theme)
    } else if request.multi_select {
        chrome::pill("Multi-select", BadgeTone::Info, theme)
    } else {
        chrome::pill("Single choice", BadgeTone::Neutral, theme)
    };

    let mut header = div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .gap(MedalTheme::space_2())
        .child(icons::icon_sm(IconName::HelpCircle, theme.info))
        .child(
            div()
                .text_size(MedalTheme::text_sm())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.text_primary)
                .child("Clarification Requested"),
        )
        .child(mode_pill);

    if queued_more > 0 {
        header = header.child(chrome::pill(
            format!("(+{queued_more} more)"),
            BadgeTone::Info,
            theme,
        ));
    }
    header
}

fn render_radio_indicator(selected: bool, theme: &MedalTheme) -> gpui::Div {
    let mut outer = div()
        .size(px(16.0))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .border_1()
        .border_color(if selected {
            theme.accent
        } else {
            theme.border_strong
        })
        .bg(if selected {
            theme.accent_subtle
        } else {
            theme.bg_elevated
        });

    if selected {
        outer = outer.child(div().size(px(8.0)).rounded_full().bg(theme.accent));
    }
    outer
}

fn render_checkbox_indicator(selected: bool, theme: &MedalTheme) -> gpui::Div {
    let mut box_el = div()
        .size(px(16.0))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(MedalTheme::radius_sm())
        .border_1()
        .border_color(if selected {
            theme.accent
        } else {
            theme.border_strong
        })
        .bg(if selected {
            theme.accent
        } else {
            theme.bg_elevated
        })
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::BOLD)
        .text_color(theme.text_inverse);

    if selected {
        box_el = box_el.child(icons::icon(IconName::Check, px(11.0), theme.text_inverse));
    }
    box_el
}

fn render_icon_button(
    id: impl Into<ElementId>,
    icon_name: IconName,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    dimmed: bool,
    theme: &MedalTheme,
) -> Stateful<gpui::Div> {
    let (bg, border, text, hover_bg, hover_text, hover_border, active_bg, weight) = match variant {
        ButtonVariant::Primary => (
            theme.accent,
            theme.accent,
            theme.text_inverse,
            theme.accent_hover,
            theme.text_inverse,
            theme.accent_hover,
            theme.accent.opacity(0.86),
            FontWeight::SEMIBOLD,
        ),
        ButtonVariant::Ghost => (
            theme.bg_canvas.opacity(0.0),
            theme.bg_canvas.opacity(0.0),
            theme.text_secondary,
            theme.bg_surface_hover,
            theme.text_primary,
            theme.bg_canvas.opacity(0.0),
            theme.bg_surface_active,
            FontWeight::MEDIUM,
        ),
        ButtonVariant::Secondary => (
            theme.bg_elevated,
            theme.border,
            theme.text_primary,
            theme.bg_surface_hover,
            theme.text_primary,
            theme.border_strong,
            theme.bg_surface_active,
            FontWeight::MEDIUM,
        ),
        ButtonVariant::Danger => (
            theme.danger,
            theme.danger,
            theme.text_inverse,
            theme.danger.opacity(0.90),
            theme.text_inverse,
            theme.danger.opacity(0.90),
            theme.danger.opacity(0.80),
            FontWeight::SEMIBOLD,
        ),
    };
    let focus_border = theme.border_focus;

    let mut el = div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap(px(5.0))
        .h(px(30.0))
        .px(MedalTheme::space_3())
        .rounded(MedalTheme::radius_md())
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_color(text)
        .text_size(MedalTheme::text_sm())
        .font_weight(weight)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |s| {
            s.bg(hover_bg)
                .text_color(hover_text)
                .border_color(hover_border)
        })
        .active(move |s| s.bg(active_bg))
        .focus(move |s| s.border_color(focus_border))
        .child(icons::icon_xs(icon_name, text))
        .child(label.into());

    if matches!(variant, ButtonVariant::Primary) {
        el = el.shadow(vec![BoxShadow {
            color: if theme.is_dark {
                hsla(0.0, 0.0, 0.0, 0.28)
            } else {
                hsla(0.0, 0.0, 0.0, 0.10)
            },
            offset: point(px(0.0), px(1.0)),
            blur_radius: px(2.0),
            spread_radius: px(0.0),
        }]);
    }
    if dimmed {
        el = el.opacity(0.45);
    }
    el
}

#[cfg(test)]
mod tests {
    use medal_protocol::UserQuestionOption;

    use super::*;

    fn sample_request(multi_select: bool, allow_freeform: bool) -> UserQuestionRequest {
        UserQuestionRequest {
            question: "Which database should we use?".to_owned(),
            options: vec![
                UserQuestionOption {
                    label: "SQLite".to_owned(),
                    description: Some("Embedded local file".to_owned()),
                },
                UserQuestionOption {
                    label: "PostgreSQL".to_owned(),
                    description: Some("Client-server RDBMS".to_owned()),
                },
                UserQuestionOption {
                    label: "DuckDB".to_owned(),
                    description: None,
                },
            ],
            multi_select,
            allow_freeform,
        }
    }

    #[test]
    fn single_select_radio_replaces_selection_and_honors_allow_freeform() {
        let req = sample_request(false, true);
        let mut state = QuestionSelectionState::default();
        assert!(!state.can_submit(&req, ""));

        state.toggle_option(0, req.options.len(), false);
        assert!(state.is_selected(0));
        assert!(state.can_submit(&req, ""));

        // Selecting option 1 replaces option 0 in radio mode
        state.toggle_option(1, req.options.len(), false);
        assert!(!state.is_selected(0));
        assert!(state.is_selected(1));

        let resp = state.build_response(&req, "  with WAL mode  ");
        assert_eq!(resp.selected_options, vec!["PostgreSQL"]);
        assert_eq!(resp.freeform_text.as_deref(), Some("with WAL mode"));
        assert!(!resp.cancelled);

        // When allow_freeform is false, freeform text is ignored
        let strict_req = sample_request(false, false);
        let strict_resp = state.build_response(&strict_req, "ignored text");
        assert_eq!(strict_resp.selected_options, vec!["PostgreSQL"]);
        assert_eq!(strict_resp.freeform_text, None);

        // Clicking the selected single option toggles it off
        state.toggle_option(1, req.options.len(), false);
        assert_eq!(state.selected_count(), 0);
        assert!(!state.can_submit(&strict_req, "not allowed"));
        assert!(state.can_submit(&req, "custom engine"));
    }

    #[test]
    fn multi_select_preserves_option_order_and_cancellation_works() {
        let req = sample_request(true, true);
        let mut state = QuestionSelectionState::default();

        // Toggle out of order (2 then 0) -> response keeps ascending option order
        state.toggle_option(2, req.options.len(), true);
        state.toggle_option(0, req.options.len(), true);
        assert_eq!(state.selected_count(), 2);

        let resp = state.build_response(&req, "");
        assert_eq!(resp.selected_options, vec!["SQLite", "DuckDB"]);
        assert_eq!(resp.freeform_text, None);
        assert!(!resp.cancelled);

        // Uncheck index 0
        state.toggle_option(0, req.options.len(), true);
        let resp = state.build_response(&req, "");
        assert_eq!(resp.selected_options, vec!["DuckDB"]);

        // Out-of-bounds indices are ignored safely
        state.toggle_option(99, req.options.len(), true);
        assert_eq!(state.selected_count(), 1);

        // Cancelled response
        let cancelled = QuestionSelectionState::build_cancelled_response();
        assert!(cancelled.cancelled);
        assert_eq!(cancelled.selected_options, Vec::<String>::new());
        assert_eq!(cancelled.freeform_text, None);
    }

    #[gpui::test]
    fn question_card_renders_submits_and_promotes_queued_questions(cx: &mut gpui::TestAppContext) {
        use std::cell::RefCell;
        use std::path::PathBuf;
        use std::rc::Rc;

        use medal_protocol::TurnId;

        use crate::state::types::{PendingQuestionView, TabId};

        let events: Rc<RefCell<Vec<QuestionCardEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = events.clone();

        let (card, vcx) = cx.add_window_view(|_window, cx| {
            let session = cx.new(|_cx| {
                let mut vm = SessionViewModel::new(TabId::new(), PathBuf::from("/tmp/ws"));
                vm.model.pending_question = Some(PendingQuestionView {
                    turn_id: TurnId::new(),
                    call_id: ToolCallId::new("q_1").expect("q1"),
                    request: sample_request(true, true),
                });
                vm.model.question_queue.push_back(PendingQuestionView {
                    turn_id: TurnId::new(),
                    call_id: ToolCallId::new("q_2").expect("q2"),
                    request: sample_request(false, true),
                });
                vm
            });
            let view = QuestionCardView::new(session, cx);
            let entity = cx.entity();
            cx.subscribe(
                &entity,
                move |_this, _emitter, ev: &QuestionCardEvent, _cx| {
                    events_clone.borrow_mut().push(ev.clone());
                },
            )
            .detach();
            view
        });
        vcx.run_until_parked();

        card.read_with(vcx, |view, cx| assert!(view.has_pending(cx)));

        // Toggle 2 multi-select options + freeform note and submit q_1
        card.update(vcx, |view, cx| {
            view.selection.toggle_option(0, 3, true);
            view.selection.toggle_option(2, 3, true);
            view.freeform_editor
                .update(cx, |ed, cx| ed.set_text("prefer zero deps", cx));
            view.submit_answer(cx);
        });
        vcx.run_until_parked();

        assert_eq!(
            events.borrow().as_slice(),
            &[QuestionCardEvent::Respond {
                call_id: ToolCallId::new("q_1").expect("q1"),
                response: UserQuestionResponse {
                    selected_options: vec!["SQLite".to_owned(), "DuckDB".to_owned()],
                    freeform_text: Some("prefer zero deps".to_owned()),
                    cancelled: false,
                },
            }]
        );

        // Next question (q_2) was promoted; skip/cancel it cleanly
        card.read_with(vcx, |view, cx| assert!(view.has_pending(cx)));
        card.update(vcx, QuestionCardView::cancel_question);
        vcx.run_until_parked();

        assert!(matches!(
            events.borrow().last(),
            Some(QuestionCardEvent::Respond { call_id, response })
                if call_id.as_str() == "q_2" && response.cancelled
        ));
        card.read_with(vcx, |view, cx| assert!(!view.has_pending(cx)));
    }

    #[gpui::test]
    fn question_card_ignores_unrelated_stream_batch_notifications(cx: &mut gpui::TestAppContext) {
        use std::cell::Cell;
        use std::path::PathBuf;
        use std::rc::Rc;

        use medal_protocol::{AgentEvent, TurnId};

        use crate::runtime::protocol::BridgeEvent;
        use crate::state::types::TabId;

        let notify_count = Rc::new(Cell::new(0usize));
        let notify_count_clone = notify_count.clone();
        let session_slot = Rc::new(std::cell::RefCell::new(None::<Entity<SessionViewModel>>));
        let session_slot_clone = session_slot.clone();

        let (card, vcx) = cx.add_window_view(|_window, cx| {
            let session =
                cx.new(|_cx| SessionViewModel::new(TabId::new(), PathBuf::from("/tmp/ws")));
            *session_slot_clone.borrow_mut() = Some(session.clone());
            let view = QuestionCardView::new(session, cx);
            let entity = cx.entity();
            cx.observe(&entity, move |_this, _card, _cx| {
                notify_count_clone.set(notify_count_clone.get() + 1);
            })
            .detach();
            view
        });
        vcx.run_until_parked();
        notify_count.set(0);

        let session = session_slot.borrow().clone().expect("session");
        let turn_id = TurnId::new();
        session.update(vcx, |vm, cx| {
            vm.apply_event(BridgeEvent::Agent(AgentEvent::TurnStarted { turn_id }), cx);
            vm.apply_event(
                BridgeEvent::StreamBatch {
                    turn_id,
                    text_delta: "streaming token".to_owned(),
                    thinking_delta: String::new(),
                },
                cx,
            );
        });
        vcx.run_until_parked();

        assert_eq!(
            notify_count.get(),
            0,
            "QuestionCardView must not notify on unrelated streaming ticks"
        );
        card.read_with(vcx, |view, cx| assert!(!view.has_pending(cx)));
    }
}
