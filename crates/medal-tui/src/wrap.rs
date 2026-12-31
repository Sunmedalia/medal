//! 基于 `unicode-segmentation` 与 `unicode-width` 的字素聚类、词边界折行与截断引擎
//! （兼容 CJK 双宽字符、Emoji/ZWJ 组合序列、悬挂缩进与软折行元数据）。

use std::collections::BTreeMap;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::transcript::InlineHitZone;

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
    // 可打印 ASCII 每字节一列。控制符、组合字符和宽字符仍按完整字素处理。
    if text.bytes().all(|b| (b' '..=b'~').contains(&b)) {
        return text.len();
    }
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

fn is_cjk_breakable(grapheme: &str) -> bool {
    grapheme.chars().next().is_some_and(|ch| {
        matches!(
            ch as u32,
            0x1100..=0x11FF
                | 0x2E80..=0x2EFF
                | 0x2F00..=0x2FDF
                | 0x3000..=0x30FF
                | 0x3130..=0x318F
                | 0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xAC00..=0xD7AF
                | 0xF900..=0xFAFF
                | 0xFE30..=0xFE4F
                | 0xFF00..=0xFFEF
                | 0x20000..=0x2FA1F
        )
    })
}

#[derive(Clone)]
struct StyledGrapheme<'a> {
    text: &'a str,
    width: usize,
    style: Style,
    orig_start: usize,
    orig_end: usize,
}

enum WrapToken<'a> {
    Newline,
    Space(StyledGrapheme<'a>),
    Word(Vec<StyledGrapheme<'a>>, usize),
}

fn tokenize_styled_line<'a>(line: &'a Line<'static>, start_col: usize) -> Vec<WrapToken<'a>> {
    let mut tokens = Vec::new();
    let mut cur_word: Vec<StyledGrapheme<'a>> = Vec::new();
    let mut cur_word_w = 0usize;
    let mut orig_col = start_col;

    let flush_word = |tokens: &mut Vec<WrapToken<'a>>,
                      word: &mut Vec<StyledGrapheme<'a>>,
                      word_w: &mut usize| {
        if !word.is_empty() {
            tokens.push(WrapToken::Word(std::mem::take(word), *word_w));
            *word_w = 0;
        }
    };

    for span in &line.spans {
        let style = line.style.patch(span.style);
        for g in span.content.graphemes(true) {
            if g == "\n" || g == "\r\n" {
                flush_word(&mut tokens, &mut cur_word, &mut cur_word_w);
                tokens.push(WrapToken::Newline);
                continue;
            }
            let is_ws = g == "\t" || g.chars().all(char::is_whitespace);
            let width = grapheme_display_width(g);
            let is_cjk = is_cjk_breakable(g);
            let orig_start = orig_col;
            let orig_end = orig_col.saturating_add(width);
            orig_col = orig_end;
            let sg = StyledGrapheme {
                text: g,
                width,
                style,
                orig_start,
                orig_end,
            };
            if is_ws {
                flush_word(&mut tokens, &mut cur_word, &mut cur_word_w);
                tokens.push(WrapToken::Space(sg));
            } else if is_cjk {
                flush_word(&mut tokens, &mut cur_word, &mut cur_word_w);
                tokens.push(WrapToken::Word(vec![sg], width));
            } else {
                cur_word_w = cur_word_w.saturating_add(width);
                cur_word.push(sg);
            }
        }
    }
    flush_word(&mut tokens, &mut cur_word, &mut cur_word_w);
    tokens
}

struct HitZoneTracker<'a> {
    zones: &'a [InlineHitZone],
    bounds: BTreeMap<(usize, usize), (usize, usize)>,
}

impl<'a> HitZoneTracker<'a> {
    fn new(zones: &'a [InlineHitZone], first_prefix_width: usize) -> Self {
        let mut bounds = BTreeMap::new();
        if first_prefix_width > 0 {
            for (hz_idx, hz) in zones.iter().enumerate() {
                let s = usize::from(hz.col_start);
                let e = usize::from(hz.col_end).min(first_prefix_width);
                if e > s {
                    bounds.insert((hz_idx, 0), (s, e));
                }
            }
        }
        Self { zones, bounds }
    }

