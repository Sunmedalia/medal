//! 轻量级模糊匹配评分与命中字符高亮渲染。

use ratatui::style::Style;
use ratatui::text::Span;

use crate::wrap::display_width;

/// 模糊子序列打分器：优先前缀匹配、路径边界与文件名匹配，并返回命中字符下标。
pub fn fuzzy_score(haystack: &str, needle: &str) -> Option<(i32, Vec<usize>)> {
    if needle.is_empty() {
        return Some((0, Vec::new()));
    }
    let hay_chars: Vec<char> = haystack.chars().collect();
    let needle_chars: Vec<char> = needle.to_ascii_lowercase().chars().collect();
    let mut positions = Vec::with_capacity(needle_chars.len());
    let mut score = 0i32;
    let mut h_idx = 0usize;
    let mut prev_match: Option<usize> = None;

    for &nc in &needle_chars {
        let mut found = None;
        while h_idx < hay_chars.len() {
            let hc = hay_chars[h_idx].to_ascii_lowercase();
            if hc == nc {
                found = Some(h_idx);
                h_idx += 1;
                break;
            }
            h_idx += 1;
        }
        let pos = found?;
        positions.push(pos);
        score += 10;
        if pos == 0 {
            score += 20;
        }
        if prev_match.is_some_and(|p| p + 1 == pos) {
            score += 15;
        }
        if pos > 0 && matches!(hay_chars[pos - 1], '/' | '_' | '-' | ':' | '.') {
            score += 12;
        }
        prev_match = Some(pos);
    }

    // 较短候选在相同命中分下排名更靠前
    score -= i32::try_from(hay_chars.len().min(200)).unwrap_or(200);
    Some((score, positions))
}

pub(super) fn highlight_matched_str(
    text: &str,
    match_indices: &[usize],
    base_style: Style,
    hl_style: Style,
    max_width: usize,
) -> Vec<Span<'static>> {
    if max_width == 0 {
        return Vec::new();
    }
    let fits = display_width(text) <= max_width;
    if !fits && max_width == 1 {
        return vec![Span::styled("…", base_style)];
    }

    let budget = if fits {
        max_width
    } else {
        max_width.saturating_sub(1)
    };
    let mut spans = Vec::new();
    let mut cur = String::new();
    let mut cur_hl = false;
    let mut width = 0usize;

    for (idx, ch) in text.chars().enumerate() {
        let cw = crate::wrap::char_display_width(ch);
        if width.saturating_add(cw) > budget {
            if !cur.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut cur),
                    if cur_hl { hl_style } else { base_style },
                ));
            }
            if !fits {
                spans.push(Span::styled("…", base_style));
            }
            return spans;
        }
        let is_hl = match_indices.contains(&idx);
        if is_hl != cur_hl && !cur.is_empty() {
            spans.push(Span::styled(
                std::mem::take(&mut cur),
                if cur_hl { hl_style } else { base_style },
            ));
        }
        cur_hl = is_hl;
        cur.push(ch);
        width = width.saturating_add(cw);
    }
    if !cur.is_empty() {
        spans.push(Span::styled(
            cur,
            if cur_hl { hl_style } else { base_style },
        ));
    }
    spans
}
