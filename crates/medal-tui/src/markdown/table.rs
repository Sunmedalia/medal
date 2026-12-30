//! GFM 对齐换行 Markdown 表格构建与列宽分配渲染器。

use pulldown_cmark::Alignment;
use ratatui::text::{Line, Span};

use crate::theme::ThemePalette;
use crate::wrap::{display_width, wrap_line};

pub(super) struct TableBuilder {
    pub(super) alignments: Vec<Alignment>,
    pub(super) rows: Vec<Vec<Vec<Span<'static>>>>,
    pub(super) current_row: Vec<Vec<Span<'static>>>,
    pub(super) current_cell: Vec<Span<'static>>,
}

impl TableBuilder {
    pub(super) fn new(alignments: Vec<Alignment>) -> Self {
        Self {
            alignments,
            rows: Vec::new(),
            current_row: Vec::new(),
            current_cell: Vec::new(),
        }
    }

    pub(super) fn start_row(&mut self) {
        self.current_row.clear();
    }

    pub(super) fn end_row(&mut self) {
        if !self.current_row.is_empty() {
            self.rows.push(std::mem::take(&mut self.current_row));
        }
    }

    pub(super) fn start_cell(&mut self) {
        self.current_cell.clear();
    }

    pub(super) fn end_cell(&mut self) {
        let mut cell = std::mem::take(&mut self.current_cell);
        if let Some(first) = cell.first_mut() {
            let trimmed = first.content.trim_start().to_owned();
            first.content = trimmed.into();
        }
        if let Some(last) = cell.last_mut() {
            let trimmed = last.content.trim_end().to_owned();
            last.content = trimmed.into();
        }
        cell.retain(|s| !s.content.is_empty());
        self.current_row.push(cell);
    }

    pub(super) fn push_span(&mut self, span: Span<'static>) {
        self.current_cell.push(span);
    }

    pub(super) fn render(self, max_width: u16, theme: &ThemePalette) -> Vec<Line<'static>> {
        if self.rows.is_empty() {
            return Vec::new();
        }
        let col_count = self.rows.iter().map(Vec::len).max().unwrap_or(0);
        if col_count == 0 {
            return Vec::new();
        }
        let widths = allocate_table_widths(&self.rows, col_count, max_width);
        let top_seg: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();

        let mut out = Vec::with_capacity(self.rows.len() * 2 + 2);
        out.push(Line::from(Span::styled(
            format!("╭─{}─╮", top_seg.join("─┬─")),
            theme.table_border,
        )));

        for (row_idx, row) in self.rows.iter().enumerate() {
            let wrapped_cols: Vec<Vec<Line<'static>>> = widths
                .iter()
                .enumerate()
                .map(|(col_idx, col_w)| {
                    let cell_spans = row.get(col_idx).cloned().unwrap_or_default();
                    let col_u16 = u16::try_from(*col_w).unwrap_or(u16::MAX).max(1);
                    wrap_line(&Line::from(cell_spans), col_u16, None, None)
                })
                .collect();
            let row_h = wrapped_cols.iter().map(Vec::len).max().unwrap_or(1).max(1);
            for sub in 0..row_h {
                out.push(render_table_visual_row(
                    row_idx == 0,
                    sub,
                    &wrapped_cols,
                    &widths,
                    &self.alignments,
                    theme,
                ));
            }
            if row_idx == 0 && self.rows.len() > 1 {
                out.push(Line::from(Span::styled(
                    format!("├─{}─┤", top_seg.join("─┼─")),
                    theme.table_border,
                )));
            }
        }

        out.push(Line::from(Span::styled(
            format!("╰─{}─╯", top_seg.join("─┴─")),
            theme.table_border,
        )));
        out
    }
}

fn allocate_table_widths(
    rows: &[Vec<Vec<Span<'static>>>],
    col_count: usize,
    max_width: u16,
) -> Vec<usize> {
    let overhead = col_count.saturating_mul(3).saturating_add(1);
    let min_col = if overhead.saturating_add(col_count.saturating_mul(3)) <= usize::from(max_width)
    {
        3
    } else {
        1
    };
    let mut widths = vec![min_col; col_count];
    for row in rows {
        for (idx, cell) in row.iter().enumerate() {
            let w: usize = cell.iter().map(|s| display_width(s.content.as_ref())).sum();
            widths[idx] = widths[idx].max(w);
        }
    }
    let budget = usize::from(max_width)
        .saturating_sub(overhead)
        .max(col_count.saturating_mul(min_col));
    let mut total: usize = widths.iter().sum();
    while total > budget {
        let Some((widest_idx, _)) = widths
            .iter()
            .enumerate()
            .filter(|(_, w)| **w > min_col)
            .max_by_key(|(_, w)| **w)
        else {
            break;
        };
        widths[widest_idx] = widths[widest_idx].saturating_sub(1);
        total = total.saturating_sub(1);
    }
    widths
}

fn line_display_width(line: &Line<'_>) -> usize {
    line.spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum()
}

fn render_table_visual_row(
    is_header: bool,
    sub_row: usize,
    wrapped_cols: &[Vec<Line<'static>>],
    widths: &[usize],
    alignments: &[Alignment],
    theme: &ThemePalette,
) -> Line<'static> {
    let mut spans = vec![Span::styled("│ ", theme.table_border)];
    for (col_idx, col_w) in widths.iter().enumerate() {
        let line_opt = wrapped_cols
            .get(col_idx)
            .and_then(|lines| lines.get(sub_row));
        let line_w = line_opt.map_or(0, line_display_width);
        let pad_total = col_w.saturating_sub(line_w);
        let align = alignments.get(col_idx).copied().unwrap_or(Alignment::None);
        let (left_pad, right_pad) = match align {
            Alignment::Right => (pad_total, 0),
            Alignment::Center => (pad_total / 2, pad_total - (pad_total / 2)),
            Alignment::Left | Alignment::None => (0, pad_total),
        };
        if left_pad > 0 {
            spans.push(Span::raw(" ".repeat(left_pad)));
        }
        if let Some(cell_line) = line_opt {
            for s in &cell_line.spans {
                let st = if is_header && s.style == theme.normal {
                    theme.table_header
                } else {
                    s.style
                };
                spans.push(Span::styled(s.content.clone(), st));
            }
        }
        if right_pad > 0 {
            spans.push(Span::raw(" ".repeat(right_pad)));
        }
        let border = if col_idx + 1 == widths.len() {
            " │"
        } else {
            " │ "
        };
        spans.push(Span::styled(border, theme.table_border));
    }
    Line::from(spans)
}
