//! UTF-8 ↔ UTF-16 offset conversion utilities for `gpui::EntityInputHandler` (expanded in Wave 1).

use std::ops::Range;

/// Convert a UTF-8 byte offset in `text` to a UTF-16 code-unit offset.
pub fn offset_to_utf16(text: &str, utf8_offset: usize) -> usize {
    let mut utf16 = 0;
    let mut utf8 = 0;
    for ch in text.chars() {
        if utf8 >= utf8_offset {
            break;
        }
        utf8 += ch.len_utf8();
        utf16 += ch.len_utf16();
    }
    utf16
}

/// Convert a UTF-16 code-unit offset in `text` to a valid UTF-8 byte boundary offset.
pub fn offset_from_utf16(text: &str, utf16_offset: usize) -> usize {
    let mut utf8 = 0;
    let mut utf16 = 0;
    for ch in text.chars() {
        if utf16 >= utf16_offset {
            break;
        }
        utf16 += ch.len_utf16();
        utf8 += ch.len_utf8();
    }
    utf8
}

/// Convert a UTF-8 byte range to a UTF-16 code-unit range.
pub fn range_to_utf16(text: &str, range: &Range<usize>) -> Range<usize> {
    offset_to_utf16(text, range.start)..offset_to_utf16(text, range.end)
}

/// Convert a UTF-16 code-unit range to a UTF-8 byte range.
pub fn range_from_utf16(text: &str, range_utf16: &Range<usize>) -> Range<usize> {
    offset_from_utf16(text, range_utf16.start)..offset_from_utf16(text, range_utf16.end)
}
