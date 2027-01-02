//! Custom-drawn bare-GPUI [`TextEditor`] with first-class macOS CJK IME support.
//!
//! Built directly on GPUI 0.2.2 primitives (`Element`, `EntityInputHandler`, `ElementInputHandler`,
//! `WindowTextSystem::shape_text`, `FocusHandle`, `ClipboardItem`) with zero third-party UI kits.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, AvailableSpace, Bounds, ClipboardEntry, ClipboardItem, ContentMask, Context, CursorStyle,
    Element, ElementId, ElementInputHandler, Entity, EntityInputHandler, EventEmitter, FocusHandle,
    Focusable, GlobalElementId, ImageFormat, InspectorElementId, InteractiveElement as _,
    IntoElement, KeyDownEvent, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    PaintQuad, ParentElement as _, Pixels, Point, Render, ScrollWheelEvent, SharedString, Style,
    Styled as _, Subscription, TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window,
    WrappedLine, div, fill, point, px, relative, size,
};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::runtime::protocol::ClipboardImageData;
use crate::theme::MedalTheme;
use crate::ui::primitives::{TextEditorEvent, TextEditorMode, utf16};

/// Maximum number of undo/redo snapshots retained per editor instance.
const MAX_UNDO_HISTORY: usize = 100;
/// Default visual line height in logical pixels for `FONT_SIZE_MD` (`13.5px`).
const DEFAULT_LINE_HEIGHT: f32 = 20.0;
/// Caret bar thickness in logical pixels.
const CARET_WIDTH: f32 = 1.5;
/// Small horizontal indicator width painted when a selection covers a trailing newline.
const NEWLINE_SELECTION_WIDTH: f32 = 6.0;
/// Bullet glyph used when `masked == true`.
const MASK_CHAR: char = '•';

/// Snapshot of buffer and selection state stored on the undo/redo stacks.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EditSnapshot {
    content: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
}

/// Focus lifecycle state tracked without redundant bool fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusState {
    Blurred,
    Focused,
}

/// Pointer drag selection state.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DragState {
    Idle,
    SelectingChars,
    SelectingWords { anchor_range: Range<usize> },
    SelectingLines { anchor_range: Range<usize> },
}

/// Tracks the previous interactive typing run so consecutive single-grapheme inserts coalesce
/// into word-level undo snapshots rather than one snapshot per keystroke.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LastEditKind {
    Other,
    TypingWord { cursor_end: usize },
    TypingWhitespace { cursor_end: usize },
}

/// Cache key identifying a shaped [`EditorLayout`] snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EditorLayoutKey {
    edit_rev: u64,
    wrap_width_bits: Option<u32>,
    line_height_bits: u32,
    font_size_bits: u32,
    masked: bool,
    is_dark: bool,
}

/// Visual presentation switches for [`TextEditor`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct VisualOptions {
    masked: bool,
    borderless: bool,
}

/// A single logical paragraph (split on `'\n'`) shaped and wrapped for painting and hit-testing.
struct LaidOutLine {
    /// Start UTF-8 byte offset of this logical line in the rendered display string.
    display_byte_start: usize,
    /// End UTF-8 byte offset of this logical line in the rendered display string (excluding `\n`).
    display_byte_end: usize,
    /// Vertical top coordinate relative to the top of the document content (pre-scroll).
    y_offset: Pixels,
    /// GPUI shaped & wrapped line layout.
    wrapped: WrappedLine,
}

/// Cached layout snapshot produced during `prepaint`/`paint` and reused by IME & pointer queries.
struct EditorLayout {
    lines: Vec<LaidOutLine>,
    line_height: Pixels,
    font_size: Pixels,
    total_height: Pixels,
    max_line_width: Pixels,
    is_placeholder: bool,
}

impl EditorLayout {
    /// Compute the content-relative `(x, y)` top-left point for a display UTF-8 byte offset.
    fn position_for_display_offset(&self, display_offset: usize) -> Point<Pixels> {
        if self.is_placeholder || self.lines.is_empty() {
            return point(px(0.0), px(0.0));
        }

        for line in &self.lines {
            if display_offset <= line.display_byte_end {
                let local = display_offset.saturating_sub(line.display_byte_start);
                let pos = line
                    .wrapped
                    .position_for_index(local, self.line_height)
                    .unwrap_or_else(|| point(px(0.0), px(0.0)));
                return point(pos.x, line.y_offset + pos.y);
            }
        }

        if let Some(last) = self.lines.last() {
            let pos = last
                .wrapped
                .position_for_index(last.wrapped.len(), self.line_height)
                .unwrap_or_else(|| point(px(0.0), px(0.0)));
            return point(pos.x, last.y_offset + pos.y);
        }

        point(px(0.0), px(0.0))
    }

    /// Map a content-relative point (after adding scroll offsets) to the closest display byte
    /// offset.
    fn display_offset_for_content_point(&self, pos: Point<Pixels>) -> usize {
        if self.is_placeholder || self.lines.is_empty() {
            return 0;
        }
        if pos.y < px(0.0) {
            return 0;
        }

        for line in &self.lines {
            let line_rows = line.wrapped.wrap_boundaries().len() + 1;
            let line_bottom = line.y_offset + self.line_height * u32_to_f32(line_rows);
            if pos.y < line_bottom {
                let max_local_y =
                    (self.line_height * u32_to_f32(line_rows) - px(0.001)).max(px(0.0));
                let local_y = (pos.y - line.y_offset).clamp(px(0.0), max_local_y);
                let local_pos = point(pos.x.max(px(0.0)), local_y);
                let local_idx = match line
                    .wrapped
                    .closest_index_for_position(local_pos, self.line_height)
                {
                    Ok(idx) | Err(idx) => idx,
                };
                return line.display_byte_start + local_idx.min(line.wrapped.len());
            }
        }

        self.lines.last().map_or(0, |last| last.display_byte_end)
    }

    /// Build selection highlight rectangles (in window coordinates) for a display UTF-8 byte range.
    fn selection_quads(
        &self,
        display_range: Range<usize>,
        bounds: Bounds<Pixels>,
        scroll_x: Pixels,
        scroll_y: Pixels,
        selection_color: gpui::Hsla,
    ) -> Vec<PaintQuad> {
        if self.is_placeholder || display_range.is_empty() {
            return Vec::new();
        }

        let mut quads = Vec::new();
        for line in &self.lines {
            let wrap_boundaries = line.wrapped.wrap_boundaries();
            let row_count = wrap_boundaries.len() + 1;

            for row_ix in 0..row_count {
                let row_local_start = if row_ix == 0 {
                    0
                } else {
                    wrap_boundaries
                        .get(row_ix - 1)
                        .and_then(|b| wrap_boundary_byte_index(&line.wrapped, *b))
                        .unwrap_or(0)
                };
                let row_local_end = wrap_boundaries
                    .get(row_ix)
                    .and_then(|b| wrap_boundary_byte_index(&line.wrapped, *b))
                    .unwrap_or_else(|| line.wrapped.len());

                let row_abs_start = line.display_byte_start + row_local_start;
                let row_abs_end = line.display_byte_start + row_local_end;

                if display_range.end < row_abs_start || display_range.start > row_abs_end {
                    continue;
                }

                let hl_start = display_range
                    .start
                    .max(row_abs_start)
                    .saturating_sub(line.display_byte_start);
                let hl_end = display_range
                    .end
                    .min(row_abs_end)
                    .saturating_sub(line.display_byte_start);

                let row_start_x = line.wrapped.unwrapped_layout.x_for_index(row_local_start);
                let x0 = line.wrapped.unwrapped_layout.x_for_index(hl_start) - row_start_x;
                let mut x1 = line.wrapped.unwrapped_layout.x_for_index(hl_end) - row_start_x;

                let is_last_visual_row = row_ix + 1 == row_count;
                if is_last_visual_row && display_range.end > line.display_byte_end {
                    x1 += px(NEWLINE_SELECTION_WIDTH);
                }

                if x1 > x0 {
                    let row_y = line.y_offset + self.line_height * u32_to_f32(row_ix);
                    let top_left = point(
                        bounds.left() + x0 - scroll_x,
                        bounds.top() + row_y - scroll_y,
                    );
                    let bottom_right = point(
                        bounds.left() + x1 - scroll_x,
                        bounds.top() + row_y - scroll_y + self.line_height,
                    );
                    quads.push(fill(
                        Bounds::from_corners(top_left, bottom_right),
                        selection_color,
                    ));
                }
            }
        }

        quads
    }

    /// Return the total number of visual rows across all logical lines.
    fn total_visual_rows(&self) -> usize {
        self.lines
            .iter()
            .map(|line| line.wrapped.wrap_boundaries().len() + 1)
            .sum::<usize>()
            .max(1)
    }
}

/// Custom-drawn bare-GPUI text editor supporting single-line, auto-growing multiline, masked secret
/// input, clipboard image paste detection, undo/redo, and full macOS CJK IME composition.
pub struct TextEditor {
    focus_handle: FocusHandle,
    focus_subscriptions: Vec<Subscription>,
    mode: TextEditorMode,
    placeholder: SharedString,
    options: VisualOptions,
    content: String,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    focus_state: FocusState,
    drag_state: DragState,
    preferred_x: Option<Pixels>,
    scroll_x: Pixels,
    scroll_y: Pixels,
    scroll_to_cursor_pending: bool,
    edit_rev: u64,
    layout_cache: Option<(EditorLayoutKey, Rc<EditorLayout>)>,
    last_layout: Option<Rc<EditorLayout>>,
    last_bounds: Option<Bounds<Pixels>>,
    last_line_height: Pixels,
    last_edit_kind: LastEditKind,
    undo_stack: VecDeque<EditSnapshot>,
    redo_stack: Vec<EditSnapshot>,
    clipboard_image_seq: u64,
    #[cfg(test)]
    shape_calls: std::cell::Cell<usize>,
}

