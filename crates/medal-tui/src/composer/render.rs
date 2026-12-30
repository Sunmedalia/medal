//! 多行输入编辑器的视觉折行布局缓存、行内令牌高亮与 Ratatui 边框/正文渲染。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use unicode_segmentation::UnicodeSegmentation;

use crate::theme::ThemePalette;
use crate::wrap::{display_width, grapheme_display_width};

use super::{ComposerRenderCtx, ComposerState, PasteSnippet, ReverseSearchState};

#[derive(Debug, Clone)]
pub(super) struct CachedVisualLayout {
    revision: u64,
    cursor: usize,
    inner_width: u16,
    layout: VisualLayout,
}

#[derive(Debug, Clone)]
pub(super) struct VisualRow {
    start: usize,
    end: usize,
}

#[derive(Debug, Clone)]
pub(super) struct VisualLayout {
    pub(super) rows: Vec<VisualRow>,
    pub(super) cursor_row: usize,
    pub(super) cursor_col: usize,
}

impl ComposerState {
    pub(super) fn cached_visual_layout(&self, inner_width: u16) -> VisualLayout {
        let w = inner_width.max(1);
        if let Some(cached) = self.layout_cache.borrow().as_ref()
            && cached.revision == self.text_revision
            && cached.cursor == self.cursor
            && cached.inner_width == w
        {
            return cached.layout.clone();
        }
        let layout = compute_visual_layout(&self.text, self.cursor, w);
        *self.layout_cache.borrow_mut() = Some(CachedVisualLayout {
            revision: self.text_revision,
            cursor: self.cursor,
            inner_width: w,
            layout: layout.clone(),
        });
        layout
    }

    /// 计算多行输入框所需的动态高度（包含上下边框与可选搜索行，复用内部视觉布局缓存）。
    pub fn desired_height(&self, total_width: u16, max_height: u16) -> u16 {
        let inner_w = if max_height < 3 {
            total_width.saturating_sub(2).max(1)
        } else {
            Self::inner_width_for(total_width)
        };
        let layout = self.cached_visual_layout(inner_w);
        let extra = u16::from(self.reverse_search.is_some());
        let rows = u16::try_from(layout.rows.len()).unwrap_or(u16::MAX);
        if max_height < 3 {
            rows.saturating_add(extra).clamp(1, max_height.max(1))
        } else {
            rows.saturating_add(2)
                .saturating_add(extra)
                .clamp(3, max_height)
        }
    }

    /// 渲染带柔和灰白圆角细边框与上下文高亮的多行输入框（极矮终端自动退化为无边框模式），并返回相对视口起点的硬件光标位置。
    pub fn render(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        ctx: ComposerRenderCtx<'_>,
    ) -> Option<(u16, u16)> {
        if area.width < 4 || area.height == 0 {
            return None;
        }
        if area.height < 3 || area.width < 7 {
            return Some(self.render_borderless_compact(area, buf, theme, ctx));
        }
        let border_style = theme.composer_border;
        let box_w = usize::from(area.width);
        let inner_w = Self::inner_width_for(area.width);
        let layout = self.cached_visual_layout(inner_w);

        render_composer_top_border(
            area,
            buf,
            box_w,
            self.is_shell_mode(),
            layout.rows.len(),
            ctx.copy_notice,
            border_style,
            theme,
        );

        let search_rows = u16::from(self.reverse_search.is_some());
        let visible_rows = usize::from(area.height.saturating_sub(2).saturating_sub(search_rows));
        let scroll_row = if layout.cursor_row >= visible_rows && visible_rows > 0 {
            layout.cursor_row + 1 - visible_rows
        } else {
            0
        };

        self.render_body_rows(
            area,
            buf,
            theme,
            ctx,
            border_style,
            inner_w,
            &layout,
            visible_rows,
            scroll_row,
        );

        let search_cursor = self.reverse_search.as_ref().map(|rs| {
            let search_y = area
                .y
                .saturating_add(1)
                .saturating_add(u16::try_from(visible_rows).unwrap_or(0));
            self.render_reverse_search_row(
                rs,
                Rect::new(area.x, search_y, area.width, 1),
                buf,
                theme,
                border_style,
                box_w,
            )
        });

        let bottom_y = area.y.saturating_add(area.height.saturating_sub(1));
        Line::from(Span::styled(
            format!("╰{}╯", "─".repeat(box_w.saturating_sub(2))),
            border_style,
        ))
        .render(Rect::new(area.x, bottom_y, area.width, 1), buf);

        if let Some(pos) = search_cursor {
            return Some(pos);
        }

        let rel_row = layout.cursor_row.saturating_sub(scroll_row);
        let cursor_y = area
            .y
            .saturating_add(1)
            .saturating_add(u16::try_from(rel_row).unwrap_or(0));
        let max_cx = area.x.saturating_add(area.width.saturating_sub(2));
        let cursor_x = area
            .x
            .saturating_add(4)
            .saturating_add(u16::try_from(layout.cursor_col).unwrap_or(0))
            .min(max_cx);
        Some((cursor_x, cursor_y))
    }