    fn record(
        &mut self,
        vis_row: usize,
        vis_start: usize,
        vis_end: usize,
        orig_start: usize,
        orig_end: usize,
    ) {
        if vis_end <= vis_start || orig_end <= orig_start {
            return;
        }
        for (hz_idx, hz) in self.zones.iter().enumerate() {
            let hz_start = usize::from(hz.col_start);
            let hz_end = usize::from(hz.col_end);
            if orig_end > hz_start && orig_start < hz_end {
                self.bounds
                    .entry((hz_idx, vis_row))
                    .and_modify(|(lo, hi)| {
                        *lo = (*lo).min(vis_start);
                        *hi = (*hi).max(vis_end);
                    })
                    .or_insert((vis_start, vis_end));
            }
        }
    }

    fn into_hit_zones(self, base_visual_row: usize, max_width: u16) -> Vec<InlineHitZone> {
        let mut out = Vec::with_capacity(self.bounds.len());
        for ((hz_idx, vis_row), (lo, hi)) in self.bounds {
            let col_start = u16::try_from(lo).unwrap_or(max_width).min(max_width);
            let col_end = u16::try_from(hi).unwrap_or(max_width).min(max_width);
            if col_end > col_start {
                out.push(InlineHitZone {
                    line_offset: base_visual_row.saturating_add(vis_row),
                    col_start,
                    col_end,
                    action: self.zones[hz_idx].action,
                });
            }
        }
        out
    }
}

struct RowBuilder<'a> {
    result: Vec<(Line<'static>, VisualLineMeta)>,
    cur_spans: Vec<Span<'static>>,
    cur_text: String,
    cur_style: Style,
    cur_width: usize,
    cur_gutter: (usize, usize),
    decorative_prefix: bool,
    has_content_on_row: bool,
    max_cols: usize,
    cont_prefix: Option<Span<'static>>,
    cont_prefix_width: usize,
    hit_tracker: Option<HitZoneTracker<'a>>,
}

impl<'a> RowBuilder<'a> {
    fn new(
        max_cols: usize,
        first_prefix: Option<Span<'static>>,
        cont_prefix: Option<&Span<'static>>,
        decorative_prefix: bool,
        hit_zones: Option<&'a [InlineHitZone]>,
    ) -> Self {
        let mut cur_spans = Vec::new();
        let mut cur_width = 0usize;
        let mut cur_gutter = (0usize, 0usize);
        if let Some(prefix) = first_prefix {
            cur_width = display_width(prefix.content.as_ref());
            if decorative_prefix {
                cur_gutter = (1, cur_width);
            }
            cur_spans.push(prefix);
        }
        let cont_prefix_width = cont_prefix.map_or(0, |s| display_width(s.content.as_ref()));
        let hit_tracker = hit_zones
            .filter(|z| !z.is_empty())
            .map(|z| HitZoneTracker::new(z, cur_width));
        Self {
            result: Vec::new(),
            cur_spans,
            cur_text: String::new(),
            cur_style: Style::default(),
            cur_width,
            cur_gutter,
            decorative_prefix,
            has_content_on_row: false,
            max_cols,
            cont_prefix: cont_prefix.cloned(),
            cont_prefix_width,
            hit_tracker,
        }
    }

    fn flush_segment(&mut self) {
        if !self.cur_text.is_empty() {
            self.cur_spans.push(Span::styled(
                std::mem::take(&mut self.cur_text),
                self.cur_style,
            ));
        }
    }

    fn newline(&mut self, force_cont_prefix: bool, soft_wrap: bool) {
        self.flush_segment();
        self.result.push((
            Line::from(std::mem::take(&mut self.cur_spans)),
            VisualLineMeta {
                soft_wrap_next: soft_wrap,
                gutter_spans: self.cur_gutter.0,
                gutter_width: self.cur_gutter.1,
            },
        ));
        self.cur_width = 0;
        self.cur_gutter = (0, 0);
        self.has_content_on_row = false;
        if let Some(ref prefix) = self.cont_prefix
            && (force_cont_prefix || self.cont_prefix_width < self.max_cols)
        {
            self.cur_width = self.cont_prefix_width;
            if self.decorative_prefix {
                self.cur_gutter = (1, self.cont_prefix_width);
            }
            self.cur_spans.push(prefix.clone());
        }
    }

    fn push_grapheme(&mut self, sg: &StyledGrapheme<'_>) {
        if sg.style != self.cur_style {
            self.flush_segment();
            self.cur_style = sg.style;
        }
        let vis_row = self.result.len();
        let vis_start = self.cur_width;
        if sg.text == "\t" {
            self.cur_text.push_str("    ");
        } else {
            self.cur_text.push_str(sg.text);
        }
        self.cur_width = self.cur_width.saturating_add(sg.width);
        if let Some(tracker) = &mut self.hit_tracker {
            tracker.record(
                vis_row,
                vis_start,
                self.cur_width,
                sg.orig_start,
                sg.orig_end,
            );
        }
        self.has_content_on_row = true;
    }