impl fmt::Debug for TextEditor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TextEditor")
            .field("mode", &self.mode)
            .field("masked", &self.options.masked)
            .field("len", &self.content.len())
            .field("selected_range", &self.selected_range)
            .field("composing", &self.marked_range.is_some())
            .field("focused", &(self.focus_state == FocusState::Focused))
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
    /// Construct a [`TextEditor`] with an explicit [`TextEditorMode`] and placeholder string.
    pub fn new(
        mode: TextEditorMode,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        let normalized_mode = match mode {
            TextEditorMode::SingleLine => TextEditorMode::SingleLine,
            TextEditorMode::Multiline { min_rows, max_rows } => {
                let min_rows = min_rows.max(1);
                let max_rows = max_rows.max(min_rows);
                TextEditorMode::Multiline { min_rows, max_rows }
            }
        };

        Self {
            focus_handle: cx.focus_handle(),
            focus_subscriptions: Vec::new(),
            mode: normalized_mode,
            placeholder: placeholder.into(),
            options: VisualOptions::default(),
            content: String::new(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            focus_state: FocusState::Blurred,
            drag_state: DragState::Idle,
            preferred_x: None,
            scroll_x: px(0.0),
            scroll_y: px(0.0),
            scroll_to_cursor_pending: false,
            edit_rev: 0,
            layout_cache: None,
            last_layout: None,
            last_bounds: None,
            last_line_height: px(DEFAULT_LINE_HEIGHT),
            last_edit_kind: LastEditKind::Other,
            undo_stack: VecDeque::new(),
            redo_stack: Vec::new(),
            clipboard_image_seq: 0,
            #[cfg(test)]
            shape_calls: std::cell::Cell::new(0),
        }
    }

    /// Construct a single-line text editor.
    pub fn single_line(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self::new(TextEditorMode::SingleLine, placeholder, cx)
    }

    /// Construct an auto-growing multiline text editor bounded by `min_rows..=max_rows`.
    pub fn multiline(
        placeholder: impl Into<SharedString>,
        min_rows: usize,
        max_rows: usize,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(
            TextEditorMode::Multiline { min_rows, max_rows },
            placeholder,
            cx,
        )
    }

    /// Configure password / API-key masking (renders `•` bullets instead of cleartext and disables
    /// copy/cut).
    #[must_use]
    pub const fn with_masked(mut self, masked: bool) -> Self {
        self.options.masked = masked;
        self
    }

    /// Configure whether the editor renders without its own outer border/background shell (useful
    /// when embedded inside a custom composer card).
    #[must_use]
    pub const fn with_borderless(mut self, borderless: bool) -> Self {
        self.options.borderless = borderless;
        self
    }

    /// Toggle masked bullet rendering dynamically at runtime.
    pub fn set_masked(&mut self, masked: bool, cx: &mut Context<Self>) {
        if self.options.masked != masked {
            self.options.masked = masked;
            self.bump_edit_rev();
            self.layout_cache = None;
            self.last_layout = None;
            cx.notify();
        }
    }

    /// Whether the editor is currently masking characters with `•` bullets.
    pub const fn is_masked(&self) -> bool {
        self.options.masked
    }

    /// Update the placeholder string dynamically (no-op when unchanged).
    pub fn set_placeholder(
        &mut self,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let next = placeholder.into();
        if self.placeholder == next {
            return;
        }
        self.placeholder = next;
        if self.content.is_empty() {
            self.bump_edit_rev();
        }
        cx.notify();
    }

    /// Read the current UTF-8 text buffer.
    pub fn text(&self) -> &str {
        &self.content
    }

    /// Replace the entire buffer text programmatically and emit [`TextEditorEvent::Change`] and
    /// [`TextEditorEvent::CursorMoved`].
    pub fn set_text(&mut self, text: impl Into<String>, cx: &mut Context<Self>) {
        let sanitized = self.sanitize_input(&text.into());
        self.content = sanitized;
        let end = self.content.len();
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_x = None;
        self.scroll_x = px(0.0);
        self.scroll_y = px(0.0);
        self.scroll_to_cursor_pending = true;
        self.last_edit_kind = LastEditKind::Other;
        self.bump_edit_rev();
        self.undo_stack.clear();
        self.redo_stack.clear();
        cx.emit(TextEditorEvent::Change(self.content.clone()));
        cx.emit(TextEditorEvent::CursorMoved { byte_offset: end });
        cx.notify();
    }

    /// Clear the buffer text and emit [`TextEditorEvent::Change`] and
    /// [`TextEditorEvent::CursorMoved`].
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.set_text(String::new(), cx);
    }

    /// Insert `text` at the current selection (or active marked range), recording an undo step.
    pub fn insert_text(&mut self, text: &str, cx: &mut Context<Self>) {
        let target = self
            .marked_range
            .clone()
            .unwrap_or_else(|| self.selected_range.clone());
        self.replace_byte_range(target, text, cx);
    }

    /// Replace an arbitrary UTF-8 byte range in the buffer with `text`, safely clamping boundaries
    /// and recording an undo step. Designed for `@path` autocomplete and programmatic edits.
    pub fn replace_byte_range(&mut self, range: Range<usize>, text: &str, cx: &mut Context<Self>) {
        let start = utf16::clamp_char_boundary(&self.content, range.start);
        let end = utf16::clamp_char_boundary(&self.content, range.end);
        let clamped = if start <= end { start..end } else { end..start };

        let sanitized = self.sanitize_input(text);
        if clamped.is_empty() && sanitized.is_empty() && self.marked_range.is_none() {
            return;
        }
        self.push_undo_snapshot();
        self.content.replace_range(clamped.clone(), &sanitized);
        let new_cursor = clamped.start + sanitized.len();
        self.selected_range = new_cursor..new_cursor;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_x = None;
        self.scroll_to_cursor_pending = true;
        self.last_edit_kind = LastEditKind::Other;
        self.bump_edit_rev();
        cx.emit(TextEditorEvent::Change(self.content.clone()));
        cx.emit(TextEditorEvent::CursorMoved {
            byte_offset: new_cursor,
        });
        cx.notify();
    }

    /// Return the active caret UTF-8 byte offset within [`Self::text`].
    pub const fn cursor_byte_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    /// Return the current ordered UTF-8 selection range within [`Self::text`].
    pub fn selected_byte_range(&self) -> Range<usize> {
        self.selected_range.clone()
    }

    /// Whether an OS IME preedit composition session is currently active.
    pub const fn is_composing(&self) -> bool {
        self.marked_range.is_some()
    }

    /// Clone this editor's GPUI [`FocusHandle`].
    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    /// Move keyboard focus to this editor within `window`.
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle);
        cx.notify();
    }

    /// Return whether this editor currently holds keyboard focus in `window`.
    pub fn is_focused(&self, window: &Window) -> bool {
        self.focus_handle.is_focused(window)
    }

    /// Return the configured [`TextEditorMode`].
    pub const fn mode(&self) -> TextEditorMode {
        self.mode
    }

    /// Undo the most recent edit, if the undo stack is non-empty.
    pub fn undo(&mut self, cx: &mut Context<Self>) {
        let Some(prev) = self.undo_stack.pop_back() else {
            return;
        };
        let current = self.capture_snapshot();
        if self.redo_stack.len() >= MAX_UNDO_HISTORY {
            self.redo_stack.remove(0);
        }
        self.redo_stack.push(current);
        self.restore_snapshot(prev, cx);
    }

    /// Redo the most recently undone edit, if the redo stack is non-empty.
    pub fn redo(&mut self, cx: &mut Context<Self>) {
        let Some(next) = self.redo_stack.pop() else {
            return;
        };
        let current = self.capture_snapshot();
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(current);
        self.restore_snapshot(next, cx);
    }

    fn capture_snapshot(&self) -> EditSnapshot {
        EditSnapshot {
            content: self.content.clone(),
            selected_range: self.selected_range.clone(),
            selection_reversed: self.selection_reversed,
        }
    }

    fn push_undo_snapshot(&mut self) {
        const MAX_UNDO_TOTAL_BYTES: usize = 4 * 1024 * 1024;
        let snapshot = self.capture_snapshot();
        if self.undo_stack.back() == Some(&snapshot) {
            return;
        }
        if self.undo_stack.len() >= MAX_UNDO_HISTORY {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(snapshot);
        let mut total_bytes: usize = self.undo_stack.iter().map(|s| s.content.len()).sum();
        while self.undo_stack.len() > 1 && total_bytes > MAX_UNDO_TOTAL_BYTES {
            if let Some(evicted) = self.undo_stack.pop_front() {
                total_bytes = total_bytes.saturating_sub(evicted.content.len());
            } else {
                break;
            }
        }
        self.redo_stack.clear();
    }

    const fn bump_edit_rev(&mut self) {
        self.edit_rev = self.edit_rev.wrapping_add(1);
    }

    fn clear_marked_range_for_commit(&mut self, cx: &mut Context<Self>) -> bool {
        if self.marked_range.take().is_some() {
            self.last_edit_kind = LastEditKind::Other;
            self.bump_edit_rev();
            cx.emit(TextEditorEvent::Change(self.content.clone()));
            return true;
        }
        false
    }

    fn layout_key(
        &self,
        wrap_width: Option<Pixels>,
        line_height: Pixels,
        font_size: Pixels,
        is_dark: bool,
    ) -> EditorLayoutKey {
        let effective_wrap = normalize_wrap_width(self.mode, wrap_width);
        EditorLayoutKey {
            edit_rev: self.edit_rev,
            wrap_width_bits: effective_wrap.map(pixels_to_bits),
            line_height_bits: pixels_to_bits(line_height),
            font_size_bits: pixels_to_bits(font_size),
            masked: self.options.masked,
            is_dark,
        }
    }

    fn cached_layout(&self, key: EditorLayoutKey) -> Option<Rc<EditorLayout>> {
        self.layout_cache
            .as_ref()
            .and_then(|(cached_key, layout)| (*cached_key == key).then(|| Rc::clone(layout)))
    }

    fn restore_snapshot(&mut self, snapshot: EditSnapshot, cx: &mut Context<Self>) {
        self.content = snapshot.content;
        let start = utf16::clamp_char_boundary(&self.content, snapshot.selected_range.start);
        let end = utf16::clamp_char_boundary(&self.content, snapshot.selected_range.end);
        self.selected_range = if start <= end { start..end } else { end..start };
        self.selection_reversed = snapshot.selection_reversed;
        self.marked_range = None;
        self.preferred_x = None;
        self.scroll_to_cursor_pending = true;
        self.last_edit_kind = LastEditKind::Other;
        self.bump_edit_rev();
        cx.emit(TextEditorEvent::Change(self.content.clone()));
        cx.emit(TextEditorEvent::CursorMoved {
            byte_offset: self.cursor_byte_offset(),
        });
        cx.notify();
    }

    fn sanitize_input(&self, raw: &str) -> String {
        let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
        match self.mode {
            TextEditorMode::SingleLine => normalized.replace('\n', ""),
            TextEditorMode::Multiline { .. } => normalized,
        }
    }

    fn display_text(&self) -> SharedString {
        if self.content.is_empty() {
            return self.placeholder.clone();
        }
        if self.options.masked {
            let count = self.content.graphemes(true).count();
            let mut masked = String::with_capacity(count * MASK_CHAR.len_utf8());
            for _ in 0..count {
                masked.push(MASK_CHAR);
            }
            SharedString::from(masked)
        } else {
            SharedString::from(self.content.clone())
        }
    }

    fn content_to_display_offset(&self, content_offset: usize) -> usize {
        let clamped = utf16::clamp_char_boundary(&self.content, content_offset);
        if !self.options.masked {
            return clamped;
        }
        let graphemes_before = self
            .content
            .grapheme_indices(true)
            .take_while(|(idx, _)| *idx < clamped)
            .count();
        graphemes_before * MASK_CHAR.len_utf8()
    }

    fn display_to_content_offset(&self, display_offset: usize) -> usize {
        if !self.options.masked {
            return utf16::clamp_char_boundary(&self.content, display_offset);
        }
        let bullet_len = MASK_CHAR.len_utf8();
        let grapheme_idx = display_offset / bullet_len;
        self.content
            .grapheme_indices(true)
            .nth(grapheme_idx)
            .map_or(self.content.len(), |(idx, _)| idx)
    }

    fn move_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let clamped = utf16::clamp_grapheme_boundary(&self.content, offset);
        self.selected_range = clamped..clamped;
        self.selection_reversed = false;
        self.last_edit_kind = LastEditKind::Other;
        self.scroll_to_cursor_pending = true;
        cx.emit(TextEditorEvent::CursorMoved {
            byte_offset: clamped,
        });
        cx.notify();
    }

    fn select_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        let clamped = utf16::clamp_grapheme_boundary(&self.content, offset);
        if self.selection_reversed {
            self.selected_range.start = clamped;
        } else {
            self.selected_range.end = clamped;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        self.last_edit_kind = LastEditKind::Other;
        self.scroll_to_cursor_pending = true;
        cx.emit(TextEditorEvent::CursorMoved {
            byte_offset: self.cursor_byte_offset(),
        });
        cx.notify();
    }

    fn set_drag_selection(&mut self, range: Range<usize>, reversed: bool, cx: &mut Context<Self>) {
        let start = utf16::clamp_grapheme_boundary(&self.content, range.start);
        let end = utf16::clamp_grapheme_boundary(&self.content, range.end);
        let ordered = if start <= end { start..end } else { end..start };
        if self.selected_range == ordered && self.selection_reversed == reversed {
            return;
        }
        self.selected_range = ordered;
        self.selection_reversed = reversed;
        self.last_edit_kind = LastEditKind::Other;
        self.scroll_to_cursor_pending = true;
        cx.emit(TextEditorEvent::CursorMoved {
            byte_offset: self.cursor_byte_offset(),
        });
        cx.notify();
    }

    fn move_vertical(&mut self, direction: i32, extend_selection: bool, cx: &mut Context<Self>) {
        let cursor = self.cursor_byte_offset();

        if matches!(self.mode, TextEditorMode::SingleLine) {
            let target = if direction < 0 { 0 } else { self.content.len() };
            self.preferred_x = None;
            if extend_selection {
                self.select_to(target, cx);
            } else {
                self.move_to(target, cx);
            }
            return;
        }

        let target = if let Some(layout) = self.last_layout.as_ref() {
            let display_cursor = self.content_to_display_offset(cursor);
            let caret_pos = layout.position_for_display_offset(display_cursor);
            let desired_x = self.preferred_x.unwrap_or(caret_pos.x);
            self.preferred_x = Some(desired_x);

            if direction < 0 {
                if caret_pos.y < layout.line_height * 0.5 {
                    0
                } else {
                    let mut target_y = caret_pos.y - layout.line_height * 0.5;
                    let mut display_idx =
                        layout.display_offset_for_content_point(point(desired_x, target_y));
                    let mut resolved = self.display_to_content_offset(display_idx);
                    // Avoid stalling when a soft-wrap boundary maps back to the same byte offset.
                    if resolved >= cursor {
                        if target_y >= layout.line_height {
                            target_y -= layout.line_height;
                            display_idx =
                                layout.display_offset_for_content_point(point(desired_x, target_y));
                            resolved = self.display_to_content_offset(display_idx);
                        } else {
                            resolved = 0;
                        }
                    }
                    resolved
                }
            } else if caret_pos.y + layout.line_height * 1.5 > layout.total_height {
                self.content.len()
            } else {
                let mut target_y = caret_pos.y + layout.line_height * 1.5;
                let mut display_idx =
                    layout.display_offset_for_content_point(point(desired_x, target_y));
                let mut resolved = self.display_to_content_offset(display_idx);
                // GPUI maps soft-wrap boundary offsets to the end of the preceding visual row;
                // advance one additional visual row so pressing Down from col 0 never traps the caret.
                if resolved <= cursor && cursor < self.content.len() {
                    if target_y + layout.line_height <= layout.total_height {
                        target_y += layout.line_height;
                        display_idx =
                            layout.display_offset_for_content_point(point(desired_x, target_y));
                        resolved = self.display_to_content_offset(display_idx);
                    } else {
                        resolved = self.content.len();
                    }
                }
                resolved
            }
        } else {
            self.logical_vertical_target(cursor, direction)
        };

        if extend_selection {
            self.select_to(target, cx);
        } else {
            self.move_to(target, cx);
        }
    }

    fn logical_vertical_target(&self, cursor: usize, direction: i32) -> usize {
        let cur_start = utf16::line_start_offset(&self.content, cursor);
        let col_graphemes = self
            .content
            .get(cur_start..cursor)
            .map_or(0, |s| s.graphemes(true).count());

        if direction < 0 {
            if cur_start == 0 {
                return 0;
            }
            let prev_end = cur_start.saturating_sub(1);
            let prev_start = utf16::line_start_offset(&self.content, prev_end);
            advance_graphemes_in_slice(&self.content, prev_start, prev_end, col_graphemes)
        } else {
            let cur_end = utf16::line_end_offset(&self.content, cursor);
            if cur_end >= self.content.len() {
                return self.content.len();
            }
            let next_start = (cur_end + 1).min(self.content.len());
            let next_end = utf16::line_end_offset(&self.content, next_start);
            advance_graphemes_in_slice(&self.content, next_start, next_end, col_graphemes)
        }
    }

    fn delete_range(&mut self, range: Range<usize>, cx: &mut Context<Self>) {
        if range.is_empty() {
            return;
        }
        self.replace_byte_range(range, "", cx);
    }

    fn handle_backspace(&mut self, mods: gpui::Modifiers, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            let range = self.selected_range.clone();
            self.delete_range(range, cx);
            return;
        }
        let cursor = self.cursor_byte_offset();
        if cursor == 0 {
            return;
        }
        let start = if mods.platform {
            utf16::line_start_offset(&self.content, cursor)
        } else if mods.alt {
            utf16::prev_word_boundary(&self.content, cursor)
        } else {
            utf16::prev_grapheme_boundary(&self.content, cursor)
        };
        self.delete_range(start..cursor, cx);
    }

    fn handle_forward_delete(&mut self, mods: gpui::Modifiers, cx: &mut Context<Self>) {
        if !self.selected_range.is_empty() {
            let range = self.selected_range.clone();
            self.delete_range(range, cx);
            return;
        }
        let cursor = self.cursor_byte_offset();
        if cursor >= self.content.len() {
            return;
        }
        let end = if mods.platform {
            utf16::line_end_offset(&self.content, cursor)
        } else if mods.alt {
            utf16::next_word_boundary(&self.content, cursor)
        } else {
            utf16::next_grapheme_boundary(&self.content, cursor)
        };
        self.delete_range(cursor..end, cx);
    }

    fn handle_paste(&mut self, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };

        // Check for clipboard image payloads FIRST so Cmd+V on screenshots emits PasteImage.
        if let Some(image) = item.entries().iter().find_map(|entry| match entry {
            ClipboardEntry::Image(img) if !img.bytes.is_empty() => Some(img),
            _ => None,
        }) {
            let media_type = image.format.mime_type().to_owned();
            let ext = image_extension(image.format);
            self.clipboard_image_seq = self.clipboard_image_seq.saturating_add(1);
            let suggested_name = format!("clipboard-{}.{ext}", self.clipboard_image_seq);
            cx.emit(TextEditorEvent::PasteImage(ClipboardImageData {
                media_type,
                bytes: image.bytes.clone(),
                suggested_name,
            }));
            return;
        }

        if let Some(text) = item.text() {
            self.insert_text(&text, cx);
        }
    }

    fn handle_copy(&self, cx: &mut Context<Self>) {
        if self.options.masked || self.selected_range.is_empty() {
            return;
        }
        if let Some(selected) = self.content.get(self.selected_range.clone()) {
            cx.write_to_clipboard(ClipboardItem::new_string(selected.to_owned()));
        }
    }

    fn handle_cut(&mut self, cx: &mut Context<Self>) {
        if self.options.masked || self.selected_range.is_empty() {
            return;
        }
        self.handle_copy(cx);
        let range = self.selected_range.clone();
        self.delete_range(range, cx);
    }

    fn handle_cmd_shortcut(
        &mut self,
        key: &str,
        mods: gpui::Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if mods.control && key.eq_ignore_ascii_case("space") {
            window.show_character_palette();
            return true;
        }
        if mods.control || mods.alt {
            return false;
        }

        if key.eq_ignore_ascii_case("a") && !mods.shift {
            self.selected_range = 0..self.content.len();
            self.selection_reversed = false;
            self.preferred_x = None;
            self.last_edit_kind = LastEditKind::Other;
            cx.emit(TextEditorEvent::CursorMoved {
                byte_offset: self.content.len(),
            });
            cx.notify();
            return true;
        }
        if key.eq_ignore_ascii_case("c") && !mods.shift {
            if self.options.masked {
                return true;
            }
            if self.selected_range.is_empty() {
                // Allow Cmd+C to propagate to read-only selectable chat/code text when the
                // editor itself has no active selection.
                return false;
            }
            self.handle_copy(cx);
            return true;
        }
        if key.eq_ignore_ascii_case("x") && !mods.shift {
            self.handle_cut(cx);
            return true;
        }
        if key.eq_ignore_ascii_case("v") && !mods.shift {
            self.handle_paste(cx);
            return true;
        }
        if key.eq_ignore_ascii_case("z") {
            if mods.shift {
                self.redo(cx);
            } else {
                self.undo(cx);
            }
            return true;
        }
        false
    }

    fn handle_control_shortcut(
        &mut self,
        key: &str,
        mods: gpui::Modifiers,
        cx: &mut Context<Self>,
    ) -> bool {
        if mods.platform || mods.alt {
            return false;
        }
        let cursor = self.cursor_byte_offset();
        if key.eq_ignore_ascii_case("a") {
            let target = utf16::line_start_offset(&self.content, cursor);
            self.preferred_x = None;
            if mods.shift {
                self.select_to(target, cx);
            } else {
                self.move_to(target, cx);
            }
            return true;
        }
        if key.eq_ignore_ascii_case("e") {
            let target = utf16::line_end_offset(&self.content, cursor);
            self.preferred_x = None;
            if mods.shift {
                self.select_to(target, cx);
            } else {
                self.move_to(target, cx);
            }
            return true;
        }
        if key.eq_ignore_ascii_case("k") && !mods.shift {
            let end = utf16::line_end_offset(&self.content, cursor);
            if end > cursor {
                self.delete_range(cursor..end, cx);
            } else if cursor < self.content.len() {
                let next = utf16::next_grapheme_boundary(&self.content, cursor);
                self.delete_range(cursor..next, cx);
            }
            return true;
        }
        if key.eq_ignore_ascii_case("h") && !mods.shift {
            self.handle_backspace(gpui::Modifiers::none(), cx);
            return true;
        }
        if key.eq_ignore_ascii_case("d") && !mods.shift {
            self.handle_forward_delete(gpui::Modifiers::none(), cx);
            return true;
        }
        if key.eq_ignore_ascii_case("u") && !mods.shift {
            if self.selected_range.is_empty() {
                let start = utf16::line_start_offset(&self.content, cursor);
                if cursor > start {
                    self.delete_range(start..cursor, cx);
                }
            } else {
                let range = self.selected_range.clone();
                self.delete_range(range, cx);
            }
            return true;
        }
        if key.eq_ignore_ascii_case("w") && !mods.shift {
            if self.selected_range.is_empty() {
                if cursor > 0 {
                    let start = utf16::prev_word_boundary(&self.content, cursor);
                    self.delete_range(start..cursor, cx);
                }
            } else {
                let range = self.selected_range.clone();
                self.delete_range(range, cx);
            }
            return true;
        }
        false
    }

    fn move_or_select(&mut self, target: usize, extend: bool, cx: &mut Context<Self>) {
        self.preferred_x = None;
        if extend {
            self.select_to(target, cx);
        } else {
            self.move_to(target, cx);
        }
    }

    fn handle_navigation_key(
        &mut self,
        key: &str,
        mods: gpui::Modifiers,
        cx: &mut Context<Self>,
    ) -> bool {
        let cursor = self.cursor_byte_offset();
        match key {
            "left" => {
                let target = if mods.platform {
                    utf16::line_start_offset(&self.content, cursor)
                } else if mods.alt {
                    utf16::prev_word_boundary(&self.content, cursor)
                } else if !mods.shift && !self.selected_range.is_empty() {
                    self.selected_range.start
                } else {
                    utf16::prev_grapheme_boundary(&self.content, cursor)
                };
                self.move_or_select(target, mods.shift, cx);
                true
            }
            "right" => {
                let target = if mods.platform {
                    utf16::line_end_offset(&self.content, cursor)
                } else if mods.alt {
                    utf16::next_word_boundary(&self.content, cursor)
                } else if !mods.shift && !self.selected_range.is_empty() {
                    self.selected_range.end
                } else {
                    utf16::next_grapheme_boundary(&self.content, cursor)
                };
                self.move_or_select(target, mods.shift, cx);
                true
            }
            "up" => {
                if mods.platform {
                    self.move_or_select(0, mods.shift, cx);
                } else if mods.alt {
                    let target = utf16::prev_paragraph_boundary(&self.content, cursor);
                    self.move_or_select(target, mods.shift, cx);
                } else {
                    self.move_vertical(-1, mods.shift, cx);
                }
                true
            }
            "down" => {
                if mods.platform {
                    self.move_or_select(self.content.len(), mods.shift, cx);
                } else if mods.alt {
                    let target = utf16::next_paragraph_boundary(&self.content, cursor);
                    self.move_or_select(target, mods.shift, cx);
                } else {
                    self.move_vertical(1, mods.shift, cx);
                }
                true
            }
            "home" => {
                let target = if mods.platform {
                    0
                } else {
                    utf16::line_start_offset(&self.content, cursor)
                };
                self.move_or_select(target, mods.shift, cx);
                true
            }
            "end" => {
                let target = if mods.platform {
                    self.content.len()
                } else {
                    utf16::line_end_offset(&self.content, cursor)
                };
                self.move_or_select(target, mods.shift, cx);
                true
            }
            _ => false,
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &event.keystroke;
        let mods = ks.modifiers;
        let key = ks.key.as_str();

        // CRITICAL macOS IME GUARD: never intercept Enter, Escape, Backspace, Delete, arrows, or
        // destructive Cmd/Ctrl editing shortcuts while an IME preedit session (`marked_range`) is
        // active, and stop propagation so ancestor views do not trigger shortcuts mid-composition.
        if self.is_composing() {
            let block_cmd = mods.platform
                && !mods.control
                && !mods.alt
                && matches!(
                    key.to_ascii_lowercase().as_str(),
                    "a" | "c" | "v" | "x" | "z"
                );
            let block_ctrl = mods.control
                && !mods.platform
                && !mods.alt
                && matches!(
                    key.to_ascii_lowercase().as_str(),
                    "a" | "d" | "e" | "h" | "k" | "u" | "w"
                );
            if block_cmd
                || block_ctrl
                || matches!(
                    key,
                    "enter"
                        | "escape"
                        | "backspace"
                        | "delete"
                        | "left"
                        | "right"
                        | "up"
                        | "down"
                        | "home"
                        | "end"
                        | "tab"
                )
            {
                cx.stop_propagation();
            }
            return;
        }

        if mods.platform && self.handle_cmd_shortcut(key, mods, window, cx) {
            cx.stop_propagation();
            return;
        }

        if mods.control {
            if self.handle_control_shortcut(key, mods, cx) {
                cx.stop_propagation();
            }
            // Let unhandled Ctrl combos (such as macOS Ctrl+Left/Right Spaces switching) pass through.
            return;
        }

        match key {
            "enter" if !mods.platform && !mods.alt => {
                if mods.shift {
                    if matches!(self.mode, TextEditorMode::Multiline { .. }) {
                        self.insert_text("\n", cx);
                    }
                } else {
                    cx.emit(TextEditorEvent::Submit);
                }
                cx.stop_propagation();
            }
            "escape" if !mods.platform && !mods.alt && !mods.shift => {
                cx.emit(TextEditorEvent::Cancel);
                cx.stop_propagation();
            }
            "backspace" => {
                self.handle_backspace(mods, cx);
                cx.stop_propagation();
            }
            "delete" => {
                self.handle_forward_delete(mods, cx);
                cx.stop_propagation();
            }
            _ => {
                if self.handle_navigation_key(key, mods, cx) {
                    cx.stop_propagation();
                }
            }
        }
    }

    fn byte_offset_for_point(&self, position: Point<Pixels>) -> usize {
        if self.content.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(layout)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return self.content.len();
        };

        let content_point = point(
            position.x - bounds.left() + self.scroll_x,
            position.y - bounds.top() + self.scroll_y,
        );
        let display_offset = layout.display_offset_for_content_point(content_point);
        self.display_to_content_offset(display_offset)
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle);
        let _ = self.clear_marked_range_for_commit(cx);
        self.preferred_x = None;
        self.last_edit_kind = LastEditKind::Other;

        let offset = self.byte_offset_for_point(event.position);
        if event.click_count >= 3 {
            let start = utf16::line_start_offset(&self.content, offset);
            let end = utf16::line_end_offset(&self.content, offset);
            let anchor = start..end;
            self.drag_state = DragState::SelectingLines {
                anchor_range: anchor.clone(),
            };
            self.selected_range = anchor;
            self.selection_reversed = false;
            cx.emit(TextEditorEvent::CursorMoved { byte_offset: end });
            cx.notify();
        } else if event.click_count == 2 {
            let anchor = utf16::word_range_at(&self.content, offset);
            let end = anchor.end;
            self.drag_state = DragState::SelectingWords {
                anchor_range: anchor.clone(),
            };
            self.selected_range = anchor;
            self.selection_reversed = false;
            cx.emit(TextEditorEvent::CursorMoved { byte_offset: end });
            cx.notify();
        } else {
            self.drag_state = DragState::SelectingChars;
            if event.modifiers.shift {
                self.select_to(offset, cx);
            } else {
                self.move_to(offset, cx);
            }
        }
        cx.stop_propagation();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.drag_state, DragState::Idle) {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.drag_state = DragState::Idle;
            return;
        }
        let offset = self.byte_offset_for_point(event.position);
        match self.drag_state.clone() {
            DragState::Idle => {}
            DragState::SelectingChars => {
                self.select_to(offset, cx);
            }
            DragState::SelectingWords { anchor_range } => {
                let current = utf16::word_range_at(&self.content, offset);
                let (start, end, reversed) = if current.start < anchor_range.start {
                    (current.start, anchor_range.end, true)
                } else {
                    (anchor_range.start, current.end.max(anchor_range.end), false)
                };
                self.set_drag_selection(start..end, reversed, cx);
            }
            DragState::SelectingLines { anchor_range } => {
                let line_start = utf16::line_start_offset(&self.content, offset);
                let line_end = utf16::line_end_offset(&self.content, offset);
                let (start, end, reversed) = if line_start < anchor_range.start {
                    (line_start, anchor_range.end, true)
                } else {
                    (anchor_range.start, line_end.max(anchor_range.end), false)
                };
                self.set_drag_selection(start..end, reversed, cx);
            }
        }
    }

    fn on_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.drag_state = DragState::Idle;
    }

    fn on_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(bounds), Some(layout)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return;
        };

        let delta = event.delta.pixel_delta(self.last_line_height);
        match self.mode {
            TextEditorMode::Multiline { .. } => {
                let max_scroll_y = (layout.total_height - bounds.size.height).max(px(0.0));
                if max_scroll_y <= px(0.0) {
                    return;
                }
                let next_y = (self.scroll_y - delta.y).clamp(px(0.0), max_scroll_y);
                if next_y != self.scroll_y {
                    self.scroll_y = next_y;
                    self.scroll_to_cursor_pending = false;
                    cx.stop_propagation();
                    cx.notify();
                }
            }
            TextEditorMode::SingleLine => {
                let max_scroll_x =
                    (layout.max_line_width - bounds.size.width + px(CARET_WIDTH)).max(px(0.0));
                if max_scroll_x <= px(0.0) {
                    return;
                }
                let next_x = (self.scroll_x - delta.x).clamp(px(0.0), max_scroll_x);
                if next_x != self.scroll_x {
                    self.scroll_x = next_x;
                    self.scroll_to_cursor_pending = false;
                    cx.stop_propagation();
                    cx.notify();
                }
            }
        }
    }

    fn ensure_focus_subscriptions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus_subscriptions.is_empty() {
            return;
        }

        let handle = self.focus_handle.clone();
        self.focus_subscriptions
            .push(cx.on_focus(&handle, window, |this, _window, cx| {
                if this.focus_state != FocusState::Focused {
                    this.focus_state = FocusState::Focused;
                    cx.emit(TextEditorEvent::Focus);
                    cx.notify();
                }
            }));
        self.focus_subscriptions
            .push(cx.on_blur(&handle, window, |this, _window, cx| {
                if this.focus_state != FocusState::Blurred {
                    this.focus_state = FocusState::Blurred;
                    this.drag_state = DragState::Idle;
                    this.last_edit_kind = LastEditKind::Other;
                    let _ = this.clear_marked_range_for_commit(cx);
                    cx.emit(TextEditorEvent::Blur);
                    cx.notify();
                }
            }));

        if self.focus_handle.is_focused(window) && self.focus_state != FocusState::Focused {
            self.focus_state = FocusState::Focused;
            cx.defer_in(window, |_this, _window, cx| {
                cx.emit(TextEditorEvent::Focus);
            });
        }
    }

    fn build_text_runs(
        &self,
        display_text: &str,
        style: &gpui::TextStyle,
        theme: &MedalTheme,
    ) -> Vec<TextRun> {
        let is_placeholder = self.content.is_empty();
        let text_color = if is_placeholder {
            theme.text_muted
        } else {
            theme.text_primary
        };

        let base_run = TextRun {
            len: display_text.len(),
            font: style.font(),
            color: text_color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };

        if is_placeholder {
            return vec![base_run];
        }

        let Some(marked) = self.marked_range.as_ref() else {
            return vec![base_run];
        };

        let m_start = self
            .content_to_display_offset(marked.start)
            .min(display_text.len());
        let m_end = self
            .content_to_display_offset(marked.end)
            .clamp(m_start, display_text.len());

        if m_start == m_end {
            return vec![base_run];
        }

        [
            TextRun {
                len: m_start,
                ..base_run.clone()
            },
            TextRun {
                len: m_end - m_start,
                underline: Some(UnderlineStyle {
                    color: Some(theme.ime_underline),
                    thickness: px(1.5),
                    wavy: false,
                }),
                ..base_run.clone()
            },
            TextRun {
                len: display_text.len() - m_end,
                ..base_run
            },
        ]
        .into_iter()
        .filter(|run| run.len > 0)
        .collect()
    }

    fn shape_editor_layout(
        &self,
        wrap_width: Option<Pixels>,
        line_height: Pixels,
        text_style: &gpui::TextStyle,
        theme: &MedalTheme,
        window: &Window,
    ) -> EditorLayout {
        #[cfg(test)]
        self.shape_calls
            .set(self.shape_calls.get().saturating_add(1));

        let font_size = text_style.font_size.to_pixels(window.rem_size());
        let display_text = self.display_text();
        let is_placeholder = self.content.is_empty();
        let runs = self.build_text_runs(&display_text, text_style, theme);

        let effective_wrap = normalize_wrap_width(self.mode, wrap_width);

        let shaped_lines = window
            .text_system()
            .shape_text(display_text, font_size, &runs, effective_wrap, None)
            .unwrap_or_default();

        let mut lines = Vec::with_capacity(shaped_lines.len().max(1));
        let mut byte_cursor = 0usize;
        let mut y_cursor = px(0.0);
        let mut max_line_width = px(0.0);

        for wrapped in shaped_lines {
            let byte_len = wrapped.len();
            let line_size = wrapped.size(line_height);
            max_line_width = max_line_width.max(wrapped.unwrapped_layout.width);
            lines.push(LaidOutLine {
                display_byte_start: byte_cursor,
                display_byte_end: byte_cursor + byte_len,
                y_offset: y_cursor,
                wrapped,
            });
            byte_cursor += byte_len + 1; // +1 skips the '\n' delimiter
            y_cursor += line_size.height;
        }

        let total_height = y_cursor.max(line_height);

        EditorLayout {
            lines,
            line_height,
            font_size,
            total_height,
            max_line_width,
            is_placeholder,
        }
    }

    fn compute_scroll_offsets(
        &self,
        layout: &EditorLayout,
        bounds: Bounds<Pixels>,
        caret_pos: Point<Pixels>,
    ) -> (Pixels, Pixels) {
        let mut scroll_x = self.scroll_x;
        let mut scroll_y = self.scroll_y;

        match self.mode {
            TextEditorMode::Multiline { .. } => {
                scroll_x = px(0.0);
                let max_scroll_y = (layout.total_height - bounds.size.height).max(px(0.0));
                scroll_y = scroll_y.clamp(px(0.0), max_scroll_y);

                if self.scroll_to_cursor_pending {
                    if caret_pos.y < scroll_y {
                        scroll_y = caret_pos.y;
                    } else if caret_pos.y + layout.line_height > scroll_y + bounds.size.height {
                        scroll_y =
                            (caret_pos.y + layout.line_height - bounds.size.height).max(px(0.0));
                    }
                    scroll_y = scroll_y.clamp(px(0.0), max_scroll_y);
                }
            }
            TextEditorMode::SingleLine => {
                scroll_y = px(0.0);
                let max_scroll_x =
                    (layout.max_line_width - bounds.size.width + px(CARET_WIDTH)).max(px(0.0));
                scroll_x = scroll_x.clamp(px(0.0), max_scroll_x);

                if self.scroll_to_cursor_pending {
                    let caret_right = caret_pos.x + px(CARET_WIDTH);
                    if caret_pos.x < scroll_x {
                        scroll_x = caret_pos.x;
                    } else if caret_right > scroll_x + bounds.size.width {
                        scroll_x = (caret_right - bounds.size.width).max(px(0.0));
                    }
                    scroll_x = scroll_x.clamp(px(0.0), max_scroll_x);
                }
            }
        }

        (scroll_x, scroll_y)
    }
}