    fn render_borderless_compact(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        ctx: ComposerRenderCtx<'_>,
    ) -> (u16, u16) {
        let inner_w = area.width.saturating_sub(2).max(1);
        let layout = compute_visual_layout(&self.text, self.cursor, inner_w);
        let search_rows = usize::from(self.reverse_search.is_some() && area.height >= 2);
        let visible_rows = usize::from(area.height).saturating_sub(search_rows);
        let scroll_row = if layout.cursor_row >= visible_rows && visible_rows > 0 {
            layout.cursor_row + 1 - visible_rows
        } else {
            0
        };
        let prompt_glyph = if self.is_shell_mode() {
            Span::styled("! ", theme.shell_accent)
        } else if ctx.busy {
            Span::styled("↳ ", theme.accent)
        } else {
            Span::styled("❯ ", theme.user_bar)
        };
        if area.height == 1
            && let Some(rs) = &self.reverse_search
        {
            return self.render_reverse_search_row(
                rs,
                area,
                buf,
                theme,
                theme.composer_border,
                usize::from(area.width),
            );
        }
        for idx in 0..visible_rows {
            let row_y = area.y.saturating_add(u16::try_from(idx).unwrap_or(0));
            let visual_idx = scroll_row + idx;
            let pfx = if visual_idx == 0 {
                prompt_glyph.clone()
            } else {
                Span::raw("  ")
            };
            let mut spans = vec![pfx];
            if let Some(vrow) = layout.rows.get(visual_idx)
                && !self.text.is_empty()
            {
                spans.extend(style_composer_slice(
                    &self.text,
                    vrow.start,
                    vrow.end,
                    &self.pastes,
                    theme,
                ));
            } else if visual_idx == 0 && self.text.is_empty() {
                let placeholder = if let Some(msg) = ctx.copy_notice {
                    format!("✓ {msg}")
                } else if ctx.busy {
                    "Steer this turn…".to_owned()
                } else if !ctx.provider_ready {
                    "Press Enter to connect".to_owned()
                } else {
                    "Message medal…".to_owned()
                };
                let clipped =
                    crate::wrap::truncate_str_to_width(&placeholder, usize::from(inner_w));
                spans.push(Span::styled(clipped, theme.dim));
            }
            Line::from(spans).render(Rect::new(area.x, row_y, area.width, 1), buf);
        }
        if search_rows > 0
            && let Some(rs) = &self.reverse_search
        {
            let sy = area
                .y
                .saturating_add(u16::try_from(visible_rows).unwrap_or(0));
            return self.render_reverse_search_row(
                rs,
                Rect::new(area.x, sy, area.width, 1),
                buf,
                theme,
                theme.composer_border,
                usize::from(area.width),
            );
        }
        let rel_row = layout.cursor_row.saturating_sub(scroll_row);
        let cy = area
            .y
            .saturating_add(u16::try_from(rel_row).unwrap_or(0))
            .min(area.y.saturating_add(area.height.saturating_sub(1)));
        let max_cx = area.x.saturating_add(area.width.saturating_sub(1));
        let cx = area
            .x
            .saturating_add(2)
            .saturating_add(u16::try_from(layout.cursor_col).unwrap_or(0))
            .min(max_cx);
        (cx, cy)
    }

