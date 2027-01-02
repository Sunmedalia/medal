//! Frozen bare-GPUI custom primitive contracts and module tree.
//!
//! All Wave 1 (`prim-editor`, `prim-render`) and Wave 2 UI views build directly against these
//! shared contract types without pulling in any third-party component kit.

use std::hash::{Hash, Hasher};

use crate::runtime::protocol::ClipboardImageData;

pub mod chrome;
pub mod diff_view;
pub mod icons;
pub mod markdown;
pub mod pulse;
pub mod scrollbar;
pub mod syntax;
pub mod text_editor;
pub mod utf16;

pub use chrome::{
    badge, button, card_shell, copy_button_with_feedback, copy_button_with_handler, divider,
    icon_button, modal_backdrop, pill, svg_icon_button, toggle_switch, toggle_switch_track,
};
pub use diff_view::render_unified_diff;
pub use icons::{IconName, icon, icon_md, icon_sm, icon_xs, tinted_icon_button};
pub use markdown::render_markdown_blocks;
pub use pulse::{PulseCaret, PulseDot};
pub use scrollbar::{SCROLLBAR_TRACK_THICKNESS, ScrollbarAxis, ScrollbarState, render_scrollbar};
pub use text_editor::TextEditor;

/// Editing mode controlling single-line vs auto-growing multiline behavior in [`TextEditor`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextEditorMode {
    /// Single-line text field (newlines stripped on paste, `Enter` emits [`TextEditorEvent::Submit`]).
    SingleLine,
    /// Multi-line text editor that grows between `min_rows` and `max_rows` visible lines.
    Multiline {
        /// Minimum visible row height.
        min_rows: usize,
        /// Maximum visible row height before internal scrolling.
        max_rows: usize,
    },
}

/// Events emitted by [`TextEditor`] via `gpui::EventEmitter<TextEditorEvent>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TextEditorEvent {
    /// Buffer text changed (emitted after edits, undo/redo, paste, or programmatic updates).
    Change(String),
    /// User pressed `Enter` while NOT in an active IME composition (`!is_composing()`).
    Submit,
    /// User pressed `Escape` while NOT dismissing an active IME composition.
    Cancel,
    /// User pasted an image from the system clipboard (`Cmd+V`).
    PasteImage(ClipboardImageData),
    /// Editor gained keyboard focus.
    Focus,
    /// Editor lost keyboard focus.
    Blur,
    /// Caret moved to a new UTF-8 byte offset (useful for `@path` mention detection).
    CursorMoved {
        /// UTF-8 byte offset of the active caret in the buffer.
        byte_offset: usize,
    },
}

/// Visual emphasis variant for [`chrome::button`] and [`chrome::icon_button`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ButtonVariant {
    /// Solid brand neutral primary action button.
    Primary,
    /// Subtle bordered surface button.
    #[default]
    Secondary,
    /// Borderless transparent button with subtle hover fill.
    Ghost,
    /// Destructive coral/red confirmation button.
    Danger,
}

/// Compactness sizing preset for buttons.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ButtonSize {
    /// Compact dense toolbar/badge button (`24px` height).
    Sm,
    /// Default workbench button (`30px` height).
    #[default]
    Md,
    /// Emphasized modal/primary CTA button (`36px` height).
    Lg,
}

/// Semantic color tone for [`chrome::badge`] and [`chrome::pill`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum BadgeTone {
    /// Neutral gray surface badge.
    #[default]
    Neutral,
    /// Medal neutral brand highlight.
    Accent,
    /// Emerald success / ready tone.
    Success,
    /// Neutral warning / pending tone.
    Warning,
    /// Coral danger / error / conflict tone.
    Danger,
    /// Sky informational tone.
    Info,
}

/// Stable cache key for memoized Markdown parsing and syntax-highlighted runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MarkdownCacheKey {
    /// 64-bit FNV-1a hash of the raw Markdown source string.
    pub content_hash: u64,
    /// Byte length of the Markdown source (collision guard).
    pub content_len: usize,
    /// Theme polarity (`true` = dark, `false` = light).
    pub is_dark: bool,
}

impl MarkdownCacheKey {
    /// Derive a deterministic cache key for a Markdown source string and theme polarity.
    pub fn new(markdown: &str, is_dark: bool) -> Self {
        let mut hasher = Fnv1a64::default();
        markdown.hash(&mut hasher);
        Self {
            content_hash: hasher.finish(),
            content_len: markdown.len(),
            is_dark,
        }
    }
}

/// Classification of a single line inside a rendered unified diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DiffLineKind {
    /// Unchanged context line.
    Context,
    /// Added line (`+`).
    Added,
    /// Removed line (`-`).
    Removed,
    /// Hunk header (`@@ ... @@`).
    HunkHeader,
    /// File header (`---` / `+++` / `diff --git`).
    FileHeader,
}

/// Deterministic 64-bit FNV-1a hasher for stable in-process cache keys.
struct Fnv1a64(u64);

impl Default for Fnv1a64 {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Hasher for Fnv1a64 {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        const PRIME: u64 = 0x0100_0000_01b3;
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(PRIME);
        }
    }
}