impl EntityInputHandler for TextEditor {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = utf16::range_from_utf16(&self.content, &range_utf16);
        *adjusted_range = Some(utf16::range_to_utf16(&self.content, &range));
        let slice = self.content.get(range)?;
        if self.options.masked {
            // Never expose raw secrets (API keys) to macOS NSTextInputClient / IMEs, while
            // preserving exact UTF-16 code-unit length alignment with `selected_text_range`.
            return Some("•".repeat(slice.encode_utf16().count()));
        }
        Some(slice.to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: utf16::range_to_utf16(&self.content, &self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| utf16::range_to_utf16(&self.content, range))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if self.marked_range.take().is_some() {
            self.last_edit_kind = LastEditKind::Other;
            self.bump_edit_rev();
            cx.notify();
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_composing = self.marked_range.is_some();
        let range = range_utf16
            .as_ref()
            .map(|r| utf16::range_from_utf16(&self.content, r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());

        let sanitized = self.sanitize_input(new_text);
        if range.is_empty() && sanitized.is_empty() && !was_composing {
            return;
        }

        // Coalesce contiguous interactive single-grapheme typing into word-level undo chunks
        // (merging trailing spaces with the preceding word and starting a new undo snapshot at
        // the beginning of each word), while preserving pre-composition snapshots when committing
        // an IME phrase.
        let single_inline_grapheme = !was_composing
            && range.is_empty()
            && !sanitized.is_empty()
            && !sanitized.contains('\n')
            && sanitized.graphemes(true).count() == 1;

        let new_cursor = range.start + sanitized.len();
        let next_edit_kind = if single_inline_grapheme {
            let is_ws = sanitized.chars().all(char::is_whitespace);
            let should_coalesce = match self.last_edit_kind {
                LastEditKind::TypingWord { cursor_end } => cursor_end == range.start,
                LastEditKind::TypingWhitespace { cursor_end } => is_ws && cursor_end == range.start,
                LastEditKind::Other => false,
            };
            if should_coalesce {
                self.redo_stack.clear();
            } else {
                self.push_undo_snapshot();
            }
            if is_ws {
                LastEditKind::TypingWhitespace {
                    cursor_end: new_cursor,
                }
            } else {
                LastEditKind::TypingWord {
                    cursor_end: new_cursor,
                }
            }
        } else {
            if !was_composing {
                self.push_undo_snapshot();
            }
            LastEditKind::Other
        };

        self.content.replace_range(range.clone(), &sanitized);
        self.selected_range = new_cursor..new_cursor;
        self.selection_reversed = false;
        self.marked_range = None;
        self.preferred_x = None;
        self.scroll_to_cursor_pending = true;
        self.last_edit_kind = next_edit_kind;
        self.bump_edit_rev();

        cx.emit(TextEditorEvent::Change(self.content.clone()));
        cx.emit(TextEditorEvent::CursorMoved {
            byte_offset: new_cursor,
        });
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_composing = self.marked_range.is_some();
        let range = range_utf16
            .as_ref()
            .map(|r| utf16::range_from_utf16(&self.content, r))
            .or_else(|| self.marked_range.clone())
            .unwrap_or_else(|| self.selected_range.clone());

        let sanitized = self.sanitize_input(new_text);

        if !was_composing {
            self.push_undo_snapshot();
        }

        self.content.replace_range(range.clone(), &sanitized);

        if sanitized.is_empty() {
            self.marked_range = None;
            if was_composing
                && self
                    .undo_stack
                    .back()
                    .is_some_and(|snap| snap.content == self.content)
            {
                let _ = self.undo_stack.pop_back();
            }
        } else {
            self.marked_range = Some(range.start..(range.start + sanitized.len()));
        }

        // Per AppKit `setMarkedText:selectedRange:replacementRange:`, `new_selected_range_utf16`
        // is relative to the beginning of `new_text` (not the whole document).
        self.selected_range = new_selected_range_utf16.as_ref().map_or_else(
            || {
                let end = range.start + sanitized.len();
                end..end
            },
            |rel_utf16| {
                let rel = utf16::range_from_utf16(&sanitized, rel_utf16);
                (range.start + rel.start)..(range.start + rel.end)
            },
        );
        self.selection_reversed = false;
        self.preferred_x = None;
        self.scroll_to_cursor_pending = true;
        self.last_edit_kind = LastEditKind::Other;
        self.bump_edit_rev();

        cx.emit(TextEditorEvent::Change(self.content.clone()));
        cx.emit(TextEditorEvent::CursorMoved {
            byte_offset: self.cursor_byte_offset(),
        });
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = utf16::range_from_utf16(&self.content, &range_utf16);
        let theme = cx
            .try_global::<MedalTheme>()
            .copied()
            .unwrap_or_else(MedalTheme::dark);
        let mut text_style = window.text_style();
        text_style.font_family = MedalTheme::ui_font();
        let resolved_font_size = self
            .last_layout
            .as_ref()
            .map_or_else(MedalTheme::text_md, |layout| layout.font_size);
        text_style.font_size = resolved_font_size.into();
        let font_size = text_style.font_size.to_pixels(window.rem_size());
        let wrap = normalize_wrap_width(self.mode, Some(element_bounds.size.width));
        let key = self.layout_key(wrap, self.last_line_height, font_size, theme.is_dark);

        let layout = if let Some(cached) = self.cached_layout(key) {
            cached
        } else {
            let shaped = Rc::new(self.shape_editor_layout(
                wrap,
                self.last_line_height,
                &text_style,
                &theme,
                window,
            ));
            self.layout_cache = Some((key, Rc::clone(&shaped)));
            self.last_layout = Some(Rc::clone(&shaped));
            shaped
        };

        let start_display = self.content_to_display_offset(range.start);
        let end_display = self.content_to_display_offset(range.end);
        let start_pos = layout.position_for_display_offset(start_display);
        let end_pos = layout.position_for_display_offset(end_display);

        let top = (element_bounds.top() + start_pos.y - self.scroll_y)
            .clamp(element_bounds.top(), element_bounds.bottom());
        let bottom = (top + layout.line_height).min(element_bounds.bottom());
        let left = (element_bounds.left() + start_pos.x - self.scroll_x)
            .clamp(element_bounds.left(), element_bounds.right());
        let right = if end_pos.y == start_pos.y {
            (element_bounds.left() + end_pos.x - self.scroll_x)
                .max(left + px(CARET_WIDTH))
                .min(element_bounds.right())
        } else {
            element_bounds.right()
        };

        Some(Bounds::from_corners(point(left, top), point(right, bottom)))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let bounds = self.last_bounds?;
        if !bounds.contains(&point) {
            return None;
        }
        let utf8_offset = self.byte_offset_for_point(point);
        Some(utf16::offset_to_utf16(&self.content, utf8_offset))
    }
}

/// Custom GPUI [`Element`] responsible for measuring, shaping, laying out, painting, and
/// registering [`ElementInputHandler`] for [`TextEditor`].
struct TextEditorElement {
    editor: Entity<TextEditor>,
    theme: MedalTheme,
}

type CachedEditorLayout = (EditorLayoutKey, Rc<EditorLayout>);
type MeasuredLayoutSlot = Rc<RefCell<Option<CachedEditorLayout>>>;

struct RequestLayoutState {
    measured_layout: MeasuredLayoutSlot,
    line_height: Pixels,
}

struct PrepaintState {
    layout: Option<CachedEditorLayout>,
    selection_quads: Vec<PaintQuad>,
    caret_quad: Option<PaintQuad>,
    scroll_x: Pixels,
    scroll_y: Pixels,
}

impl IntoElement for TextEditorElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for TextEditorElement {
    type RequestLayoutState = RequestLayoutState;
    type PrepaintState = PrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let line_height = window.line_height();
        let mode = self.editor.read(cx).mode;
        let measured_layout: MeasuredLayoutSlot = Rc::new(RefCell::new(None));

        let mut style = Style::default();
        style.size.width = relative(1.0).into();

        let layout_id = match mode {
            TextEditorMode::SingleLine => {
                style.size.height = line_height.into();
                window.request_layout(style, [], cx)
            }
            TextEditorMode::Multiline { min_rows, max_rows } => {
                let editor = self.editor.clone();
                let theme = self.theme;
                let slot = measured_layout.clone();
                // Capture the active Div text style BEFORE Taffy invokes the measure closure
                // (GPUI pops `text_style_stack` after `request_layout` returns).
                let captured_text_style = window.text_style();
                let font_size = captured_text_style.font_size.to_pixels(window.rem_size());

                window.request_measured_layout(
                    style,
                    move |known_dimensions, available_space, window, cx| {
                        let width = known_dimensions.width.or(match available_space.width {
                            AvailableSpace::Definite(w) => Some(w),
                            AvailableSpace::MinContent | AvailableSpace::MaxContent => None,
                        });
                        let ed = editor.read(cx);
                        let key = ed.layout_key(width, line_height, font_size, theme.is_dark);

                        let shaped = if let Some(cached) = ed.cached_layout(key) {
                            cached
                        } else if let Some(cached) = slot
                            .borrow()
                            .as_ref()
                            .and_then(|(k, layout)| (*k == key).then(|| Rc::clone(layout)))
                        {
                            cached
                        } else {
                            let fresh = Rc::new(ed.shape_editor_layout(
                                width,
                                line_height,
                                &captured_text_style,
                                &theme,
                                window,
                            ));
                            *slot.borrow_mut() = Some((key, Rc::clone(&fresh)));
                            fresh
                        };

                        let visible_rows = shaped.total_visual_rows().clamp(min_rows, max_rows);
                        let height = known_dimensions
                            .height
                            .unwrap_or_else(|| line_height * u32_to_f32(visible_rows));
                        size(width.unwrap_or(px(0.0)), height)
                    },
                )
            }
        };

        (
            layout_id,
            RequestLayoutState {
                measured_layout,
                line_height,
            },
        )
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let editor = self.editor.read(cx);
        let line_height = request_layout.line_height;
        let text_style = window.text_style();
        let font_size = text_style.font_size.to_pixels(window.rem_size());
        let expected_wrap = normalize_wrap_width(editor.mode, Some(bounds.size.width));
        let key = editor.layout_key(expected_wrap, line_height, font_size, self.theme.is_dark);

        let layout = if let Some(cached) = editor.cached_layout(key) {
            cached
        } else if let Some((slot_key, existing)) =
            request_layout.measured_layout.borrow_mut().take()
            && slot_key == key
        {
            existing
        } else {
            Rc::new(editor.shape_editor_layout(
                expected_wrap,
                line_height,
                &text_style,
                &self.theme,
                window,
            ))
        };

        let cursor_display = editor.content_to_display_offset(editor.cursor_byte_offset());
        let caret_pos = layout.position_for_display_offset(cursor_display);
        let (scroll_x, scroll_y) = editor.compute_scroll_offsets(&layout, bounds, caret_pos);

        let selection_quads = if editor.selected_range.is_empty() {
            Vec::new()
        } else {
            let sel_start = editor.content_to_display_offset(editor.selected_range.start);
            let sel_end = editor.content_to_display_offset(editor.selected_range.end);
            layout.selection_quads(
                sel_start..sel_end,
                bounds,
                scroll_x,
                scroll_y,
                self.theme.selection_bg,
            )
        };

        let caret_quad = if editor.selected_range.is_empty() {
            let max_caret_x = (bounds.right() - px(CARET_WIDTH)).max(bounds.left());
            let caret_x = (bounds.left() + caret_pos.x - scroll_x).min(max_caret_x);
            let caret_y = bounds.top() + caret_pos.y - scroll_y;
            Some(fill(
                Bounds::new(
                    point(caret_x, caret_y),
                    size(px(CARET_WIDTH), layout.line_height),
                ),
                self.theme.cursor,
            ))
        } else {
            None
        };

        PrepaintState {
            layout: Some((key, layout)),
            selection_quads,
            caret_quad,
            scroll_x,
            scroll_y,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let focus_handle = self.editor.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.editor.clone()),
            cx,
        );

        let scroll_x = prepaint.scroll_x;
        let scroll_y = prepaint.scroll_y;
        let is_focused = focus_handle.is_focused(window);
        let Some((layout_key, layout)) = prepaint.layout.take() else {
            return;
        };

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for quad in prepaint.selection_quads.drain(..) {
                window.paint_quad(quad);
            }

            for line in &layout.lines {
                let origin = point(
                    bounds.left() - scroll_x,
                    bounds.top() + line.y_offset - scroll_y,
                );
                let _ = line.wrapped.paint(
                    origin,
                    layout.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }

            if is_focused && let Some(caret) = prepaint.caret_quad.take() {
                window.paint_quad(caret);
            }
        });

