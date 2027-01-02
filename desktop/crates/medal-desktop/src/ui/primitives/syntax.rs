//! Placeholder for Wave 1 `prim-render`: background-warmed `syntect` syntax highlighting engine.

use std::ops::Range;

use gpui::HighlightStyle;

/// Trigger asynchronous warm-up of `syntect` syntax & theme sets (implemented in Wave 1).
pub fn warm_syntax_engine() {}

/// Compute GPUI [`HighlightStyle`] runs for source `code` (stub replaced in Wave 1).
pub fn highlight_code(
    _code: &str,
    _language: Option<&str>,
    _is_dark: bool,
) -> Vec<(Range<usize>, HighlightStyle)> {
    Vec::new()
}
