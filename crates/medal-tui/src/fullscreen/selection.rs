use super::{
    Buffer, FullscreenMouseOutcome, FullscreenState, Line, Modifier, ThemePalette,
    UnicodeSegmentation, VisualLineMeta, display_width, grapheme_display_width,
};

/// `/fullscreen` 对话区中以文档视觉行和显示列定位的文本坐标。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPoint {
    /// 全局视觉行号（从 `0` 开始）。
    pub row: usize,
    /// 相对正文区左侧的视觉列号（从 `0` 开始，不含右侧滚动条）。
    pub col: u16,
}

/// `/fullscreen` 对话区内的文档锚定文本选区。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextSelection {
    /// 选区固定锚点。
    pub anchor: TextPoint,
    /// 选区活动端。
    pub head: TextPoint,
    /// 是否正处于左键按住拖拽中。
    pub dragging: bool,
}

impl TextSelection {
    /// 返回按文档前后顺序归一化后的 `(起点, 终点)`。
    pub fn normalized(self) -> (TextPoint, TextPoint) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

impl FullscreenState {
    /// 当前是否存在非空选区高亮。
    pub const fn has_selection(&self) -> bool {
        self.selection.is_some()
    }

    /// 清除当前文本选区高亮，若有清除则返回 `true`。
    pub fn clear_selection(&mut self) -> bool {
        self.press = None;
        self.selection.take().is_some()
    }

    pub(super) fn line_with_meta(
        &self,
        global_row: usize,
    ) -> Option<(&Line<'static>, VisualLineMeta)> {
        let history_len = self.line_cache.as_ref().map_or(0, |c| c.total_lines);
        if global_row < history_len {
            return self
                .line_cache
                .as_ref()
                .and_then(|c| c.line_with_meta(global_row));
        }
        let r1 = global_row - history_len;
        if let Some(line) = self.last_thinking_lines.get(r1) {
            let meta = self.last_thinking_meta.get(r1).copied().unwrap_or_default();
            return Some((line, meta));
        }
        let r2 = r1 - self.last_thinking_lines.len();
        let md_committed = self.streaming_cache.committed_lines();
        if let Some(line) = md_committed.get(r2) {
            let meta = self
                .streaming_cache
                .committed_meta()
                .get(r2)
                .copied()
                .unwrap_or_default();
            return Some((line, meta));
        }
        let r3 = r2 - md_committed.len();
        let md_tail = self.streaming_cache.tail_lines();
        if let Some(line) = md_tail.get(r3) {
            let meta = self
                .streaming_cache
                .tail_meta()
                .get(r3)
                .copied()
                .unwrap_or_default();
            return Some((line, meta));
        }
        let r4 = r3 - md_tail.len();
        self.last_tools_lines.get(r4).map(|line| {
            let meta = self.last_tools_meta.get(r4).copied().unwrap_or_default();
            (line, meta)
        })
    }

    /// 按当前文档选区从视觉行缓存中提取干净文本（自动去除装饰槽并还原软折行）。
    pub fn extract_selected_text(&self, _theme: &ThemePalette) -> Option<String> {
        let sel = self.selection?;
        let (start, end) = sel.normalized();
        if start.row == end.row {
            let (line, meta) = self.line_with_meta(start.row)?;
            let slice = extract_line_slice(line, meta, start.col, Some(end.col), false);
            return (!slice.is_empty()).then_some(slice);
        }

        let mut out = String::new();
        let mut prev_soft = false;
        let mut any_row = false;
        for row in start.row..=end.row {
            let Some((line, meta)) = self.line_with_meta(row) else {
                break;
            };
            let col_start = if row == start.row { start.col } else { 0 };
            let col_end = if row == end.row { Some(end.col) } else { None };
            let part = extract_line_slice(line, meta, col_start, col_end, row > start.row);
            if any_row && !prev_soft {
                out.push('\n');
            }
            out.push_str(&part);
            prev_soft = meta.soft_wrap_next;
            any_row = true;
        }
        (!out.is_empty()).then_some(out)
    }

