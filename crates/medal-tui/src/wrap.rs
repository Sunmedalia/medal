//! 基于 `unicode-width` 的带样式折行与截断引擎（兼容 CJK 双宽字符、Emoji 与悬挂缩进）。

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

/// 计算文本在终端中的显示列宽（制表符按 4 列计算）。
pub fn display_width(text: &str) -> usize {
    let mut width = 0usize;
    for ch in text.chars() {
        width = width.saturating_add(char_display_width(ch));
    }
    width
}

/// 返回单个字符的终端显示宽度。
pub fn char_display_width(ch: char) -> usize {
    if ch == '\t' {
        4
    } else {
        UnicodeWidthChar::width(ch).unwrap_or(0)
    }
}

/// 将单条带样式 [`Line`] 按 `max_width` 折行，支持首行前缀与续行悬挂缩进。
pub fn wrap_line(
    line: &Line<'static>,
    max_width: u16,
    first_prefix: Option<Span<'static>>,
    cont_prefix: Option<&Span<'static>>,
) -> Vec<Line<'static>> {
    let max_cols = usize::from(max_width.max(1));
    let mut result: Vec<Line<'static>> = Vec::new();
    let mut cur_spans: Vec<Span<'static>> = Vec::new();
    let mut cur_width = 0usize;

    if let Some(prefix) = first_prefix {
        cur_width = cur_width.saturating_add(display_width(prefix.content.as_ref()));
        cur_spans.push(prefix);
    }

    let mut cur_text = String::new();
    let mut cur_style = Style::default();

    let flush_segment = |spans: &mut Vec<Span<'static>>, text: &mut String, style: Style| {
        if !text.is_empty() {
            spans.push(Span::styled(std::mem::take(text), style));
        }
    };

    let cont_prefix_width = cont_prefix.map_or(0, |s| display_width(s.content.as_ref()));

    for span in &line.spans {
        let span_style = line.style.patch(span.style);
        if span_style != cur_style {
            flush_segment(&mut cur_spans, &mut cur_text, cur_style);
            cur_style = span_style;
        }

        for ch in span.content.chars() {
            if ch == '\n' {
                flush_segment(&mut cur_spans, &mut cur_text, cur_style);
                result.push(Line::from(std::mem::take(&mut cur_spans)));
                cur_width = 0;
                if let Some(prefix) = cont_prefix {
                    cur_width = cont_prefix_width;
                    cur_spans.push(prefix.clone());
                }
                continue;
            }

            let expanded = if ch == '\t' { "    " } else { "" };
            let ch_w = char_display_width(ch);

            // 若当前行已有内容且加上本字符会超宽，先换到下一行
            if cur_width > 0 && cur_width.saturating_add(ch_w) > max_cols {
                flush_segment(&mut cur_spans, &mut cur_text, cur_style);
                result.push(Line::from(std::mem::take(&mut cur_spans)));
                cur_width = 0;
                if let Some(prefix) = cont_prefix {
                    // 仅当续行前缀本身留得出字符空间时才附加，防止极窄终端死循环
                    if cont_prefix_width < max_cols {
                        cur_width = cont_prefix_width;
                        cur_spans.push(prefix.clone());
                    }
                }
            }

            if expanded.is_empty() {
                cur_text.push(ch);
            } else {
                cur_text.push_str(expanded);
            }
            cur_width = cur_width.saturating_add(ch_w);
        }
    }

    flush_segment(&mut cur_spans, &mut cur_text, cur_style);
    if !cur_spans.is_empty() || result.is_empty() {
        result.push(Line::from(cur_spans));
    }
    result
}

/// 将多条带样式 [`Line`] 整体按 `max_width` 折行。
pub fn wrap_lines(lines: &[Line<'static>], max_width: u16) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for line in lines {
        out.extend(wrap_line(line, max_width, None, None));
    }
    out
}

/// 将单行文本按显示列宽安全截断并在超出时附带省略号。
pub fn truncate_str_to_width(text: &str, max_width: usize) -> String {
    if display_width(text) <= max_width {
        if text.contains('\t') {
            return text.replace('\t', "    ");
        }
        return text.to_owned();
    }
    if max_width == 0 {
        return String::new();
    }
    if max_width == 1 {
        return "…".to_owned();
    }

    let budget = max_width.saturating_sub(1);
    let mut out = String::new();
    let mut width = 0usize;
    for ch in text.chars() {
        let w = char_display_width(ch);
        if width.saturating_add(w) > budget {
            break;
        }
        if ch == '\t' {
            out.push_str("    ");
        } else {
            out.push(ch);
        }
        width = width.saturating_add(w);
    }
    out.push('…');
    out
}

/// 将带样式的 [`Line`] 截断到指定宽度（超出时保留省略号）。
pub fn truncate_line_to_width(line: &Line<'static>, max_width: u16) -> Line<'static> {
    let max_cols = usize::from(max_width);
    if max_cols == 0 {
        return Line::default();
    }
    let total_width: usize = line
        .spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    if total_width <= max_cols {
        if line.spans.iter().any(|s| s.content.contains('\t')) {
            let mut cloned = line.clone();
            for s in &mut cloned.spans {
                if s.content.contains('\t') {
                    s.content = s.content.replace('\t', "    ").into();
                }
            }
            return cloned;
        }
        return line.clone();
    }

    let budget = max_cols.saturating_sub(1);
    let mut spans = Vec::new();
    let mut used = 0usize;
    let mut last_style = line.style;

    'outer: for span in &line.spans {
        let style = line.style.patch(span.style);
        last_style = style;
        let mut piece = String::new();
        for ch in span.content.chars() {
            let w = char_display_width(ch);
            if used.saturating_add(w) > budget {
                if !piece.is_empty() {
                    spans.push(Span::styled(piece, style));
                }
                break 'outer;
            }
            if ch == '\t' {
                piece.push_str("    ");
            } else {
                piece.push(ch);
            }
            used = used.saturating_add(w);
        }
        if !piece.is_empty() {
            spans.push(Span::styled(piece, style));
        }
    }
    spans.push(Span::styled("…", last_style));
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_cjk_and_hanging_indents_within_max_width() {
        let line = Line::from(vec![Span::raw("你好世界abcde")]);
        let wrapped = wrap_line(&line, 6, None, Some(&Span::raw("  ")));
        assert!(wrapped.len() >= 2);
        for row in &wrapped {
            let row_text: String = row.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(display_width(&row_text) <= 6, "overflow row: {row_text:?}");
        }
    }

    #[test]
    fn handles_tiny_widths_and_truncation_cleanly() {
        let line = Line::from("hello world");
        let wrapped = wrap_line(&line, 1, None, Some(&Span::raw("  ")));
        assert_eq!(wrapped.len(), 11);

        assert_eq!(truncate_str_to_width("你好世界", 5), "你好…");
        assert_eq!(truncate_str_to_width("abc", 3), "abc");
        assert_eq!(truncate_str_to_width("\tab", 6), "    ab");
        assert_eq!(truncate_str_to_width("a\tbcdef", 8), "a    bc…");
        let tline = truncate_line_to_width(&Line::from("abcdef"), 4);
        let text: String = tline.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "abc…");

        let tab_fit = truncate_line_to_width(&Line::from("\tab"), 6);
        let fit_text: String = tab_fit.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(fit_text, "    ab");

        let tab_clip = truncate_line_to_width(&Line::from("a\tbcdef"), 8);
        let clip_text: String = tab_clip.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(clip_text, "a    bc…");
        assert!(display_width(&clip_text) <= 8);
    }
}