    #[expect(clippy::too_many_arguments, reason = "internal render helper")]
    fn render_body_rows(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        ctx: ComposerRenderCtx<'_>,
        border_style: ratatui::style::Style,
        inner_w: u16,
        layout: &VisualLayout,
        visible_rows: usize,
        scroll_row: usize,
    ) {
        let prompt_glyph = if self.is_shell_mode() {
            Span::styled("! ", theme.shell_accent)
        } else if ctx.busy {
            Span::styled("↳ ", theme.accent)
        } else {
            Span::styled("❯ ", theme.user_bar)
        };

        for idx in 0..visible_rows {
            let row_y = area
                .y
                .saturating_add(1)
                .saturating_add(u16::try_from(idx).unwrap_or(0));
            let visual_idx = scroll_row + idx;
            let pfx = if visual_idx == 0 {
                prompt_glyph.clone()
            } else {
                Span::raw("  ")
            };

            let mut spans = vec![Span::styled("│ ", border_style), pfx];
            let mut content_w = 0usize;

            if let Some(vrow) = layout.rows.get(visual_idx)
                && !self.text.is_empty()
            {
                let slice = &self.text[vrow.start..vrow.end];
                content_w = display_width(slice);
                spans.extend(style_composer_slice(
                    &self.text,
                    vrow.start,
                    vrow.end,
                    &self.pastes,
                    theme,
                ));

                if visual_idx + 1 == layout.rows.len()
                    && let Some(hint) = ctx.inline_hint
                {
                    let avail = usize::from(inner_w).saturating_sub(content_w);
                    if avail > 1 {
                        let clipped = crate::wrap::truncate_str_to_width(hint, avail);
                        content_w = content_w.saturating_add(display_width(&clipped));
                        spans.push(Span::styled(clipped, theme.dim));
                    }
                }
            } else if visual_idx == 0 && self.text.is_empty() {
                let placeholder = if ctx.busy {
                    "Steer this turn…"
                } else if !ctx.provider_ready {
                    "Press Enter to connect"
                } else {
                    "Message medal…"
                };
                let clipped = crate::wrap::truncate_str_to_width(placeholder, usize::from(inner_w));
                content_w = display_width(&clipped);
                spans.push(Span::styled(clipped, theme.dim));
            }

            let pad = usize::from(inner_w).saturating_sub(content_w);
            if pad > 0 {
                spans.push(Span::raw(" ".repeat(pad)));
            }
            spans.push(Span::styled(" │", border_style));
            Line::from(spans).render(Rect::new(area.x, row_y, area.width, 1), buf);
        }
    }