    fn finish(
        mut self,
        line_style: Style,
    ) -> (
        Vec<(Line<'static>, VisualLineMeta)>,
        Option<HitZoneTracker<'a>>,
    ) {
        self.flush_segment();
        if !self.cur_spans.is_empty() || self.result.is_empty() {
            self.result.push((
                Line::from(self.cur_spans),
                VisualLineMeta {
                    soft_wrap_next: false,
                    gutter_spans: self.cur_gutter.0,
                    gutter_width: self.cur_gutter.1,
                },
            ));
        }
        // 字素样式只覆盖有文本的列，二次折行后还需保留整行背景。
        if let Some(bg) = line_style.bg {
            for (line, _) in &mut self.result {
                line.style.bg = Some(bg);
            }
        }
        (self.result, self.hit_tracker)
    }
}

fn wrap_line_internal<'a>(
    line: &Line<'static>,
    max_width: u16,
    first_prefix: Option<Span<'static>>,
    cont_prefix: Option<&Span<'static>>,
    decorative_prefix: bool,
    start_col: usize,
    hit_zones: Option<&'a [InlineHitZone]>,
) -> (
    Vec<(Line<'static>, VisualLineMeta)>,
    Option<HitZoneTracker<'a>>,
) {
    let max_cols = usize::from(max_width.max(1));
    let mut b = RowBuilder::new(
        max_cols,
        first_prefix,
        cont_prefix,
        decorative_prefix,
        hit_zones,
    );
    // 绝大多数历史短行只有一个样式块，无需为每个字素建立临时分词对象。
    // 有点击区域时仍逐字素记录原列到屏幕坐标的映射。
    if hit_zones.is_none()
        && let [span] = line.spans.as_slice()
        && !span.content.is_empty()
        && !span.content.contains(['\t', '\r', '\n'])
        && b.cur_width.saturating_add(display_width(&span.content)) <= max_cols
    {
        b.cur_spans.push(Span::styled(
            span.content.clone(),
            line.style.patch(span.style),
        ));
        return b.finish(line.style);
    }
    let tokens = tokenize_styled_line(line, start_col);

    let cont_budget = if b.cont_prefix.is_some() && b.cont_prefix_width < max_cols {
        max_cols.saturating_sub(b.cont_prefix_width)
    } else {
        max_cols
    };

    for token in tokens {
        match token {
            WrapToken::Newline => {
                b.newline(true, false);
            }
            WrapToken::Space(sg) => {
                if b.cur_width > 0 && b.cur_width.saturating_add(sg.width) > max_cols {
                    // 正常列宽下空白触发软换行时不把空格孤立带到下一行行首；
                    // 极窄宽度（max_cols == 1）下保留空白以保证逐格折行一致。
                    if max_cols == 1 {
                        b.newline(false, true);
                        b.push_grapheme(&sg);
                    } else {
                        b.newline(false, true);
                    }
                } else {
                    b.push_grapheme(&sg);
                }
            }
            WrapToken::Word(graphemes, word_w) => {
                // 若整词放在当前行会超宽，且当前行已有正文，并且整词在新行能够完整放下，则优先在词边界换行
                if b.has_content_on_row
                    && b.cur_width.saturating_add(word_w) > max_cols
                    && word_w <= cont_budget
                {
                    b.newline(false, true);
                }

                for sg in &graphemes {
                    if b.cur_width > 0 && b.cur_width.saturating_add(sg.width) > max_cols {
                        b.newline(false, true);
                    }
                    b.push_grapheme(sg);
                }
            }
        }
    }

    b.finish(line.style)
}

/// 将单条带样式 [`Line`] 按 `max_width` 进行词边界与字素簇安全折行，并输出软折行与装饰槽元数据。
pub(crate) fn wrap_line_with_meta(
    line: &Line<'static>,
    max_width: u16,
    first_prefix: Option<Span<'static>>,
    cont_prefix: Option<&Span<'static>>,
    decorative_prefix: bool,
) -> Vec<(Line<'static>, VisualLineMeta)> {
    wrap_line_internal(
        line,
        max_width,
        first_prefix,
        cont_prefix,
        decorative_prefix,
        0,
        None,
    )
    .0
}

/// 若已渲染视觉行宽度超出 `max_width`，将其再折行并保留原有的装饰槽和软折尾标记。
pub(crate) fn rewrap_visual_line_with_meta(
    line: Line<'static>,
    meta: VisualLineMeta,
    max_width: u16,
) -> Vec<(Line<'static>, VisualLineMeta)> {
    rewrap_visual_line_with_hit_zones(line, meta, max_width, 0, &[]).0
}

/// 若已渲染视觉行宽度超出 `max_width`，将其再折行并精确重映射该逻辑行上的所有 [`InlineHitZone`] 到实际视觉行与列区间。
pub(crate) fn rewrap_visual_line_with_hit_zones(
    line: Line<'static>,
    meta: VisualLineMeta,
    max_width: u16,
    base_visual_row: usize,
    line_hit_zones: &[InlineHitZone],
) -> (Vec<(Line<'static>, VisualLineMeta)>, Vec<InlineHitZone>) {
    let total_w: usize = line
        .spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    if total_w <= usize::from(max_width.max(1)) {
        let mapped = line_hit_zones
            .iter()
            .filter_map(|hz| {
                let col_start = hz.col_start.min(max_width);
                let col_end = hz.col_end.min(max_width);
                (col_end > col_start).then_some(InlineHitZone {
                    line_offset: base_visual_row,
                    col_start,
                    col_end,
                    action: hz.action,
                })
            })
            .collect();
        return (vec![(line, meta)], mapped);
    }
    let hz_opt = (!line_hit_zones.is_empty()).then_some(line_hit_zones);
    let (mut wrapped, tracker) = if meta.gutter_spans == 1 && !line.spans.is_empty() {
        let first_prefix = line.spans[0].clone();
        let prefix_w = display_width(first_prefix.content.as_ref());
        let body = Line::from(line.spans[1..].to_vec()).style(line.style);
        wrap_line_internal(
            &body,
            max_width,
            Some(first_prefix),
            None,
            true,
            prefix_w,
            hz_opt,
        )
    } else {
        wrap_line_internal(&line, max_width, None, None, false, 0, hz_opt)
    };
    if let Some((_, last_meta)) = wrapped.last_mut() {
        last_meta.soft_wrap_next = meta.soft_wrap_next;
    }
    let mapped = tracker.map_or_else(Vec::new, |t| t.into_hit_zones(base_visual_row, max_width));
    (wrapped, mapped)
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

/// 将单行文本按显示列宽在字素边界安全截断并在超出时附带省略号。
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

/// 将带样式的 [`Line`] 在字素边界截断到指定宽度（超出时保留省略号）。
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
    fn short_line_matches_grapheme_layout_including_prefix_and_style() {
        use ratatui::style::{Color, Modifier};
        for text in ["hello world", "中文 👩‍💻 e\u{301}", "a\tb", "a\r\nb", ""] {
            let line = Line::from(Span::styled(text, Style::default().fg(Color::Green)))
                .style(Style::default().add_modifier(Modifier::BOLD));
            for width in [1, 7, 80] {
                let prefix = Span::raw("▎ ");
                let normal =
                    wrap_line_with_meta(&line, width, Some(prefix.clone()), Some(&prefix), true);
                let tracked = wrap_line_internal(
                    &line,
                    width,
                    Some(prefix.clone()),
                    Some(&prefix),
                    true,
                    0,
                    Some(&[]),
                )
                .0;
                assert_eq!(normal, tracked);
            }
        }
    }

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
    fn wraps_english_words_on_word_boundaries_and_preserves_graphemes() {
        let line = Line::from("alpha beta gamma");
        let wrapped = wrap_line(&line, 11, None, None);
        let rows: Vec<String> = wrapped
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(rows.len(), 2, "rows: {rows:?}");
        assert!(rows[0].trim_end() == "alpha beta", "row0: {:?}", rows[0]);
        assert_eq!(rows[1], "gamma");

        // ZWJ emoji cluster must never be split mid-cluster when truncating or wrapping
        let family = "👨‍👩‍👧‍👦";
        let txt = format!("hi {family} end");
        let trunc = truncate_str_to_width(&txt, 5);
        assert!(trunc.ends_with('…'));
        assert!(!trunc.contains('\u{200d}'));

        let combining = "cafe\u{0301} next";
        let w = wrap_line(&Line::from(combining), 5, None, None);
        let w_rows: Vec<String> = w
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert_eq!(w_rows[0].trim_end(), "cafe\u{0301}");
        assert_eq!(w_rows[1], "next");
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
