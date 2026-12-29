//! 浮窗与状态栏共用的精致圆角边框、键帽提示与宽字符安全对齐原语。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::theme::ThemePalette;
use crate::wrap::{display_width, truncate_line_to_width, truncate_str_to_width};

/// 绘制带标题和可选右侧徽标的圆角顶部边框 (`╭ title ─── badge ╮`)。
pub fn render_box_top(
    area: Rect,
    buf: &mut Buffer,
    title: &str,
    right_badge: Option<(&str, Style)>,
    border_style: Style,
    title_style: Style,
) {
    if area.width < 4 || area.height == 0 {
        return;
    }
    let box_w = usize::from(area.width);
    let avail = box_w.saturating_sub(2);
    let mut spans = vec![Span::styled("╭", border_style)];

    let mut badge_text = String::new();
    let mut badge_w = 0usize;
    if let Some((b, _)) = right_badge
        && avail > 12
    {
        badge_text = truncate_str_to_width(b, avail / 2);
        badge_w = display_width(&badge_text);
    }

    let title_budget = avail.saturating_sub(badge_w);
    let clipped_title = truncate_str_to_width(title, title_budget);
    let title_w = display_width(&clipped_title);
    spans.push(Span::styled(clipped_title, title_style));

    let fill = avail.saturating_sub(title_w).saturating_sub(badge_w);
    if fill > 0 {
        spans.push(Span::styled("─".repeat(fill), border_style));
    }
    if let Some((_, b_style)) = right_badge
        && badge_w > 0
    {
        spans.push(Span::styled(badge_text, b_style));
    }
    spans.push(Span::styled("╮", border_style));

    Line::from(spans).render(Rect::new(area.x, area.y, area.width, 1), buf);
}

/// 绘制带键帽高亮提示的圆角底部边框 (`╰ Enter save · Esc close ───╯`)。
pub fn render_box_bottom_hints(
    area: Rect,
    buf: &mut Buffer,
    hints: &[(&str, &str)],
    border_style: Style,
    theme: &ThemePalette,
) {
    if area.width < 4 || area.height == 0 {
        return;
    }
    let y = area.y.saturating_add(area.height.saturating_sub(1));
    let box_w = usize::from(area.width);
    let avail = box_w.saturating_sub(2);
    let hint_spans = render_key_hint_spans(hints, theme, avail);
    let used: usize = hint_spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let fill = avail.saturating_sub(used);

    let mut spans = vec![Span::styled("╰", border_style)];
    spans.extend(hint_spans);
    if fill > 0 {
        spans.push(Span::styled("─".repeat(fill), border_style));
    }
    spans.push(Span::styled("╯", border_style));
    Line::from(spans).render(Rect::new(area.x, y, area.width, 1), buf);
}

/// 在圆角框内绘制单行内容，严格保证左右边框对齐及宽字符不越界。
pub fn render_box_row(
    row_rect: Rect,
    buf: &mut Buffer,
    border_style: Style,
    content: Vec<Span<'static>>,
) {
    if row_rect.width < 5 || row_rect.height == 0 {
        return;
    }
    let inner_w = usize::from(row_rect.width).saturating_sub(4);
    let clipped = truncate_line_to_width(
        &Line::from(content),
        u16::try_from(inner_w).unwrap_or(u16::MAX),
    );
    let used: usize = clipped
        .spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let pad = inner_w.saturating_sub(used);

    let mut spans = vec![Span::styled("│ ", border_style)];
    spans.extend(clipped.spans);
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    spans.push(Span::styled(" │", border_style));
    Line::from(spans).render(row_rect, buf);
}

/// 绘制一行仅带边框的空行。
pub fn render_box_blank_row(row_rect: Rect, buf: &mut Buffer, border_style: Style) {
    render_box_row(row_rect, buf, border_style, Vec::new());
}

/// 将 `[(key, label)]` 渲染为高亮键帽 + 弱化描述的紧凑提示片段（自动按可用宽度裁剪）。
pub fn render_key_hint_spans(
    hints: &[(&str, &str)],
    theme: &ThemePalette,
    max_width: usize,
) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut used = 0usize;

    for (idx, (key, desc)) in hints.iter().enumerate() {
        let sep = if idx == 0 { " " } else { " · " };
        let piece = if desc.is_empty() {
            format!("{sep}{key}")
        } else {
            format!("{sep}{key} {desc}")
        };
        let piece_w = display_width(&piece);
        if used.saturating_add(piece_w) > max_width {
            break;
        }
        spans.push(Span::styled(sep, theme.dim));
        spans.push(Span::styled((*key).to_owned(), theme.key_hint));
        if !desc.is_empty() {
            spans.push(Span::styled(format!(" {desc}"), theme.dim));
        }
        used = used.saturating_add(piece_w);
    }
    if used < max_width && !spans.is_empty() {
        spans.push(Span::styled(" ", theme.dim));
    }
    spans
}
