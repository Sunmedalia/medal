//! 轻量级模糊匹配评分与命中字符高亮渲染。

use ratatui::style::Style;
use ratatui::text::Span;

use crate::wrap::display_width;

/// 模糊子序列打分器：优先前缀匹配、路径边界与文件名匹配，并返回命中字符下标。
pub fn fuzzy_score(haystack: &str, needle: &str) -> Option<(i32, Vec<usize>)> {
    let mut positions = Vec::new();
    let score = score_matches(haystack, needle, |idx| positions.push(idx))?;
    Some((score, positions))
}

// 补全筛选阶段只需要分数。字符位置由最终入选的候选再计算。
pub(super) fn score_matches(
    haystack: &str,
    needle: &str,
    mut record: impl FnMut(usize),
) -> Option<i32> {
    if needle.is_empty() {
        return Some(0);
    }
    let mut chars = haystack.chars().enumerate();
    let mut score = 0;
    let mut prev_match = None;
    let mut prev_char = None;
    for wanted in needle.chars() {
        loop {
            let (pos, ch) = chars.next()?;
            let previous = prev_char.replace(ch);
            if !ch.eq_ignore_ascii_case(&wanted) {
                continue;
            }
            record(pos);
            score += 10;
            if pos == 0 {
                score += 20;
            }
            if prev_match.is_some_and(|p| p + 1 == pos) {
                score += 15;
            }
            if matches!(previous, Some('/' | '_' | '-' | ':' | '.')) {
                score += 12;
            }
            prev_match = Some(pos);
            break;
        }
    }
    let consumed = prev_match? + 1;
    let penalty = consumed.min(200) + chars.take(200usize.saturating_sub(consumed)).count();
    Some(score - i32::try_from(penalty).unwrap_or(200))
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
