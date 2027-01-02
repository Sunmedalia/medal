//! Placeholder for Wave 1 `prim-editor`: bare-GPUI `TextEditor` with macOS Chinese IME support.

use std::fmt;

use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, Window, div, px,
};

use crate::theme::MedalTheme;
use crate::ui::primitives::{TextEditorEvent, TextEditorMode};

/// Bare-GPUI custom text editor supporting single-line and multiline modes with macOS IME.
///
/// Wave 1 `prim-editor` replaces this compiling placeholder with full `EntityInputHandler`,
/// UTF-8/UTF-16 mapping, selection, undo/redo, and clipboard image paste handling.
pub struct TextEditor {
    focus_handle: FocusHandle,
    mode: TextEditorMode,
    placeholder: SharedString,
    content: String,
    composing: bool,
}

impl fmt::Debug for TextEditor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextEditor")
            .field("mode", &self.mode)
            .field("len", &self.content.len())
            .field("composing", &self.composing)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<TextEditorEvent> for TextEditor {}

impl Focusable for TextEditor {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TextEditor {
    /// Construct a single-line text editor.
    pub fn single_line(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            mode: TextEditorMode::SingleLine,
            placeholder: placeholder.into(),
            content: String::new(),
            composing: false,
        }
    }

    /// Construct an auto-growing multiline text editor bounded by `min_rows..=max_rows`.
    pub fn multiline(
        placeholder: impl Into<SharedString>,
        min_rows: usize,
        max_rows: usize,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            mode: TextEditorMode::Multiline { min_rows, max_rows },
            placeholder: placeholder.into(),
            content: String::new(),
            composing: false,
        }
    }

    /// Read the current UTF-8 text buffer.
    pub fn text(&self) -> &str {
        &self.content
    }

    /// Replace the buffer text programmatically and emit [`TextEditorEvent::Change`].
    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        self.content = text.into();
        self.composing = false;
        cx.emit(TextEditorEvent::Change(self.content.clone()));
        cx.notify();
    }

    /// Clear the buffer text and emit [`TextEditorEvent::Change`].
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.content.clear();
        self.composing = false;
        cx.emit(TextEditorEvent::Change(String::new()));
        cx.notify();
    }

    /// Clone this editor's GPUI [`FocusHandle`].
    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    /// Whether an OS IME preedit composition session is currently active.
    pub const fn is_composing(&self) -> bool {
        self.composing
    }

    /// Return the configured [`TextEditorMode`].
    pub const fn mode(&self) -> TextEditorMode {
        self.mode
    }
}

impl Render for TextEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx
            .try_global::<MedalTheme>()
            .copied()
            .unwrap_or_else(MedalTheme::dark);
        let display = if self.content.is_empty() {
            self.placeholder.clone()
        } else {
            SharedString::from(self.content.clone())
        };
        let color = if self.content.is_empty() {
            theme.text_muted
        } else {
            theme.text_primary
        };

        div()
            .w_full()
            .min_h(px(28.0))
            .px(px(8.0))
            .py(px(6.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_input)
            .border_1()
            .border_color(theme.border)
            .text_color(color)
            .text_size(MedalTheme::text_md())
            .child(display)
    }
}