    fn render_reverse_search_row(
        &self,
        rs: &ReverseSearchState,
        row_rect: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        border_style: ratatui::style::Style,
        box_w: usize,
    ) -> (u16, u16) {
        let preview = rs
            .matches
            .get(rs.selected)
            .and_then(|&idx| self.history.get(idx))
            .map_or("(no match)", |s| s.lines().next().unwrap_or(""));
        let inner_search_w = box_w.saturating_sub(4);
        let msg = crate::wrap::truncate_str_to_width(
            &format!("(reverse-i-search)`{}`: {preview}", rs.query),
            inner_search_w,
        );
        let pad = inner_search_w.saturating_sub(display_width(&msg));
        Line::from(vec![
            Span::styled("│ ", border_style),
            Span::styled(msg, theme.info),
            Span::raw(" ".repeat(pad)),
            Span::styled(" │", border_style),
        ])
        .render(row_rect, buf);

        let query_prefix = format!("(reverse-i-search)`{}", rs.query);
        let query_w = display_width(&query_prefix).min(inner_search_w);
        let cx = row_rect
            .x
            .saturating_add(2)
            .saturating_add(u16::try_from(query_w).unwrap_or(0));
        (cx, row_rect.y)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal composer top border renderer"
)]
fn render_composer_top_border(
    area: Rect,
    buf: &mut Buffer,
    box_w: usize,
    shell_mode: bool,
    visual_line_count: usize,
    copy_notice: Option<&str>,
    border_style: ratatui::style::Style,
    theme: &ThemePalette,
) {
    let avail = box_w.saturating_sub(2);
    let (raw_right, right_style) = if let Some(msg) = copy_notice {
        (format!(" ✓ {msg} "), theme.success)
    } else if visual_line_count > 1 {
        (format!(" {visual_line_count} lines "), theme.dim)
    } else {
        (String::new(), theme.dim)
    };
    let (right_tag, show_right) = if raw_right.is_empty() {
        (String::new(), false)
    } else if copy_notice.is_some() && avail >= 6 {
        let budget = avail.saturating_sub(2);
        let clipped = crate::wrap::truncate_str_to_width(&raw_right, budget);
        let w = display_width(&clipped);
        (clipped, w > 0 && avail > w + 1)
    } else {
        let rw = display_width(&raw_right);
        let show = avail > rw + 4;
        (raw_right, show)
    };
    let right_w = display_width(&right_tag);
    let right_suffix_w = if show_right { right_w + 1 } else { 0 };

    let left_budget = avail.saturating_sub(right_suffix_w).saturating_sub(2);
    let left_tag = if shell_mode && left_budget >= 5 {
        crate::wrap::truncate_str_to_width(" Local shell ", left_budget)
    } else {
        String::new()
    };
    let left_used = if left_tag.is_empty() {
        0
    } else {
        1 + display_width(&left_tag)
    };
    let mid_dashes = avail
        .saturating_sub(left_used)
        .saturating_sub(right_suffix_w);

    let mut spans = vec![Span::styled("╭", border_style)];
    if !left_tag.is_empty() {
        spans.push(Span::styled("─", border_style));
        spans.push(Span::styled(left_tag, theme.dim));
    }
    if mid_dashes > 0 {
        spans.push(Span::styled("─".repeat(mid_dashes), border_style));
    }
    if show_right {
        spans.push(Span::styled(right_tag, right_style));
        spans.push(Span::styled("─", border_style));
    }
    spans.push(Span::styled("╮", border_style));
    Line::from(spans).render(Rect::new(area.x, area.y, area.width, 1), buf);
}

fn expand_tabs(text: &str) -> String {
    if text.contains('\t') {
        text.replace('\t', "    ")
    } else {
        text.to_owned()
    }
}

fn style_composer_slice(
    full_text: &str,
    start: usize,
    end: usize,
    pastes: &[PasteSnippet],
    theme: &ThemePalette,
) -> Vec<Span<'static>> {
    let slice = &full_text[start..end];
    if slice.is_empty() {
        return Vec::new();
    }

    if start == 0 {
        let trimmed_start = slice.len() - slice.trim_start().len();
        let rest = &slice[trimmed_start..];
        if let Some(after_slash) = rest.strip_prefix('/') {
            let tok_len = after_slash
                .find(char::is_whitespace)
                .map_or(rest.len(), |i| i + 1);
            let mut spans = Vec::new();
            if trimmed_start > 0 {
                spans.push(Span::raw(expand_tabs(&slice[..trimmed_start])));
            }
            spans.push(Span::styled(rest[..tok_len].to_owned(), theme.accent));
            spans.extend(highlight_inline_tokens(&rest[tok_len..], pastes, theme));
            return spans;
        }
        if let Some(after_bang) = rest.strip_prefix('!') {
            let mut spans = Vec::new();
            if trimmed_start > 0 {
                spans.push(Span::raw(expand_tabs(&slice[..trimmed_start])));
            }
            spans.push(Span::styled("!", theme.shell_accent));
            spans.push(Span::styled(expand_tabs(after_bang), theme.bold));
            return spans;
        }
    }

    highlight_inline_tokens(slice, pastes, theme)
}