        let line_height = request_layout.line_height;
        self.editor.update(cx, |editor, _cx| {
            editor.layout_cache = Some((layout_key, Rc::clone(&layout)));
            editor.last_layout = Some(layout);
            editor.last_bounds = Some(bounds);
            editor.last_line_height = line_height;
            editor.scroll_x = scroll_x;
            editor.scroll_y = scroll_y;
            editor.scroll_to_cursor_pending = false;
        });
    }
}

impl Render for TextEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.ensure_focus_subscriptions(window, cx);

        let theme = cx
            .try_global::<MedalTheme>()
            .copied()
            .unwrap_or_else(MedalTheme::dark);
        let is_focused = self.focus_handle.is_focused(window);

        let mut container = div()
            .w_full()
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .font_family(MedalTheme::ui_font())
            .text_size(MedalTheme::text_md())
            .line_height(px(DEFAULT_LINE_HEIGHT))
            .text_color(theme.text_primary)
            .overflow_hidden()
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_scroll_wheel(cx.listener(Self::on_scroll_wheel));

        if !self.options.borderless {
            container = container
                .px(px(10.0))
                .py(px(6.0))
                .rounded(MedalTheme::radius_md())
                .bg(theme.bg_input)
                .border_1()
                .border_color(if is_focused {
                    theme.border_focus
                } else {
                    theme.border
                });
        }

        container.child(TextEditorElement {
            editor: cx.entity(),
            theme,
        })
    }
}