    pub(super) fn point_for_clamped_pointer(&self, col: u16, row: u16) -> TextPoint {
        let pane = self.last_pane_rect;
        let rel_row = if row < pane.y {
            0
        } else {
            usize::from(row - pane.y).min(usize::from(pane.height.saturating_sub(1)))
        };
        let global_row = self
            .scroll
            .saturating_add(rel_row)
            .min(self.last_total_lines.saturating_sub(1));
        let rel_col = if col < pane.x {
            0
        } else {
            col.saturating_sub(pane.x).min(pane.width.saturating_sub(1))
        };
        TextPoint {
            row: global_row,
            col: rel_col,
        }
    }

    pub(super) fn try_multi_click_select(
        &mut self,
        pt: TextPoint,
        click_count: u8,
        theme: &ThemePalette,
    ) -> FullscreenMouseOutcome {
        let Some((line, meta)) = self.line_with_meta(pt.row) else {
            return FullscreenMouseOutcome::None;
        };
        let bounds = if click_count == 2 {
            word_bounds_at(line, pt.col, meta)
        } else {
            line_bounds(line, meta)
        };
        let Some((lo, hi)) = bounds else {
            return FullscreenMouseOutcome::None;
        };
        self.selection = Some(TextSelection {
            anchor: TextPoint {
                row: pt.row,
                col: lo,
            },
            head: TextPoint {
                row: pt.row,
                col: hi,
            },
            dragging: false,
        });
        self.extract_selected_text(theme)
            .map_or(FullscreenMouseOutcome::None, FullscreenMouseOutcome::Copied)
    }
}
#[expect(clippy::too_many_arguments, reason = "internal selection highlighter")]
pub(super) fn apply_selection_highlight(
    line: &Line<'_>,
    global_row: usize,
    sel_start: TextPoint,
    sel_end: TextPoint,
    pane_x: u16,
    y: u16,
    body_w: u16,
    buf: &mut Buffer,
) {
    let max_col = body_w.saturating_sub(1);
    let line_w = line
        .spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum::<usize>()
        .min(usize::from(body_w));
    let line_last_col = u16::try_from(line_w.saturating_sub(1)).unwrap_or(0);

    let (vis_lo, vis_hi) = if sel_start.row == sel_end.row {
        (sel_start.col.min(max_col), sel_end.col.min(max_col))
    } else if global_row == sel_start.row {
        let hi = line_last_col.max(sel_start.col).min(max_col);
        (sel_start.col.min(max_col), hi)
    } else if global_row < sel_end.row {
        (0, line_last_col.min(max_col))
    } else {
        (0, sel_end.col.min(max_col))
    };

    let mut lo = vis_lo.min(vis_hi);
    let mut hi = vis_lo.max(vis_hi).min(max_col);
    if lo > 0
        && buf
            .cell((pane_x.saturating_add(lo - 1), y))
            .is_some_and(|c| display_width(c.symbol()) > 1)
    {
        lo -= 1;
    }
    if hi < max_col
        && buf
            .cell((pane_x.saturating_add(hi), y))
            .is_some_and(|c| display_width(c.symbol()) > 1)
    {
        hi += 1;
    }
    for col in lo..=hi {
        if let Some(cell) = buf.cell_mut((pane_x.saturating_add(col), y)) {
            let st = cell.style().add_modifier(Modifier::REVERSED);
            cell.set_style(st);
        }
    }
}

pub(super) fn extract_line_slice(
    line: &Line<'_>,
    meta: VisualLineMeta,
    col_start: u16,
    col_end_inclusive: Option<u16>,
    force_skip_gutter: bool,
) -> String {
    let c_lo = usize::from(col_start);
    let c_hi = col_end_inclusive.map(usize::from);
    if force_skip_gutter && meta.gutter_spans > 0 && c_hi.is_some_and(|e| e < meta.gutter_width) {
        return String::new();
    }
    let skip_gutter = meta.gutter_spans > 0
        && c_lo < meta.gutter_width
        && (force_skip_gutter || c_hi.is_none_or(|end| end >= meta.gutter_width));

    let start_span = if skip_gutter {
        meta.gutter_spans.min(line.spans.len())
    } else {
        0
    };
    let mut cur_col = if skip_gutter { meta.gutter_width } else { 0 };
    let total_w: usize = line
        .spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();

    let mut out = String::new();
    let mut prev_included = false;
    for span in line.spans.iter().skip(start_span) {
        for g in span.content.graphemes(true) {
            let w = grapheme_display_width(g);
            if w == 0 {
                if prev_included {
                    out.push_str(g);
                }
                continue;
            }
            let ch_start = cur_col;
            let ch_end = cur_col.saturating_add(w);
            cur_col = ch_end;
            let overlap = ch_end > c_lo && c_hi.is_none_or(|end| ch_start <= end);
            if overlap {
                out.push_str(g);
                prev_included = true;
            } else {
                prev_included = false;
            }
        }
    }

    if !meta.soft_wrap_next && c_hi.is_none_or(|end| end.saturating_add(1) >= total_w) {
        let trimmed_len = out.trim_end_matches(' ').len();
        out.truncate(trimmed_len);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WordCharClass {
    Space,
    WordOrPath,
    Punct,
}

fn classify_word_grapheme(g: &str) -> WordCharClass {
    if g.chars().all(char::is_whitespace) {
        WordCharClass::Space
    } else if g
        .chars()
        .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.' | '/' | '~' | '@' | ':'))
    {
        WordCharClass::WordOrPath
    } else {
        WordCharClass::Punct
    }
}

fn indexed_body_graphemes<'a>(
    line: &'a Line<'a>,
    meta: VisualLineMeta,
) -> Vec<(&'a str, usize, usize)> {
    let mut cur_col = meta.gutter_width;
    let mut out = Vec::new();
    for span in line.spans.iter().skip(meta.gutter_spans) {
        for g in span.content.graphemes(true) {
            let w = grapheme_display_width(g);
            if w == 0 {
                continue;
            }
            let start = cur_col;
            let end = cur_col.saturating_add(w);
            cur_col = end;
            out.push((g, start, end));
        }
    }
    out
}

pub(super) fn word_bounds_at(
    line: &Line<'_>,
    col: u16,
    meta: VisualLineMeta,
) -> Option<(u16, u16)> {
    let graphemes = indexed_body_graphemes(line, meta);
    let c = usize::from(col);
    let hit = graphemes
        .iter()
        .position(|(_, start, end)| c >= *start && c < *end)?;
    let cls = classify_word_grapheme(graphemes[hit].0);
    if cls == WordCharClass::Space {
        return None;
    }

    let mut lo = hit;
    while lo > 0 && classify_word_grapheme(graphemes[lo - 1].0) == cls {
        lo -= 1;
    }
    let mut hi = hit;
    while hi + 1 < graphemes.len() && classify_word_grapheme(graphemes[hi + 1].0) == cls {
        hi += 1;
    }
    if cls == WordCharClass::WordOrPath {
        while lo < hi && graphemes[lo].0 == ":" && graphemes.get(lo + 1).is_some_and(|n| n.0 != ":")
        {
            lo += 1;
        }
        while hi > lo
            && matches!(graphemes[hi].0, "." | ":")
            && graphemes[hi - 1].0 != graphemes[hi].0
        {
            hi -= 1;
        }
    }
    Some((
        u16::try_from(graphemes[lo].1).ok()?,
        u16::try_from(graphemes[hi].2.saturating_sub(1)).ok()?,
    ))
}

pub(super) fn line_bounds(line: &Line<'_>, meta: VisualLineMeta) -> Option<(u16, u16)> {
    let graphemes = indexed_body_graphemes(line, meta);
    let first = graphemes.first()?;
    let last_idx = graphemes
        .iter()
        .rposition(|(g, _, _)| !g.chars().all(char::is_whitespace))?;
    Some((
        u16::try_from(first.1).ok()?,
        u16::try_from(graphemes[last_idx].2.saturating_sub(1)).ok()?,
    ))
}

#[test]
fn selecting_either_cell_preserves_a_wide_grapheme() {
    let line = Line::from("a中b");
    for col in 1..=2 {
        assert_eq!(
            extract_line_slice(&line, VisualLineMeta::default(), col, Some(col), false),
            "中"
        );
    }
}