fn highlight_inline_tokens(
    slice: &str,
    pastes: &[PasteSnippet],
    theme: &ThemePalette,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut idx = 0usize;
    let bytes = slice.as_bytes();
    let mut plain_start = 0usize;

    while idx < bytes.len() {
        // 1. 匹配折叠粘贴胶囊
        if let Some(snippet) = pastes
            .iter()
            .find(|p| slice[idx..].starts_with(&p.placeholder))
        {
            if idx > plain_start {
                spans.push(Span::styled(
                    expand_tabs(&slice[plain_start..idx]),
                    theme.normal,
                ));
            }
            spans.push(Span::styled(snippet.placeholder.clone(), theme.warn));
            idx += snippet.placeholder.len();
            plain_start = idx;
            continue;
        }

        // 2. 匹配 @path 引用标记
        let ch = slice[idx..].chars().next().unwrap_or(' ');
        if ch == '@' {
            let boundary = idx == 0
                || slice[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(|p| p.is_whitespace() || matches!(p, '(' | '[' | '"'));
            if boundary {
                let mut end = idx + 1;
                while end < bytes.len() {
                    let c = slice[end..].chars().next().unwrap_or(' ');
                    if c.is_whitespace() {
                        break;
                    }
                    end += c.len_utf8();
                }
                if end > idx + 1 {
                    if idx > plain_start {
                        spans.push(Span::styled(
                            expand_tabs(&slice[plain_start..idx]),
                            theme.normal,
                        ));
                    }
                    spans.push(Span::styled(slice[idx..end].to_owned(), theme.info));
                    idx = end;
                    plain_start = end;
                    continue;
                }
            }
        }

        idx += ch.len_utf8();
    }

    if plain_start < slice.len() {
        spans.push(Span::styled(
            expand_tabs(&slice[plain_start..]),
            theme.normal,
        ));
    }
    spans
}

fn compute_visual_layout(text: &str, cursor: usize, inner_width: u16) -> VisualLayout {
    let max_cols = usize::from(inner_width.max(1));
    let mut rows = Vec::new();
    let mut row_start = 0usize;
    let mut row_width = 0usize;
    let mut cursor_row = 0usize;
    let mut cursor_col = 0usize;
    let mut cursor_found = false;

    for (idx, g) in text.grapheme_indices(true) {
        if idx == cursor && !cursor_found {
            cursor_row = rows.len();
            cursor_col = row_width;
            cursor_found = true;
        }

        if g == "\n" || g == "\r\n" {
            rows.push(VisualRow {
                start: row_start,
                end: idx,
            });
            row_start = idx.saturating_add(g.len());
            row_width = 0;
            continue;
        }

        let w = grapheme_display_width(g);
        if row_width > 0 && row_width.saturating_add(w) > max_cols {
            rows.push(VisualRow {
                start: row_start,
                end: idx,
            });
            row_start = idx;
            row_width = 0;
            if idx == cursor {
                cursor_row = rows.len();
                cursor_col = 0;
                cursor_found = true;
            }
        }
        row_width = row_width.saturating_add(w);
    }

    rows.push(VisualRow {
        start: row_start,
        end: text.len(),
    });
    if !cursor_found {
        cursor_row = rows.len().saturating_sub(1);
        cursor_col = row_width;
    }

    VisualLayout {
        rows,
        cursor_row,
        cursor_col,
    }
}

pub(super) fn byte_offset_for_col(text: &str, row: &VisualRow, target_col: usize) -> usize {
    let mut col = 0usize;
    for (rel, g) in text[row.start..row.end].grapheme_indices(true) {
        let w = grapheme_display_width(g);
        if col.saturating_add(w) > target_col {
            return row.start + rel;
        }
        col = col.saturating_add(w);
    }
    row.end
}
