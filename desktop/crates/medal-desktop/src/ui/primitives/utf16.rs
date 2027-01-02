//! Panic-free UTF-8 ↔ UTF-16 offset conversion and Unicode grapheme/word/line boundary helpers.
//!
//! Used by [`crate::ui::primitives::TextEditor`] to bridge Rust's UTF-8 `String` buffers with
//! macOS `NSTextInputClient` / GPUI `EntityInputHandler` UTF-16 code-unit indexing without ever
//! panicking on multi-byte CJK characters, combining marks, or 4-byte Emoji surrogate pairs.

use std::ops::Range;

use unicode_segmentation::UnicodeSegmentation as _;

/// Clamp an arbitrary byte offset to `0..=text.len()` on a valid UTF-8 scalar boundary
/// (walking backward if `utf8_offset` falls inside a multi-byte character).
pub fn clamp_char_boundary(text: &str, utf8_offset: usize) -> usize {
    let mut idx = utf8_offset.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Clamp an arbitrary byte offset to `0..=text.len()` on a valid extended grapheme cluster
/// boundary (walking backward if `utf8_offset` falls inside a multi-scalar grapheme such as a
/// ZWJ emoji sequence or base + combining mark).
pub fn clamp_grapheme_boundary(text: &str, utf8_offset: usize) -> usize {
    let clamped = utf8_offset.min(text.len());
    if clamped == 0 || clamped == text.len() {
        return clamped;
    }
    text.grapheme_indices(true)
        .rev()
        .find_map(|(idx, _)| (idx <= clamped).then_some(idx))
        .unwrap_or(0)
}

/// Convert a UTF-8 byte offset in `text` to a UTF-16 code-unit offset.
///
/// Out-of-bounds offsets clamp cleanly to the total UTF-16 length of `text`. Mid-character
/// UTF-8 offsets round up to the next character boundary so half-open ranges remain valid and
/// never panic.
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
///
/// Out-of-bounds offsets clamp cleanly to `text.len()`. Offsets pointing into the middle of a
/// UTF-16 surrogate pair advance past the scalar value so ranges covering a partial surrogate
/// expand to the complete scalar without panicking.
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

/// Convert a UTF-8 byte range to an ordered UTF-16 code-unit range.
pub fn range_to_utf16(text: &str, range: &Range<usize>) -> Range<usize> {
    let start = offset_to_utf16(text, range.start);
    let end = offset_to_utf16(text, range.end);
    if start <= end { start..end } else { end..start }
}

fn offset_from_utf16_floor(text: &str, utf16_offset: usize) -> usize {
    let mut utf8 = 0;
    let mut utf16 = 0;
    for ch in text.chars() {
        let next_utf16 = utf16 + ch.len_utf16();
        if next_utf16 > utf16_offset {
            break;
        }
        utf16 = next_utf16;
        utf8 += ch.len_utf8();
    }
    utf8
}

/// Convert a UTF-16 code-unit range to an ordered, valid UTF-8 byte range.
///
/// Non-empty ranges whose start falls mid-surrogate floor `start` and ceil `end` so the returned
/// UTF-8 range expands to cover the complete Unicode scalar value rather than dropping it.
pub fn range_from_utf16(text: &str, range_utf16: &Range<usize>) -> Range<usize> {
    let (lo, hi) = if range_utf16.start <= range_utf16.end {
        (range_utf16.start, range_utf16.end)
    } else {
        (range_utf16.end, range_utf16.start)
    };
    if lo == hi {
        let pos = offset_from_utf16(text, lo);
        return pos..pos;
    }
    let start = offset_from_utf16_floor(text, lo);
    let end = offset_from_utf16(text, hi);
    if start <= end { start..end } else { end..start }
}

/// Step backward by one extended Unicode grapheme cluster from `utf8_offset`.
pub fn prev_grapheme_boundary(text: &str, utf8_offset: usize) -> usize {
    let offset = utf8_offset.min(text.len());
    text.grapheme_indices(true)
        .rev()
        .find_map(|(idx, _)| (idx < offset).then_some(idx))
        .unwrap_or(0)
}

/// Step forward by one extended Unicode grapheme cluster from `utf8_offset`.
pub fn next_grapheme_boundary(text: &str, utf8_offset: usize) -> usize {
    let offset = utf8_offset.min(text.len());
    text.grapheme_indices(true)
        .find_map(|(idx, _)| (idx > offset).then_some(idx))
        .unwrap_or(text.len())
}

/// Step backward to the start of the previous word (matching macOS `Option+Left` behavior).
///
/// Skips preceding whitespace segments and stops at the start of the nearest non-whitespace
/// UAX #29 word segment before `utf8_offset`.
pub fn prev_word_boundary(text: &str, utf8_offset: usize) -> usize {
    let offset = clamp_char_boundary(text, utf8_offset);
    if offset == 0 {
        return 0;
    }

    for (start, segment) in text.split_word_bound_indices().rev() {
        if start >= offset {
            continue;
        }
        if segment.chars().all(char::is_whitespace) {
            continue;
        }
        return start;
    }

    0
}

/// Step forward to the end of the next word (matching macOS `Option+Right` behavior).
///
/// Skips intervening whitespace segments and stops at the end of the nearest non-whitespace
/// UAX #29 word segment after `utf8_offset`.
pub fn next_word_boundary(text: &str, utf8_offset: usize) -> usize {
    let offset = clamp_char_boundary(text, utf8_offset);
    if offset >= text.len() {
        return text.len();
    }

    for (start, segment) in text.split_word_bound_indices() {
        let end = start + segment.len();
        if end <= offset {
            continue;
        }
        if segment.chars().all(char::is_whitespace) {
            continue;
        }
        return end;
    }

    text.len()
}

/// Return the UTF-8 byte range of the word or contiguous run at `utf8_offset` (for double-click
/// selection).
pub fn word_range_at(text: &str, utf8_offset: usize) -> Range<usize> {
    if text.is_empty() {
        return 0..0;
    }

    let mut offset = clamp_char_boundary(text, utf8_offset);
    if offset == text.len() {
        offset = prev_grapheme_boundary(text, offset);
    }

    let mut target: Option<(usize, usize, bool)> = None;
    for (start, segment) in text.split_word_bound_indices() {
        let end = start + segment.len();
        if start <= offset && offset < end {
            let is_horizontal_ws = segment.chars().all(|c| c.is_whitespace() && c != '\n');
            target = Some((start, end, is_horizontal_ws));
            break;
        }
    }

    let Some((mut start, mut end, is_horizontal_ws)) = target else {
        return offset..next_grapheme_boundary(text, offset);
    };

    if is_horizontal_ws {
        while start > 0 {
            let prev = prev_grapheme_boundary(text, start);
            if text
                .get(prev..start)
                .is_some_and(|s| s.chars().all(|c| c.is_whitespace() && c != '\n'))
            {
                start = prev;
            } else {
                break;
            }
        }
        while end < text.len() {
            let next = next_grapheme_boundary(text, end);
            if text
                .get(end..next)
                .is_some_and(|s| s.chars().all(|c| c.is_whitespace() && c != '\n'))
            {
                end = next;
            } else {
                break;
            }
        }
    }

    start..end
}

/// Return the UTF-8 byte offset of the start of the logical line containing `utf8_offset`.
pub fn line_start_offset(text: &str, utf8_offset: usize) -> usize {
    let offset = clamp_char_boundary(text, utf8_offset);
    text.get(..offset)
        .and_then(|prefix| prefix.rfind('\n'))
        .map_or(0, |nl| nl + 1)
}

/// Return the UTF-8 byte offset of the end of the logical line containing `utf8_offset`
/// (before any trailing `'\n'`).
pub fn line_end_offset(text: &str, utf8_offset: usize) -> usize {
    let offset = clamp_char_boundary(text, utf8_offset);
    text.get(offset..)
        .and_then(|suffix| suffix.find('\n'))
        .map_or(text.len(), |rel| offset + rel)
}

/// Step backward to the start of the current paragraph, or the previous non-empty paragraph if
/// already at a line start (matching macOS `Option+Up` behavior).
pub fn prev_paragraph_boundary(text: &str, utf8_offset: usize) -> usize {
    let offset = clamp_char_boundary(text, utf8_offset);
    if offset == 0 {
        return 0;
    }

    let current_start = line_start_offset(text, offset);
    if offset > current_start {
        return current_start;
    }

    // Already at line start: step back past preceding newline(s) and empty lines.
    let mut pos = current_start;
    while pos > 0 {
        let prev_end = pos.saturating_sub(1);
        let prev_start = line_start_offset(text, prev_end);
        let is_empty = text.get(prev_start..prev_end).is_some_and(str::is_empty);
        if !is_empty || prev_start == 0 {
            return prev_start;
        }
        pos = prev_start;
    }
    0
}

/// Step forward to the end of the current paragraph, or the next non-empty paragraph if already at
/// a line end (matching macOS `Option+Down` behavior).
pub fn next_paragraph_boundary(text: &str, utf8_offset: usize) -> usize {
    let offset = clamp_char_boundary(text, utf8_offset);
    if offset >= text.len() {
        return text.len();
    }

    let current_end = line_end_offset(text, offset);
    if offset < current_end {
        return current_end;
    }

    // Already at line end: step forward past newline(s) and empty lines.
    let mut pos = current_end;
    while pos < text.len() {
        let next_start = (pos + 1).min(text.len());
        let next_end = line_end_offset(text, next_start);
        let is_empty = text.get(next_start..next_end).is_some_and(str::is_empty);
        if !is_empty || next_end >= text.len() {
            return next_end;
        }
        pos = next_end;
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_cjk_emoji_utf8_utf16_round_trip() {
        // 'a' (1B, 1 u16), '你' (3B, 1 u16), '好' (3B, 1 u16), '😀' (4B, 2 u16), 'z' (1B, 1 u16)
        let text = "a你好😀z";
        assert_eq!(text.len(), 12);
        assert_eq!(text.encode_utf16().count(), 6);

        let pairs = [(0, 0), (1, 1), (4, 2), (7, 3), (11, 5), (12, 6)];
        for (u8_off, u16_off) in pairs {
            assert_eq!(offset_to_utf16(text, u8_off), u16_off);
            assert_eq!(offset_from_utf16(text, u16_off), u8_off);
        }

        assert_eq!(range_to_utf16(text, &(1..11)), 1..5);
        assert_eq!(range_from_utf16(text, &(1..5)), 1..11);
        assert_eq!(&text[range_from_utf16(text, &(1..5))], "你好😀");
    }

    #[test]
    fn mid_char_mid_surrogate_and_oob_never_panic() {
        let text = "a你😀b"; // 'a':0..1(0..1), '你':1..4(1..2), '😀':4..8(2..4), 'b':8..9(4..5)

        // Mid-UTF-8 byte offsets inside CJK and 4-byte emoji
        for byte_off in 0..=text.len() + 10 {
            let u16_off = offset_to_utf16(text, byte_off);
            assert!(u16_off <= 5);
            let back = offset_from_utf16(text, u16_off);
            assert!(text.is_char_boundary(back));
        }

        // Mid-surrogate UTF-16 offset (3 is between high and low surrogate of '😀')
        let expanded = range_from_utf16(text, &(2..3));
        assert_eq!(expanded, 4..8);
        assert_eq!(&text[expanded], "😀");

        // Inverted and out-of-bounds ranges normalize cleanly without panicking
        let inverted_utf16 = Range { start: 99, end: 2 };
        let inverted_utf8 = Range { start: 99, end: 1 };
        assert_eq!(range_from_utf16(text, &inverted_utf16), 4..9);
        assert_eq!(range_to_utf16(text, &inverted_utf8), 1..5);
        assert_eq!(offset_from_utf16("", 42), 0);
        assert_eq!(offset_to_utf16("", 42), 0);
        assert_eq!(clamp_char_boundary(text, 2), 1);
        assert_eq!(clamp_char_boundary(text, 6), 4);
        assert_eq!(clamp_char_boundary(text, 999), text.len());
    }

    #[test]
    fn grapheme_stepping_respects_zwj_emoji_and_combining_marks() {
        // ZWJ family emoji is one grapheme cluster (25 UTF-8 bytes)
        let family = "👨‍👩‍👧‍👦";
        let accented = "e\u{0301}";
        let text = format!("你{family}{accented}!");
        let fam_start = "你".len();
        let acc_start = fam_start + family.len();
        let bang_start = acc_start + accented.len();
        let end = text.len();

        // Forward stepping
        assert_eq!(next_grapheme_boundary(&text, 0), fam_start);
        assert_eq!(next_grapheme_boundary(&text, fam_start), acc_start);
        assert_eq!(next_grapheme_boundary(&text, acc_start), bang_start);
        assert_eq!(next_grapheme_boundary(&text, bang_start), end);
        assert_eq!(next_grapheme_boundary(&text, end), end);
        assert_eq!(next_grapheme_boundary(&text, 999), end);

        // Backward stepping (including mid-ZWJ offset)
        assert_eq!(prev_grapheme_boundary(&text, end), bang_start);
        assert_eq!(prev_grapheme_boundary(&text, bang_start), acc_start);
        assert_eq!(prev_grapheme_boundary(&text, acc_start), fam_start);
        assert_eq!(prev_grapheme_boundary(&text, fam_start + 5), fam_start);
        assert_eq!(prev_grapheme_boundary(&text, fam_start), 0);
        assert_eq!(prev_grapheme_boundary(&text, 0), 0);

        // Clamping mid-grapheme lands at grapheme start
        assert_eq!(clamp_grapheme_boundary(&text, fam_start + 4), fam_start);
        assert_eq!(clamp_grapheme_boundary(&text, acc_start + 1), acc_start);
    }

    #[test]
    fn word_boundaries_handle_ascii_spaces_punctuation_and_cjk() {
        let text = "hello   world_2 你好";
        assert_eq!(next_word_boundary(text, 0), 5); // "hello|"
        assert_eq!(next_word_boundary(text, 5), 15); // "hello   world_2|"
        assert_eq!(next_word_boundary(text, 2), 5); // mid-word -> end of word
        assert_eq!(prev_word_boundary(text, 15), 8); // "hello   |world_2"
        assert_eq!(prev_word_boundary(text, 8), 0); // "|hello   world_2"
        assert_eq!(prev_word_boundary(text, 10), 8); // mid-word -> start of word

        // CJK boundaries remain char-boundary safe
        let cjk_start = 16;
        let after_ni = cjk_start + "你".len();
        assert_eq!(next_word_boundary(text, 15), after_ni);
        assert_eq!(next_word_boundary(text, after_ni), text.len());
        assert_eq!(prev_word_boundary(text, text.len()), after_ni);
        assert_eq!(prev_word_boundary(text, after_ni), cjk_start);

        // Double-click word ranges
        assert_eq!(&text[word_range_at(text, 2)], "hello");
        assert_eq!(&text[word_range_at(text, 6)], "   ");
        assert_eq!(&text[word_range_at(text, 10)], "world_2");
        assert_eq!(&text[word_range_at(text, text.len())], "好");
    }

    #[test]
    fn line_start_and_end_offsets_handle_multiline_and_cjk() {
        let text = "第一行\nsecond line\n😀第三行";
        let l2_start = "第一行\n".len();
        let l2_end = l2_start + "second line".len();
        let l3_start = l2_end + 1;

        assert_eq!(line_start_offset(text, 0), 0);
        assert_eq!(line_start_offset(text, 2), 0); // mid-CJK byte
        assert_eq!(line_end_offset(text, 0), "第一行".len());
        assert_eq!(line_start_offset(text, l2_start), l2_start);
        assert_eq!(line_start_offset(text, l2_start + 4), l2_start);
        assert_eq!(line_end_offset(text, l2_start + 4), l2_end);
        assert_eq!(line_start_offset(text, l3_start + 2), l3_start); // mid-emoji byte
        assert_eq!(line_end_offset(text, l3_start + 2), text.len());
        assert_eq!(line_end_offset(text, 999), text.len());
        assert_eq!(line_start_offset("", 0), 0);
        assert_eq!(line_end_offset("", 0), 0);
    }

    #[test]
    fn paragraph_boundaries_handle_multiline_blank_lines_and_cjk() {
        let text = "第一段\n\nsecond para\n😀第三段";
        let p1_end = "第一段".len();
        let p2_start = "第一段\n\n".len();
        let p2_end = p2_start + "second para".len();
        let p3_start = p2_end + 1;

        // Forward stepping
        assert_eq!(next_paragraph_boundary(text, 0), p1_end);
        assert_eq!(next_paragraph_boundary(text, p1_end), p2_end);
        assert_eq!(next_paragraph_boundary(text, p2_start + 3), p2_end);
        assert_eq!(next_paragraph_boundary(text, p2_end), text.len());
        assert_eq!(next_paragraph_boundary(text, text.len()), text.len());

        // Backward stepping
        assert_eq!(prev_paragraph_boundary(text, text.len()), p3_start);
        assert_eq!(prev_paragraph_boundary(text, p3_start), p2_start);
        assert_eq!(prev_paragraph_boundary(text, p2_start), 0);
        assert_eq!(prev_paragraph_boundary(text, 0), 0);
        assert_eq!(prev_paragraph_boundary("", 0), 0);
        assert_eq!(next_paragraph_boundary("", 0), 0);
    }
}
