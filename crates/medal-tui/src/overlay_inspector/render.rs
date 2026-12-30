//! `ToolInspector` 双标签详情抽屉的 Ratatui 渲染、滚动条与命中矩形裁剪辅助。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::chrome::render_key_hint_spans;
use crate::popup::escape_untrusted_text;
use crate::theme::ThemePalette;
use crate::transcript::TranscriptLog;
use crate::wrap::{display_width, truncate_line_to_width, truncate_str_to_width};

use super::content::{
    build_inspector_visual_lines, extract_entry_meta, extract_tab_plain_lines, format_bytes_human,
    format_inspector_title,
};
use super::{InspectorHitRects, InspectorTab, ToolInspectorOverlayState};

impl ToolInspectorOverlayState {
    /// 渲染 `ToolInspector` 双标签详情抽屉，搜索编辑态下返回硬件光标坐标。
    #[allow(clippy::too_many_lines)]
    pub fn render(
        &self,
        transcript: &TranscriptLog,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> Option<(u16, u16)> {
        self.last_hit_rects.set(InspectorHitRects::default());
        if area.width < 20 || area.height < 6 {
            self.last_body_meta.set((0, 0));
            if area.width > 0 && area.height > 0 {
                let notice = truncate_str_to_width("Inspector (Esc)", usize::from(area.width));
                Line::from(Span::styled(notice, theme.dim))
                    .render(Rect::new(area.x, area.y, area.width, 1), buf);
            }
            return None;
        }
        let Some(entry) = transcript.entries().get(self.entry_idx) else {
            self.last_body_meta.set((0, 0));
            let notice = truncate_str_to_width("Inspector (Esc)", usize::from(area.width));
            Line::from(Span::styled(notice, theme.dim))
                .render(Rect::new(area.x, area.y, area.width, 1), buf);
            return None;
        };

        let mut rects = InspectorHitRects::default();
        let expandables = transcript.expandable_indices();
        let pos = expandables
            .iter()
            .position(|&i| i == self.entry_idx)
            .map_or(1, |p| p + 1);
        let total_exp = expandables.len().max(1);

        // Row 0: Top title bar
        let title_y = area.y;
        let close_label = "[Esc close]";
        let close_w = display_width(close_label);
        let left_title = format_inspector_title(entry, pos, total_exp);
        let avail_top = usize::from(area.width).saturating_sub(2);
        let left_budget = avail_top.saturating_sub(close_w + 1);
        let clipped_left = truncate_str_to_width(&left_title, left_budget);
        let pad_top = avail_top
            .saturating_sub(display_width(&clipped_left))
            .saturating_sub(close_w);
        let close_x = area
            .x
            .saturating_add(u16::try_from(1 + display_width(&clipped_left) + pad_top).unwrap_or(0));
        rects.btn_close = Rect::new(close_x, title_y, u16::try_from(close_w).unwrap_or(0), 1);
        Line::from(vec![
            Span::styled(" ", theme.border_focus),
            Span::styled(clipped_left, theme.brand),
            Span::styled(" ".repeat(pad_top), theme.border_focus),
            Span::styled(close_label, theme.dim),
            Span::styled(" ", theme.border_focus),
        ])
        .render(Rect::new(area.x, title_y, area.width, 1), buf);

        // Row 1: Tab & metadata bar
        let tab_y = area.y.saturating_add(1);
        let cmd_count = extract_tab_plain_lines(entry, InspectorTab::Command).len();
        let out_count = extract_tab_plain_lines(entry, InspectorTab::Output).len();
        let (is_spilled, orig_bytes, cwd_meta, net_meta) = extract_entry_meta(entry);
        let cmd_tab_label = format!("[1: Command ({cmd_count}L)]");
        let out_tab_label = if is_spilled {
            format!("[2: Output ({out_count}L · spilled)]")
        } else {
            format!("[2: Output ({out_count}L)]")
        };
        let copy_label = "[c Copy]";
        let wrap_label = if self.wrap {
            "[w Wrap:on]"
        } else {
            "[w Wrap:off]"
        };

        let mut tab_spans = Vec::new();
        let mut cur_x = usize::from(area.x);
        let push_tab_text =
            |spans: &mut Vec<Span<'static>>, x: &mut usize, text: String, style: Style| {
                *x = x.saturating_add(display_width(&text));
                spans.push(Span::styled(text, style));
            };
        let push_tab_btn = |spans: &mut Vec<Span<'static>>,
                            x: &mut usize,
                            label: String,
                            style: Style,
                            y: u16|
         -> Rect {
            let w = display_width(&label);
            let rect = Rect::new(
                u16::try_from(*x).unwrap_or(u16::MAX),
                y,
                u16::try_from(w).unwrap_or(0),
                1,
            );
            *x = x.saturating_add(w);
            spans.push(Span::styled(label, style));
            rect
        };

        push_tab_text(&mut tab_spans, &mut cur_x, "  ".to_owned(), theme.dim);
        let cmd_style = if self.active_tab == InspectorTab::Command {
            theme.selection
        } else {
            theme.dim
        };
        let out_style = if self.active_tab == InspectorTab::Output {
            theme.selection
        } else {
            theme.dim
        };
        rects.tab_command =
            push_tab_btn(&mut tab_spans, &mut cur_x, cmd_tab_label, cmd_style, tab_y);
        push_tab_text(&mut tab_spans, &mut cur_x, "  ".to_owned(), theme.dim);
        rects.tab_output =
            push_tab_btn(&mut tab_spans, &mut cur_x, out_tab_label, out_style, tab_y);
        push_tab_text(&mut tab_spans, &mut cur_x, "   ".to_owned(), theme.dim);
        rects.btn_copy = push_tab_btn(
            &mut tab_spans,
            &mut cur_x,
            copy_label.to_owned(),
            theme.key_hint,
            tab_y,
        );
        push_tab_text(&mut tab_spans, &mut cur_x, " ".to_owned(), theme.dim);
        rects.btn_wrap = push_tab_btn(
            &mut tab_spans,
            &mut cur_x,
            wrap_label.to_owned(),
            theme.info,
            tab_y,
        );
        if let Some(cwd) = cwd_meta {
            push_tab_text(
                &mut tab_spans,
                &mut cur_x,
                format!("  cwd:{}", truncate_str_to_width(&cwd, 18)),
                theme.dim,
            );
        }
        if net_meta {
            push_tab_text(
                &mut tab_spans,
                &mut cur_x,
                "  net:on".to_owned(),
                theme.warn,
            );
        }
        truncate_line_to_width(&Line::from(tab_spans), area.width)
            .render(Rect::new(area.x, tab_y, area.width, 1), buf);

        // Optional Row 2: search bar OR spill load banner OR status notice
        let mut cursor_pos = None;
        let has_banner_row = self.searching
            || !self.search_query.is_empty()
            || is_spilled
            || self.status_msg.is_some();
        let mut body_y = area.y.saturating_add(2);

        if has_banner_row && area.height >= 7 {
            let banner_y = body_y;
            body_y = body_y.saturating_add(1);
            if self.searching || !self.search_query.is_empty() {
                cursor_pos = self.render_search_row(banner_y, area, buf, theme);
            } else if let Some((ref msg, is_err)) = self.status_msg {
                let st = if is_err { theme.error } else { theme.info };
                truncate_line_to_width(
                    &Line::from(vec![
                        Span::styled("  ", theme.dim),
                        Span::styled(escape_untrusted_text(msg), st),
                    ]),
                    area.width,
                )
                .render(Rect::new(area.x, banner_y, area.width, 1), buf);
            } else if is_spilled {
                rects.btn_load_spill =
                    self.render_spill_banner(banner_y, area, orig_bytes, buf, theme);
            }
        }

        // Scrollable body
        let footer_y = area.y.saturating_add(area.height.saturating_sub(1));
        let body_h = footer_y.saturating_sub(body_y);
        let body_rows = usize::from(body_h);
        let has_sb = area.width > 16;
        let content_w = if has_sb {
            area.width.saturating_sub(3) // 2 left pad + 1 scrollbar
        } else {
            area.width.saturating_sub(2)
        }
        .max(8);

        let active_logical = self.match_lines.get(self.active_match).copied();
        let (visual_lines, logical_to_visual) = build_inspector_visual_lines(
            entry,
            self.active_tab,
            content_w,
            self.wrap,
            self.h_scroll,
            &self.search_query,
            active_logical,
            theme,
        );
        let total_lines = visual_lines.len();
        self.last_body_meta.set((total_lines, body_rows));
        self.last_content_w.set(content_w);
        *self.last_logical_to_visual.borrow_mut() = logical_to_visual;
        let max_scroll = total_lines.saturating_sub(body_rows.max(1));
        let scroll = self.scroll.min(max_scroll);

        for row in 0..body_rows {
            let y = body_y.saturating_add(u16::try_from(row).unwrap_or(0));
            if let Some(line) = visual_lines.get(scroll + row) {
                let mut row_spans = vec![Span::styled("  ", theme.dim)];
                row_spans.extend(line.spans.clone());
                truncate_line_to_width(&Line::from(row_spans), area.width.saturating_sub(1))
                    .render(Rect::new(area.x, y, area.width.saturating_sub(1), 1), buf);
            }
        }

        if has_sb && body_rows > 0 && total_lines > body_rows {
            let sb_x = area.x.saturating_add(area.width.saturating_sub(1));
            let thumb_h =
                (body_rows.saturating_mul(body_rows) / total_lines.max(1)).clamp(1, body_rows);
            let track_avail = body_rows.saturating_sub(thumb_h);
            let thumb_top = scroll
                .min(max_scroll)
                .saturating_mul(track_avail)
                .checked_div(max_scroll)
                .unwrap_or(0);
            for row in 0..body_rows {
                let y = body_y.saturating_add(u16::try_from(row).unwrap_or(0));
                let is_thumb = row >= thumb_top && row < thumb_top + thumb_h;
                let (sym, st) = if is_thumb {
                    ("┃", theme.accent)
                } else {
                    ("│", theme.gauge_track)
                };
                if let Some(cell) = buf.cell_mut((sb_x, y)) {
                    cell.set_symbol(sym).set_style(st);
                }
            }
        }

        // Bottom key hints row
        let mut hints: Vec<(&str, &str)> = vec![
            ("Tab/1/2", "tab"),
            ("↑/↓", "scroll"),
            ("w", "wrap"),
            ("/", "search"),
            ("[/]", "entry"),
            ("c", "copy"),
            ("y", "cmd"),
        ];
        if is_spilled {
            hints.push(("l", "load spill"));
        }
        hints.push(("Esc", "close"));
        let avail_bottom = usize::from(area.width).saturating_sub(2);
        let hint_spans = render_key_hint_spans(&hints, theme, avail_bottom);
        let mut bottom_spans = vec![Span::styled(" ", theme.border_focus)];
        bottom_spans.extend(hint_spans);
        truncate_line_to_width(&Line::from(bottom_spans), area.width)
            .render(Rect::new(area.x, footer_y, area.width, 1), buf);

        rects.tab_command = clamp_hit_rect(rects.tab_command, area);
        rects.tab_output = clamp_hit_rect(rects.tab_output, area);
        rects.btn_copy = clamp_hit_rect(rects.btn_copy, area);
        rects.btn_wrap = clamp_hit_rect(rects.btn_wrap, area);
        rects.btn_load_spill = clamp_hit_rect(rects.btn_load_spill, area);
        rects.btn_close = clamp_hit_rect(rects.btn_close, area);
        self.last_hit_rects.set(rects);
        cursor_pos
    }

