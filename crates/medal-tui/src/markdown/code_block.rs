//! 围栏代码块与流式未闭合代码块的边框、行号槽与语法高亮渲染。

use ratatui::text::{Line, Span};

use crate::theme::ThemePalette;
use crate::wrap::{VisualLineMeta, display_width, truncate_str_to_width, wrap_line_with_meta};

use super::highlight::FenceHighlighter;
use super::stream::{StreamingFence, is_fence_closer};
use super::{MarkdownRenderOptions, render_markdown_with_meta};

const MAX_CODE_FRAME_WIDTH: u16 = 110;
const MIN_WIDTH_FOR_LINE_NUMBERS: u16 = 28;

pub(super) fn ensure_fence_highlighter(sf: &mut StreamingFence, theme: &ThemePalette) {
    let needs_init = sf
        .highlighter
        .as_ref()
        .is_none_or(|hl| hl.is_light != theme.is_light);
    if needs_init {
        let lang_lower = sf.lang.to_ascii_lowercase();
        sf.highlighter = FenceHighlighter::new(&lang_lower, theme.is_light);
    }
}

pub(super) fn emit_open_fence_committed(
    remaining: &str,
    sf: &mut StreamingFence,
    max_width: u16,
    theme: &ThemePalette,
    opts: MarkdownRenderOptions,
    out: &mut Vec<Line<'static>>,
) -> usize {
    let mut with_meta = Vec::new();
    let consumed =
        emit_open_fence_committed_with_meta(remaining, sf, max_width, theme, opts, &mut with_meta);
    out.extend(with_meta.into_iter().map(|(l, _)| l));
    consumed
}

pub(super) fn emit_open_fence_committed_with_meta(
    remaining: &str,
    sf: &mut StreamingFence,
    max_width: u16,
    theme: &ThemePalette,
    opts: MarkdownRenderOptions,
    out: &mut Vec<(Line<'static>, VisualLineMeta)>,
) -> usize {
    ensure_fence_highlighter(sf, theme);
    let mut consumed = 0usize;
    let mut closed = false;

    for raw_line in remaining.split_inclusive('\n') {
        if !raw_line.ends_with('\n') {
            break;
        }
        consumed = consumed.saturating_add(raw_line.len());
        if is_fence_closer(raw_line, sf.fence_char, sf.fence_len) {
            out.push((
                render_code_fence_footer(0, max_width, theme),
                VisualLineMeta::default(),
            ));
            closed = true;
            break;
        }
        let line_text = raw_line.trim_end_matches(['\r', '\n']);
        let gutter_w = opts
            .show_line_numbers
            .then(|| sf.line_no.to_string().len().max(3));
        out.extend(render_code_fence_body_line_with_meta(
            line_text,
            sf.highlighter.as_mut(),
            Some(sf.line_no),
            gutter_w,
            0,
            max_width,
            theme,
        ));
        sf.line_no = sf.line_no.saturating_add(1);
    }
    if closed {
        sf.line_no = usize::MAX;
    }
    consumed
}

pub(super) fn render_open_fence_tail(
    remaining: &str,
    sf: &StreamingFence,
    max_width: u16,
    theme: &ThemePalette,
    opts: MarkdownRenderOptions,
) -> Vec<Line<'static>> {
    render_open_fence_tail_with_meta(remaining, sf, max_width, theme, opts)
        .into_iter()
        .map(|(l, _)| l)
        .collect()
}

pub(super) fn render_open_fence_tail_with_meta(
    remaining: &str,
    sf: &StreamingFence,
    max_width: u16,
    theme: &ThemePalette,
    opts: MarkdownRenderOptions,
) -> Vec<(Line<'static>, VisualLineMeta)> {
    let mut local_hl = sf
        .highlighter
        .clone()
        .filter(|hl| hl.is_light == theme.is_light)
        .or_else(|| FenceHighlighter::new(&sf.lang.to_ascii_lowercase(), theme.is_light));
    let mut out = Vec::new();
    let mut consumed = 0usize;
    let mut closed = false;
    let mut next_no = sf.line_no;

    for raw_line in remaining.split_inclusive('\n') {
        consumed = consumed.saturating_add(raw_line.len());
        if raw_line.ends_with('\n') && is_fence_closer(raw_line, sf.fence_char, sf.fence_len) {
            out.push((
                render_code_fence_footer(0, max_width, theme),
                VisualLineMeta::default(),
            ));
            closed = true;
            break;
        }
        let line_text = raw_line.trim_end_matches(['\r', '\n']);
        let gutter_w = opts
            .show_line_numbers
            .then(|| next_no.to_string().len().max(3));
        out.extend(render_code_fence_body_line_with_meta(
            line_text,
            local_hl.as_mut(),
            Some(next_no),
            gutter_w,
            0,
            max_width,
            theme,
        ));
        next_no = next_no.saturating_add(1);
    }
    if closed && consumed < remaining.len() {
        let rest = render_markdown_with_meta(&remaining[consumed..], max_width, theme, opts);
        if !rest.is_empty() {
            out.push((Line::default(), VisualLineMeta::default()));
            out.extend(rest);
        }
    }
    out
}