fn normalize_wrap_width(mode: TextEditorMode, wrap_width: Option<Pixels>) -> Option<Pixels> {
    match mode {
        TextEditorMode::SingleLine => None,
        TextEditorMode::Multiline { .. } => wrap_width.filter(|w| *w > px(1.0)),
    }
}

fn pixels_to_bits(value: Pixels) -> u32 {
    f32::from(value).to_bits()
}

fn wrap_boundary_byte_index(wrapped: &WrappedLine, boundary: gpui::WrapBoundary) -> Option<usize> {
    wrapped
        .unwrapped_layout
        .runs
        .get(boundary.run_ix)
        .and_then(|run| run.glyphs.get(boundary.glyph_ix))
        .map(|glyph| glyph.index)
}

fn advance_graphemes_in_slice(
    text: &str,
    line_start: usize,
    line_end: usize,
    grapheme_col: usize,
) -> usize {
    let Some(slice) = text.get(line_start..line_end) else {
        return line_start.min(text.len());
    };
    let mut offset = line_start;
    for (idx, (_, g)) in slice.grapheme_indices(true).enumerate() {
        if idx >= grapheme_col {
            break;
        }
        offset += g.len();
    }
    offset.min(line_end)
}

const fn image_extension(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpg",
        ImageFormat::Webp => "webp",
        ImageFormat::Gif => "gif",
        ImageFormat::Svg => "svg",
        ImageFormat::Bmp => "bmp",
        ImageFormat::Tiff => "tiff",
    }
}

