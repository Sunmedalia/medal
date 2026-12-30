//! 基于 `unicode-width` 与 `unicode-segmentation` 的带样式折行与截断引擎（兼容字素簇 Emoji、CJK 与悬挂缩进）。

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// 单条视觉行的软折行与左侧装饰槽元数据。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct VisualLineMeta {
    /// 紧随其后的下一条视觉行是否由宽度自动软折产生（复制时应还原连接）。
    pub soft_wrap_next: bool,
    /// 行首属于装饰性槽位（如代码块行号或思考边框）的前缀 Span 数量。
    pub gutter_spans: usize,
    /// 行首装饰槽占用列宽。
    pub gutter_width: usize,
}

/// 返回单个扩展字素簇在终端中的显示宽度（制表符按 4 列计算）。
pub fn grapheme_display_width(grapheme: &str) -> usize {
    if grapheme == "\t" {
        4
    } else if grapheme == "\n" || grapheme == "\r\n" || grapheme == "\r" {
        0
    } else {
        UnicodeWidthStr::width(grapheme)
    }
}

/// 计算文本在终端中的显示列宽（按扩展字素簇统计，制表符按 4 列计算）。
pub fn display_width(text: &str) -> usize {
    let mut width = 0usize;
    for grapheme in text.graphemes(true) {
        width = width.saturating_add(grapheme_display_width(grapheme));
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

/// 将单条带样式 [`Line`] 按 `max_width` 折行并输出每行的软折行与装饰槽元数据。
pub(crate) fn wrap_line_with_meta(
    line: &Line<'static>,
    max_width: u16,
    first_prefix: Option<Span<'static>>,
    cont_prefix: Option<&Span<'static>>,
    decorative_prefix: bool,
) -> Vec<(Line<'static>, VisualLineMeta)> {
    let max_cols = usize::from(max_width.max(1));
    let mut result: Vec<(Line<'static>, VisualLineMeta)> = Vec::new();
    let mut cur_spans: Vec<Span<'static>> = Vec::new();
    let mut cur_width = 0usize;
    let mut cur_gutter = (0usize, 0usize);

    if let Some(prefix) = first_prefix {
        let pw = display_width(prefix.content.as_ref());
        cur_width = cur_width.saturating_add(pw);
        if decorative_prefix {
            cur_gutter = (1, pw);
        }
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

        for g in span.content.graphemes(true) {
            if g == "\n" || g == "\r\n" {
                flush_segment(&mut cur_spans, &mut cur_text, cur_style);
                result.push((
                    Line::from(std::mem::take(&mut cur_spans)),
                    VisualLineMeta {
                        soft_wrap_next: false,
                        gutter_spans: cur_gutter.0,
                        gutter_width: cur_gutter.1,
                    },
                ));
                cur_width = 0;
                cur_gutter = (0, 0);
                if let Some(prefix) = cont_prefix {
                    cur_width = cont_prefix_width;
                    if decorative_prefix {
                        cur_gutter = (1, cont_prefix_width);
                    }
                    cur_spans.push(prefix.clone());
                }
                continue;
            }

            let expanded = if g == "\t" { "    " } else { g };
            let gw = grapheme_display_width(g);

            // 若当前行已有内容且加上本字素簇会超宽，先换到下一行（标记为软折行）
            if cur_width > 0 && cur_width.saturating_add(gw) > max_cols {
                flush_segment(&mut cur_spans, &mut cur_text, cur_style);
                result.push((
                    Line::from(std::mem::take(&mut cur_spans)),
                    VisualLineMeta {
                        soft_wrap_next: true,
                        gutter_spans: cur_gutter.0,
                        gutter_width: cur_gutter.1,
                    },
                ));
                cur_width = 0;
                cur_gutter = (0, 0);
                if let Some(prefix) = cont_prefix {
                    // 仅当续行前缀本身留得出字符空间时才附加，防止极窄终端死循环
                    if cont_prefix_width < max_cols {
                        cur_width = cont_prefix_width;
                        if decorative_prefix {
                            cur_gutter = (1, cont_prefix_width);
                        }
                        cur_spans.push(prefix.clone());
                    }
                }
            }

            cur_text.push_str(expanded);
            cur_width = cur_width.saturating_add(gw);
        }
    }

    flush_segment(&mut cur_spans, &mut cur_text, cur_style);
    if !cur_spans.is_empty() || result.is_empty() {
        result.push((
            Line::from(cur_spans),
            VisualLineMeta {
                soft_wrap_next: false,
                gutter_spans: cur_gutter.0,
                gutter_width: cur_gutter.1,
            },
        ));
    }
    result
}

/// 若已渲染视觉行宽度超出 `max_width`，将其再折行并保留原有的装饰槽和软折尾标记。
pub(crate) fn rewrap_visual_line_with_meta(
    line: Line<'static>,
    meta: VisualLineMeta,
    max_width: u16,
) -> Vec<(Line<'static>, VisualLineMeta)> {
    let total_w: usize = line
        .spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    if total_w <= usize::from(max_width.max(1)) {
        return vec![(line, meta)];
    }
    let mut wrapped = if meta.gutter_spans == 1 && !line.spans.is_empty() {
        let first_prefix = line.spans[0].clone();
        let body = Line::from(line.spans[1..].to_vec()).style(line.style);
        wrap_line_with_meta(&body, max_width, Some(first_prefix), None, true)
    } else {
        wrap_line_with_meta(&line, max_width, None, None, false)
    };
    if let Some((_, last_meta)) = wrapped.last_mut() {
        last_meta.soft_wrap_next = meta.soft_wrap_next;
    }
    wrapped
}

/// 将单条带样式 [`Line`] 按 `max_width` 折行，支持首行前缀与续行悬挂缩进。
pub fn wrap_line(
    line: &Line<'static>,
    max_width: u16,
    first_prefix: Option<Span<'static>>,
    cont_prefix: Option<&Span<'static>>,
) -> Vec<Line<'static>> {
    wrap_line_with_meta(line, max_width, first_prefix, cont_prefix, false)
        .into_iter()
        .map(|(l, _)| l)
        .collect()
}

/// 将多条带样式 [`Line`] 整体按 `max_width` 折行。
pub fn wrap_lines(lines: &[Line<'static>], max_width: u16) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for line in lines {
        out.extend(wrap_line(line, max_width, None, None));
    }
    out
}

/// 从 `"<vendor>/<model>"` 标识中剥离厂商前缀（仅保留末段 `/` 后的模型名）。
///
/// 返回 `(前缀包含斜杠的字符数, 纯模型名)`；无 `/` 或 `/` 后为空白时返回 `None`。
pub fn strip_model_vendor(model_id: &str) -> Option<(usize, &str)> {
    let (prefix, model) = model_id.rsplit_once('/')?;
    if model.trim().is_empty() {
        return None;
    }
    Some((prefix.chars().count().saturating_add(1), model))
}

/// 当模型全名（含厂商前缀）超过触发阈值或展示预算时，优先去掉厂商前缀再按最大宽度截断。
pub fn compact_model_display_with_threshold(
    model_id: &str,
    strip_threshold: usize,
    max_width: usize,
) -> String {
    let limit = strip_threshold.min(max_width);
    let candidate = if display_width(model_id) > limit {
        strip_model_vendor(model_id).map_or(model_id, |(_, model)| model)
    } else {
        model_id
    };
    truncate_str_to_width(candidate, max_width)
}

/// 当模型名称超过 `max_width` 时优先去掉厂商前缀，再按最大宽度截断。
pub fn compact_model_display(model_id: &str, max_width: usize) -> String {
    compact_model_display_with_threshold(model_id, max_width, max_width)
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
    for g in text.graphemes(true) {
        let w = grapheme_display_width(g);
        if width.saturating_add(w) > budget {
            break;
        }
        if g == "\t" {
            out.push_str("    ");
        } else {
            out.push_str(g);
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
        for g in span.content.graphemes(true) {
            let w = grapheme_display_width(g);
            if used.saturating_add(w) > budget {
                if !piece.is_empty() {
                    spans.push(Span::styled(piece, style));
                }
                break 'outer;
            }
            if g == "\t" {
                piece.push_str("    ");
            } else {
                piece.push_str(g);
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

    #[test]
    fn compacts_long_vendor_prefixed_model_names_cleanly() {
        assert_eq!(compact_model_display("openai/gpt-5", 26), "openai/gpt-5");
        assert_eq!(
            compact_model_display("workbuddy-ai/deepseek-v4.1-flash", 26),
            "deepseek-v4.1-flash"
        );
        assert_eq!(
            compact_model_display("openrouter/anthropic/claude-opus-4-6", 26),
            "claude-opus-4-6"
        );
        assert_eq!(
            compact_model_display("anthropic/claude-sonnet-4-5-20250929-thinking", 26),
            "claude-sonnet-4-5-2025092…"
        );
        assert_eq!(compact_model_display("vendor/", 6), "vendo…");
        assert_eq!(compact_model_display("vendor/   ", 8), "vendor/…");
        assert_eq!(
            compact_model_display_with_threshold("claude-sonnet-4-5-20250929-thinking", 28, 60),
            "claude-sonnet-4-5-20250929-thinking"
        );
    }

    #[test]
    fn handles_zwj_emoji_and_variation_selectors_by_grapheme() {
        let family = "👨‍👩‍👧";
        assert_eq!(display_width(family), UnicodeWidthStr::width(family));
        assert_eq!(grapheme_display_width(family), display_width(family));

        let line = Line::from(format!("{family}abc"));
        let wrapped = wrap_line_with_meta(&line, 3, None, None, false);
        assert!(wrapped.len() >= 2);
        let first_text: String = wrapped[0]
            .0
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(first_text, format!("{family}a"));
        assert!(wrapped[0].1.soft_wrap_next);
        assert!(!wrapped[1].1.soft_wrap_next);

        let trunc = truncate_str_to_width(&format!("{family}abcd"), 3);
        assert_eq!(trunc, format!("{family}…"));
    }
}