    fn render_search_row(
        &self,
        y: u16,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> Option<(u16, u16)> {
        let match_badge = if self.search_query.trim().is_empty() {
            String::new()
        } else if self.match_lines.is_empty() {
            "  (no matches)".to_owned()
        } else {
            format!(
                "  ({}/{} · n/N)",
                self.active_match.saturating_add(1),
                self.match_lines.len()
            )
        };
        let prompt = "  / ";
        let spans = vec![
            Span::styled(prompt, theme.input_focus),
            Span::styled(self.search_query.clone(), theme.normal),
            Span::styled(match_badge, theme.dim),
        ];
        truncate_line_to_width(&Line::from(spans), area.width)
            .render(Rect::new(area.x, y, area.width, 1), buf);
        if self.searching {
            let prefix_w = display_width(prompt);
            let before_cursor = self
                .search_query
                .get(..self.search_cursor.min(self.search_query.len()))
                .unwrap_or(&self.search_query);
            let cur_x = area
                .x
                .saturating_add(u16::try_from(prefix_w + display_width(before_cursor)).unwrap_or(0))
                .min(area.x.saturating_add(area.width.saturating_sub(1)));
            Some((cur_x, y))
        } else {
            None
        }
    }

    fn render_spill_banner(
        &self,
        y: u16,
        area: Rect,
        orig_bytes: Option<usize>,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> Rect {
        if self.loading_spill {
            truncate_line_to_width(
                &Line::from(Span::styled(
                    "  ⏳ Loading full spilled output…",
                    theme.info,
                )),
                area.width,
            )
            .render(Rect::new(area.x, y, area.width, 1), buf);
            return Rect::ZERO;
        }
        let size_note = orig_bytes.map_or_else(
            || "Output truncated on disk".to_owned(),
            |b| format!("Output truncated ({})", format_bytes_human(b)),
        );
        let lead = format!("  ⚠ {size_note}  ");
        let btn = "[l Load full spilled output]";
        let btn_x = area
            .x
            .saturating_add(u16::try_from(display_width(&lead)).unwrap_or(0));
        let btn_w = u16::try_from(display_width(btn)).unwrap_or(0);
        truncate_line_to_width(
            &Line::from(vec![
                Span::styled(lead, theme.warn),
                Span::styled(btn, theme.key_hint),
            ]),
            area.width,
        )
        .render(Rect::new(area.x, y, area.width, 1), buf);
        Rect::new(btn_x, y, btn_w, 1)
    }
}

fn clamp_hit_rect(rect: Rect, area: Rect) -> Rect {
    if rect.width == 0 || rect.height == 0 || area.width == 0 || area.height == 0 {
        return Rect::ZERO;
    }
    let right = area.right();
    let bottom = area.bottom();
    if rect.x < area.x || rect.y < area.y || rect.x >= right || rect.y >= bottom {
        return Rect::ZERO;
    }
    let width = rect.width.min(right.saturating_sub(rect.x));
    let height = rect.height.min(bottom.saturating_sub(rect.y));
    if width == 0 || height == 0 {
        Rect::ZERO
    } else {
        Rect::new(rect.x, rect.y, width, height)
    }
}

pub(super) fn rect_contains(rect: Rect, col: u16, row: u16) -> bool {
    rect.width > 0
        && rect.height > 0
        && col >= rect.x
        && col < rect.x.saturating_add(rect.width)
        && row >= rect.y
        && row < rect.y.saturating_add(rect.height)
}