fn u32_to_f32(value: usize) -> f32 {
    let clamped = u16::try_from(value).unwrap_or(u16::MAX);
    f32::from(clamped)
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui::{
        ClipboardItem, Image, ImageFormat, Modifiers, MouseButton, MouseDownEvent, TestAppContext,
    };

    use super::*;

    fn setup_editor(
        mode: TextEditorMode,
        cx: &mut TestAppContext,
    ) -> (
        Entity<TextEditor>,
        Rc<RefCell<Vec<TextEditorEvent>>>,
        &mut gpui::VisualTestContext,
    ) {
        let events: Rc<RefCell<Vec<TextEditorEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = events.clone();

        let (editor, cx) = cx.add_window_view(|window, cx| {
            let editor = TextEditor::new(mode, "Placeholder", cx);
            let entity = cx.entity();
            cx.subscribe(
                &entity,
                move |_this, _emitter, ev: &TextEditorEvent, _cx| {
                    events_clone.borrow_mut().push(ev.clone());
                },
            )
            .detach();
            window.activate_window();
            window.focus(&editor.focus_handle());
            editor
        });

        cx.run_until_parked();
        (editor, events, cx)
    }

    #[gpui::test]
    fn ime_composition_lifecycle_and_enter_guard(cx: &mut TestAppContext) {
        let (editor, events, cx) = setup_editor(TextEditorMode::SingleLine, cx);

        // Start with existing ASCII + Emoji prefix so UTF-16 offsets differ from UTF-8 bytes
        editor.update(cx, |ed, cx| {
            ed.set_text("hi😀", cx);
        });
        events.borrow_mut().clear();

        // Caret is at byte 6 ("hi😀"), which is UTF-16 offset 4 (2 + 2 surrogate pair)
        editor.update_in(cx, |ed, window, cx| {
            let sel = ed.selected_text_range(false, window, cx).unwrap();
            assert_eq!(sel.range, 4..4);
            assert!(!ed.is_composing());

            // 1. macOS Pinyin begins preedit "ni'hao"
            ed.replace_and_mark_text_in_range(None, "ni'hao", Some(6..6), window, cx);
            assert!(ed.is_composing());
            assert_eq!(ed.text(), "hi😀ni'hao");
            assert_eq!(ed.marked_text_range(window, cx), Some(4..10));
            assert_eq!(
                ed.selected_text_range(false, window, cx).unwrap().range,
                10..10
            );

            // Sub-selection inside marked text is relative to `new_text`
            ed.replace_and_mark_text_in_range(None, "你好", Some(1..2), window, cx);
            assert_eq!(ed.text(), "hi😀你好");
            assert_eq!(ed.marked_text_range(window, cx), Some(4..6));
            assert_eq!(
                ed.selected_text_range(false, window, cx).unwrap().range,
                5..6
            );
            assert_eq!(ed.selected_byte_range(), 9..12); // "好"
        });

        // 2. CRITICAL: pressing Enter, Escape, Backspace, Left while composing MUST NOT submit,
        // cancel, or mutate the buffer.
        events.borrow_mut().clear();
        cx.simulate_keystrokes("enter escape backspace left");
        cx.run_until_parked();

        editor.read_with(cx, |ed, _cx| {
            assert!(ed.is_composing());
            assert_eq!(ed.text(), "hi😀你好");
        });
        assert!(
            !events
                .borrow()
                .iter()
                .any(|e| matches!(e, TextEditorEvent::Submit | TextEditorEvent::Cancel))
        );

        // 3. Commit composition via `replace_text_in_range`, then unmark/verify Enter now submits
        editor.update_in(cx, |ed, window, cx| {
            ed.replace_text_in_range(None, "你好世界", window, cx);
            assert!(!ed.is_composing());
            assert_eq!(ed.text(), "hi😀你好世界");
            assert_eq!(ed.marked_text_range(window, cx), None);

            // `text_for_range` returns accurate CJK + emoji slice and adjusted UTF-16 range
            let mut adjusted = None;
            let got = ed.text_for_range(2..6, &mut adjusted, window, cx).unwrap();
            assert_eq!(got, "😀你好");
            assert_eq!(adjusted, Some(2..6));
        });

        // 4. Verify `unmark_text` clears composition and allows Enter to emit Submit
        editor.update_in(cx, |ed, window, cx| {
            ed.replace_and_mark_text_in_range(None, "测试", Some(2..2), window, cx);
            assert!(ed.is_composing());
            ed.unmark_text(window, cx);
            assert!(!ed.is_composing());
        });

        events.borrow_mut().clear();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(events.borrow().contains(&TextEditorEvent::Submit));

        // 5. Undo reverts the committed CJK phrase in one step
        editor.update(cx, |ed, cx| {
            ed.undo(cx);
            assert_eq!(ed.text(), "hi😀你好世界");
            ed.undo(cx);
            assert_eq!(ed.text(), "hi😀");
        });
    }

    #[gpui::test]
    fn selection_delete_replace_and_replace_byte_range(cx: &mut TestAppContext) {
        let (editor, _events, cx) = setup_editor(
            TextEditorMode::Multiline {
                min_rows: 2,
                max_rows: 6,
            },
            cx,
        );

        // Programmatic @path autocomplete replacement
        editor.update(cx, |ed, cx| {
            ed.set_text("check @src/ma please", cx);
            ed.replace_byte_range(6..13, "@src/main.rs ", cx);
            assert_eq!(ed.text(), "check @src/main.rs  please");
            assert_eq!(ed.cursor_byte_offset(), 6 + "@src/main.rs ".len());
        });

        // Select all -> Backspace deletes entire buffer; Cmd+Z restores it
        cx.simulate_keystrokes("cmd-a backspace");
        cx.run_until_parked();
        editor.read_with(cx, |ed, _| assert_eq!(ed.text(), ""));

        cx.simulate_keystrokes("cmd-z");
        cx.run_until_parked();
        editor.read_with(cx, |ed, _| {
            assert_eq!(ed.text(), "check @src/main.rs  please");
        });

        // Redo with Cmd+Shift+Z
        cx.simulate_keystrokes("cmd-shift-z");
        cx.run_until_parked();
        editor.read_with(cx, |ed, _| assert_eq!(ed.text(), ""));

        // Undo back to autocomplete, then undo autocomplete itself
        cx.simulate_keystrokes("cmd-z cmd-z");
        cx.run_until_parked();
        editor.read_with(cx, |ed, _| assert_eq!(ed.text(), "check @src/ma please"));
    }

    #[gpui::test]
    fn multiline_shift_enter_and_single_line_paste_sanitization(cx: &mut TestAppContext) {
        let (multi, multi_events, vcx) = setup_editor(
            TextEditorMode::Multiline {
                min_rows: 1,
                max_rows: 4,
            },
            cx,
        );

        multi.update(vcx, |ed, cx| ed.insert_text("line1", cx));
        multi_events.borrow_mut().clear();

        // Shift+Enter inserts newline instead of submitting
        vcx.simulate_keystrokes("shift-enter");
        vcx.run_until_parked();
        multi.update(vcx, |ed, cx| ed.insert_text("line2", cx));
        multi.read_with(vcx, |ed, _| assert_eq!(ed.text(), "line1\nline2"));
        assert!(!multi_events.borrow().contains(&TextEditorEvent::Submit));

        // Plain Enter emits Submit
        vcx.simulate_keystrokes("enter");
        vcx.run_until_parked();
        assert!(multi_events.borrow().contains(&TextEditorEvent::Submit));

        // Clipboard image paste emits PasteImage first without mutating text
        let png_bytes = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
        vcx.write_to_clipboard(ClipboardItem::from(Image::from_bytes(
            ImageFormat::Png,
            png_bytes.clone(),
        )));
        multi_events.borrow_mut().clear();
        vcx.simulate_keystrokes("cmd-v");
        vcx.run_until_parked();
        let pasted = multi_events.borrow().iter().find_map(|ev| match ev {
            TextEditorEvent::PasteImage(img) => Some(img.clone()),
            _ => None,
        });
        let pasted = pasted.expect("expected PasteImage event on clipboard image paste");
        assert_eq!(pasted.media_type, "image/png");
        assert_eq!(pasted.bytes, png_bytes);
        assert_eq!(pasted.suggested_name, "clipboard-1.png");
        multi.read_with(vcx, |ed, _| assert_eq!(ed.text(), "line1\nline2"));
    }

    #[gpui::test]
    fn single_line_strips_newlines_and_masked_disables_copy(cx: &mut TestAppContext) {
        let (editor, _events, vcx) = setup_editor(TextEditorMode::SingleLine, cx);
        editor.update(vcx, |ed, cx| {
            ed.set_masked(true, cx);
            assert!(ed.is_masked());
        });

        // Paste multiline text into SingleLine -> newlines stripped
        vcx.write_to_clipboard(ClipboardItem::new_string("sk-secret\nline2\r\n".to_owned()));
        vcx.simulate_keystrokes("cmd-v");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(ed.text(), "sk-secretline2");
            assert_eq!(ed.display_text().as_ref(), "••••••••••••••");
            // Content <-> display byte offset mapping handles 3-byte bullets
            assert_eq!(ed.content_to_display_offset(3), 9);
            assert_eq!(ed.display_to_content_offset(9), 3);
        });

        // Cmd+A + Cmd+C must NOT overwrite clipboard when masked
        vcx.write_to_clipboard(ClipboardItem::new_string("untouched".to_owned()));
        vcx.simulate_keystrokes("cmd-a cmd-c");
        vcx.run_until_parked();
        assert_eq!(
            vcx.read_from_clipboard().and_then(|item| item.text()),
            Some("untouched".to_owned())
        );
    }

    #[gpui::test]
    fn word_and_line_deletion_and_undo_bound(cx: &mut TestAppContext) {
        let (editor, _events, vcx) = setup_editor(TextEditorMode::SingleLine, cx);

        editor.update(vcx, |ed, cx| {
            ed.set_text("alpha beta gamma", cx);
        });

        // Option+Backspace deletes last word
        vcx.simulate_keystrokes("alt-backspace");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| assert_eq!(ed.text(), "alpha beta "));

        // Cmd+Backspace deletes to line start
        vcx.simulate_keystrokes("cmd-backspace");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| assert_eq!(ed.text(), ""));

        // Bounded undo stack stays capped at MAX_UNDO_HISTORY
        editor.update(vcx, |ed, cx| {
            for _ in 0..150 {
                ed.insert_text("a", cx);
            }
            assert_eq!(ed.text().len(), 150);
            assert_eq!(ed.undo_stack.len(), MAX_UNDO_HISTORY);
        });
    }

    #[gpui::test]
    fn bounds_for_range_and_character_index_work_after_paint(cx: &mut TestAppContext) {
        let (editor, _events, vcx) = setup_editor(
            TextEditorMode::Multiline {
                min_rows: 2,
                max_rows: 5,
            },
            cx,
        );

        editor.update(vcx, |ed, cx| {
            ed.set_text("你好 world\nsecond 行😀", cx);
        });
        vcx.run_until_parked();

        editor.update_in(vcx, |ed, window, cx| {
            let bounds = ed.last_bounds.expect("editor painted bounds");
            let ime_rect = ed
                .bounds_for_range(0..2, bounds, window, cx)
                .expect("bounds for CJK range");
            assert!(ime_rect.size.width > px(0.0));
            assert!(ime_rect.size.height > px(0.0));
            assert!(ime_rect.top() >= bounds.top());

            // Hit-testing inside bounds returns a valid UTF-16 index
            let hit = ed.character_index_for_point(
                point(bounds.left() + px(4.0), bounds.top() + px(4.0)),
                window,
                cx,
            );
            assert!(hit.is_some());

            // Hit-testing outside bounds returns None
            let miss = ed.character_index_for_point(
                point(bounds.left() - px(50.0), bounds.top() - px(50.0)),
                window,
                cx,
            );
            assert_eq!(miss, None);
        });
    }

    #[gpui::test]
    fn escape_emits_cancel_and_focus_blur_events_fire(cx: &mut TestAppContext) {
        let (editor, events, vcx) = setup_editor(TextEditorMode::SingleLine, cx);

        assert!(events.borrow().contains(&TextEditorEvent::Focus));
        events.borrow_mut().clear();

        // Escape while not composing emits Cancel
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        assert!(events.borrow().contains(&TextEditorEvent::Cancel));

        // Blurring the window focus emits Blur
        events.borrow_mut().clear();
        vcx.update(|window, _cx| {
            window.blur();
        });
        vcx.run_until_parked();
        assert!(events.borrow().contains(&TextEditorEvent::Blur));

        // Re-focusing emits Focus again
        events.borrow_mut().clear();
        editor.update_in(vcx, |ed, window, cx| {
            ed.focus(window, cx);
        });
        vcx.run_until_parked();
        assert!(events.borrow().contains(&TextEditorEvent::Focus));
    }

    #[gpui::test]
    fn keyboard_navigation_selection_and_double_click_word_select(cx: &mut TestAppContext) {
        let (editor, _events, vcx) = setup_editor(
            TextEditorMode::Multiline {
                min_rows: 2,
                max_rows: 5,
            },
            cx,
        );

        editor.update(vcx, |ed, cx| {
            ed.set_text("hello world\n你好世界", cx);
        });
        vcx.run_until_parked();

        // Caret starts at end of line 2 ("hello world\n你好世界|")
        // Cmd+Left jumps to start of line 2
        vcx.simulate_keystrokes("cmd-left");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(ed.cursor_byte_offset(), "hello world\n".len());
        });

        // Shift+Right selects first CJK grapheme "你" (3 bytes)
        vcx.simulate_keystrokes("shift-right");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            let line2 = "hello world\n".len();
            assert_eq!(ed.selected_byte_range(), line2..(line2 + "你".len()));
        });

        // Up moves to line 1; Option+Right jumps to end of "hello" or "world"
        vcx.simulate_keystrokes("up cmd-left alt-right");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(ed.cursor_byte_offset(), "hello".len());
        });

        // Double-click near start of line 1 selects "hello"
        let click_pos = editor.read_with(vcx, |ed, _| {
            let bounds = ed.last_bounds.expect("painted bounds");
            point(bounds.left() + px(8.0), bounds.top() + px(8.0))
        });
        vcx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: click_pos,
            modifiers: Modifiers::none(),
            click_count: 2,
            first_mouse: false,
        });
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(&ed.text()[ed.selected_byte_range()], "hello");
        });
    }

    #[gpui::test]
    fn masked_editor_text_for_range_never_exposes_plaintext_secret(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler as _;

        let (editor, _events, vcx) = setup_editor(TextEditorMode::SingleLine, cx);
        editor.update(vcx, |ed, cx| {
            ed.set_masked(true, cx);
            ed.set_text("sk-super-secret", cx);
        });
        vcx.run_until_parked();

        let exposed = editor.update_in(vcx, |ed, window, cx| {
            let mut adjusted = None;
            ed.text_for_range(0..15, &mut adjusted, window, cx)
        });
        let exposed = exposed.expect("masked text_for_range returns placeholder bullets");
        assert!(!exposed.contains("sk-"));
        assert!(!exposed.contains("secret"));
        assert_eq!(exposed.chars().count(), 15);
        assert!(exposed.chars().all(|c| c == '•'));
    }

    #[gpui::test]
    fn set_placeholder_is_noop_when_unchanged_and_editor_layout_caches_across_frames(
        cx: &mut TestAppContext,
    ) {
        let (editor, _events, vcx) = setup_editor(
            TextEditorMode::Multiline {
                min_rows: 2,
                max_rows: 5,
            },
            cx,
        );

        let (initial_rev, initial_shapes) =
            editor.read_with(vcx, |ed, _| (ed.edit_rev, ed.shape_calls.get()));
        assert!(initial_shapes >= 1);

        // Calling `set_placeholder` with the identical string must not bump `edit_rev` or re-shape.
        editor.update(vcx, |ed, cx| {
            ed.set_placeholder("Placeholder", cx);
        });
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(ed.edit_rev, initial_rev);
            assert_eq!(ed.shape_calls.get(), initial_shapes);
        });

        // Forcing re-renders without mutating text must reuse the cached `EditorLayout`.
        editor.update(vcx, |_ed, cx| cx.notify());
        vcx.run_until_parked();
        editor.update(vcx, |_ed, cx| cx.notify());
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(ed.shape_calls.get(), initial_shapes);
        });

        // Changing placeholder while empty invalidates and re-shapes once.
        editor.update(vcx, |ed, cx| {
            ed.set_placeholder("Ask anything...", cx);
        });
        vcx.run_until_parked();
        let after_placeholder_shapes = editor.read_with(vcx, |ed, _| {
            assert_ne!(ed.edit_rev, initial_rev);
            ed.shape_calls.get()
        });
        assert_eq!(after_placeholder_shapes, initial_shapes + 1);

        // Editing text invalidates and re-shapes once; subsequent cursor moves hit the cache.
        editor.update(vcx, |ed, cx| {
            ed.set_text("hello cached layout", cx);
        });
        vcx.run_until_parked();
        let after_text_shapes = editor.read_with(vcx, |ed, _| ed.shape_calls.get());
        assert_eq!(after_text_shapes, after_placeholder_shapes + 1);

        vcx.simulate_keystrokes("left left shift-right");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(ed.shape_calls.get(), after_text_shapes);
        });
    }

    #[gpui::test]
    fn interactive_typing_coalesces_undo_by_word(cx: &mut TestAppContext) {
        let (editor, _events, vcx) = setup_editor(TextEditorMode::SingleLine, cx);

        editor.update_in(vcx, |ed, window, cx| {
            for ch in "hello world".chars() {
                let mut buf = [0u8; 4];
                let s = ch.encode_utf8(&mut buf);
                ed.replace_text_in_range(None, s, window, cx);
            }
            assert_eq!(ed.text(), "hello world");
            // Two word-level undo snapshots: `""` (before `"hello "`) and `"hello "` (before `"world"`).
            assert_eq!(ed.undo_stack.len(), 2);

            ed.undo(cx);
            assert_eq!(ed.text(), "hello ");
            ed.undo(cx);
            assert_eq!(ed.text(), "");
        });
    }

    #[gpui::test]
    fn double_and_triple_click_drag_extends_by_word_and_line(cx: &mut TestAppContext) {
        let (editor, _events, vcx) = setup_editor(
            TextEditorMode::Multiline {
                min_rows: 3,
                max_rows: 6,
            },
            cx,
        );

        editor.update(vcx, |ed, cx| {
            ed.set_text("alpha beta gamma\nsecond line here\nthird line", cx);
        });
        vcx.run_until_parked();

        let (bounds, line_height) = editor.read_with(vcx, |ed, _| {
            (ed.last_bounds.expect("painted bounds"), ed.last_line_height)
        });

        let point_at_byte = |ed: &TextEditor, offset: usize| {
            let layout = ed.last_layout.as_ref().expect("painted layout");
            let pos = layout.position_for_display_offset(ed.content_to_display_offset(offset));
            point(
                bounds.left() + pos.x + px(2.0),
                bounds.top() + pos.y + line_height * 0.5,
            )
        };

        // Double-click "beta" then drag right into "gamma" -> selects "beta gamma".
        let (beta_pt, gamma_pt, alpha_pt, line1_pt, line2_pt) = editor.read_with(vcx, |ed, _| {
            (
                point_at_byte(ed, "alpha ".len() + 1),
                point_at_byte(ed, "alpha beta ".len() + 2),
                point_at_byte(ed, 1),
                point_at_byte(ed, 3),
                point_at_byte(ed, "alpha beta gamma\n".len() + 4),
            )
        });

        vcx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: beta_pt,
            modifiers: Modifiers::none(),
            click_count: 2,
            first_mouse: false,
        });
        vcx.simulate_event(MouseMoveEvent {
            position: gamma_pt,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::none(),
        });
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(&ed.text()[ed.selected_byte_range()], "beta gamma");
        });

        // Dragging backward past the anchor word extends to include "alpha" through "beta".
        vcx.simulate_event(MouseMoveEvent {
            position: alpha_pt,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::none(),
        });
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(&ed.text()[ed.selected_byte_range()], "alpha beta");
            assert!(ed.selection_reversed);
        });
        vcx.simulate_event(MouseUpEvent {
            button: MouseButton::Left,
            position: alpha_pt,
            modifiers: Modifiers::none(),
            click_count: 2,
        });

        // Triple-click line 1 then drag onto line 2 -> selects both lines completely.
        vcx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: line1_pt,
            modifiers: Modifiers::none(),
            click_count: 3,
            first_mouse: false,
        });
        vcx.simulate_event(MouseMoveEvent {
            position: line2_pt,
            pressed_button: Some(MouseButton::Left),
            modifiers: Modifiers::none(),
        });
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(
                &ed.text()[ed.selected_byte_range()],
                "alpha beta gamma\nsecond line here"
            );
        });
    }

    #[gpui::test]
    fn ime_guards_cmd_shortcuts_and_mouse_down_commits_marked_range(cx: &mut TestAppContext) {
        let (editor, events, vcx) = setup_editor(TextEditorMode::SingleLine, cx);

        editor.update(vcx, |ed, cx| ed.set_text("hello ", cx));
        vcx.write_to_clipboard(ClipboardItem::new_string("PASTE".to_owned()));
        vcx.run_until_parked();

        editor.update_in(vcx, |ed, window, cx| {
            ed.replace_and_mark_text_in_range(None, "nihao", Some(5..5), window, cx);
            assert!(ed.is_composing());
        });

        // Cmd+Z, Cmd+V, Ctrl+W, Ctrl+U must NOT mutate the buffer while composing.
        vcx.simulate_keystrokes("cmd-z cmd-v ctrl-w ctrl-u");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert!(ed.is_composing());
            assert_eq!(ed.text(), "hello nihao");
        });

        // Mouse down commits/clears marked range cleanly and emits Change.
        let click_pos = editor.read_with(vcx, |ed, _| {
            let bounds = ed.last_bounds.expect("painted bounds");
            point(bounds.left() + px(4.0), bounds.top() + px(4.0))
        });
        events.borrow_mut().clear();
        vcx.simulate_event(MouseDownEvent {
            button: MouseButton::Left,
            position: click_pos,
            modifiers: Modifiers::none(),
            click_count: 1,
            first_mouse: false,
        });
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert!(!ed.is_composing());
            assert_eq!(ed.text(), "hello nihao");
        });
        assert!(
            events
                .borrow()
                .contains(&TextEditorEvent::Change("hello nihao".to_owned()))
        );
    }

    #[gpui::test]
    fn macos_option_up_down_and_ctrl_u_w_shortcuts(cx: &mut TestAppContext) {
        let (editor, _events, vcx) = setup_editor(
            TextEditorMode::Multiline {
                min_rows: 3,
                max_rows: 6,
            },
            cx,
        );

        editor.update(vcx, |ed, cx| {
            ed.set_text("para one\n\npara two\npara three", cx);
        });
        vcx.run_until_parked();

        // Option+Up from end of "para three" jumps to start of "para three".
        vcx.simulate_keystrokes("alt-up");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(ed.cursor_byte_offset(), "para one\n\npara two\n".len());
        });

        // Option+Up again jumps to start of "para two".
        vcx.simulate_keystrokes("alt-up");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(ed.cursor_byte_offset(), "para one\n\n".len());
        });

        // Option+Up again skips blank line to start of "para one" (0).
        vcx.simulate_keystrokes("alt-up");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(ed.cursor_byte_offset(), 0);
        });

        // Shift+Option+Down selects "para one".
        vcx.simulate_keystrokes("shift-alt-down");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(&ed.text()[ed.selected_byte_range()], "para one");
        });

        // Move to end of buffer, Ctrl+W deletes "three", Ctrl+U deletes "para ".
        vcx.simulate_keystrokes("cmd-down ctrl-w");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(ed.text(), "para one\n\npara two\npara ");
        });

        vcx.simulate_keystrokes("ctrl-u");
        vcx.run_until_parked();
        editor.read_with(vcx, |ed, _| {
            assert_eq!(ed.text(), "para one\n\npara two\n");
        });
    }
}