pub(super) fn render_code_fence_header(
    lang: &str,
    line_count: Option<usize>,
    indent: usize,
    max_width: u16,
    theme: &ThemePalette,
) -> Line<'static> {
    let capped = max_width.clamp(8, MAX_CODE_FRAME_WIDTH);
    let frame_w = usize::from(capped).saturating_sub(indent);
    if frame_w == 0 {
        return crate::wrap::truncate_line_to_width(
            &Line::from(Span::raw(" ".repeat(indent))),
            capped,
        );
    }
    let name = if lang.is_empty() { "code" } else { lang };
    let count_tag = line_count.map_or_else(String::new, |n| {
        if n == 1 {
            " · 1 line".to_owned()
        } else {
            format!(" · {n} lines")
        }
    });
    let pad = " ".repeat(indent);
    let prefix = "╭─ ";
    let prefix_w = display_width(prefix);
    let label_budget = frame_w.saturating_sub(prefix_w.saturating_add(1));
    let clipped_lang = truncate_str_to_width(name, label_budget);
    let lang_w = display_width(&clipped_lang);
    let count_budget = label_budget.saturating_sub(lang_w);
    let clipped_count = if count_budget >= 4 && !count_tag.is_empty() {
        truncate_str_to_width(&count_tag, count_budget)
    } else {
        String::new()
    };
    let count_w = display_width(&clipped_count);
    let used = prefix_w + lang_w + count_w + 1;
    let fill_len = frame_w.saturating_sub(used);

    let mut spans = vec![
        Span::raw(pad),
        Span::styled(prefix, theme.code_fence),
        Span::styled(clipped_lang, theme.code_lang),
    ];
    if !clipped_count.is_empty() {
        spans.push(Span::styled(clipped_count, theme.dim));
    }
    spans.push(Span::styled(" ", theme.code_fence));
    if fill_len > 0 {
        spans.push(Span::styled("─".repeat(fill_len), theme.code_fence));
    }
    crate::wrap::truncate_line_to_width(&Line::from(spans), capped)
}

pub(super) fn render_code_fence_body_line(
    raw: &str,
    fence_hl: Option<&mut FenceHighlighter>,
    line_no: Option<usize>,
    gutter_w: Option<usize>,
    indent: usize,
    max_width: u16,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    render_code_fence_body_line_with_meta(
        raw, fence_hl, line_no, gutter_w, indent, max_width, theme,
    )
    .into_iter()
    .map(|(l, _)| l)
    .collect()
}

fn render_code_fence_body_line_with_meta(
    raw: &str,
    fence_hl: Option<&mut FenceHighlighter>,
    line_no: Option<usize>,
    gutter_w: Option<usize>,
    indent: usize,
    max_width: u16,
    theme: &ThemePalette,
) -> Vec<(Line<'static>, VisualLineMeta)> {
    let styled_line = match fence_hl {
        Some(hl) => hl.highlight_line(raw, theme),
        None => Line::from(Span::styled(raw.to_owned(), theme.normal)),
    };
    let pad = " ".repeat(indent);
    let avail_w = max_width.saturating_sub(u16::try_from(indent).unwrap_or(u16::MAX));
    let (first_pfx, cont_pfx) = if let (Some(num), Some(gw)) = (line_no, gutter_w)
        && avail_w >= MIN_WIDTH_FOR_LINE_NUMBERS
    {
        (
            Span::styled(format!("{pad}│ {num:>gw$} │ "), theme.code_gutter),
            Span::styled(format!("{pad}│ {} │ ", " ".repeat(gw)), theme.code_gutter),
        )
    } else {
        (
            Span::styled(format!("{pad}│ "), theme.code_fence),
            Span::styled(format!("{pad}│ "), theme.code_fence),
        )
    };
    wrap_line_with_meta(
        &styled_line,
        max_width.max(8),
        Some(first_pfx),
        Some(&cont_pfx),
        true,
    )
}

pub(super) fn render_code_fence_footer(
    indent: usize,
    max_width: u16,
    theme: &ThemePalette,
) -> Line<'static> {
    let frame_w = usize::from(max_width.clamp(8, MAX_CODE_FRAME_WIDTH)).saturating_sub(indent);
    let bottom_w = frame_w.saturating_sub(1);
    Line::from(Span::styled(
        format!("{}╰{}", " ".repeat(indent), "─".repeat(bottom_w)),
        theme.code_fence,
    ))
}

pub(super) fn render_fenced_code_block_with_meta(
    lang: &str,
    code: &str,
    indent: usize,
    max_width: u16,
    theme: &ThemePalette,
    opts: MarkdownRenderOptions,
) -> Vec<(Line<'static>, VisualLineMeta)> {
    let lang_lower = lang.to_ascii_lowercase();
    let raw_lines: Vec<&str> = code.trim_end_matches('\n').lines().collect();
    let body_lines = if raw_lines.is_empty() {
        vec![""]
    } else {
        raw_lines
    };
    let line_count = body_lines.len();
    let gutter_w = opts
        .show_line_numbers
        .then(|| line_count.to_string().len().max(2));

    let mut out = Vec::with_capacity(line_count + 2);
    out.push((
        render_code_fence_header(lang, Some(line_count), indent, max_width, theme),
        VisualLineMeta::default(),
    ));

    let mut highlighter = FenceHighlighter::new(&lang_lower, theme.is_light);
    for (idx, raw) in body_lines.iter().enumerate() {
        out.extend(render_code_fence_body_line_with_meta(
            raw,
            highlighter.as_mut(),
            Some(idx + 1),
            gutter_w,
            indent,
            max_width,
            theme,
        ));
    }

    out.push((
        render_code_fence_footer(indent, max_width, theme),
        VisualLineMeta::default(),
    ));
    out
}
