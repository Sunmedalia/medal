//! 浮窗与输入区共用的极简上下细线（Hairline）布局、键帽提示与宽字符安全对齐原语。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::theme::ThemePalette;
use crate::wrap::{display_width, truncate_line_to_width, truncate_str_to_width};

/// 绘制单行水平细线（`─`），支持可选左侧标签与右侧徽标（Claude Code / Pi 极简线框风）。
pub fn render_hairline_rule(
    area: Rect,
    buf: &mut Buffer,
    rule_style: Style,
    left: Option<(&str, Style)>,
    right: Option<(&str, Style)>,
) {
    render_hairline_with_label_rect(area, buf, rule_style, left, right);
}

/// 返回右侧标签实际绘制的文本区域，包含窄屏截断后的省略号。
pub(crate) fn render_hairline_with_label_rect(
    area: Rect,
    buf: &mut Buffer,
    rule_style: Style,
    left: Option<(&str, Style)>,
    right: Option<(&str, Style)>,
) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::ZERO;
    }
    let total_w = usize::from(area.width);
    if total_w < 6 {
        Line::from(Span::styled("─".repeat(total_w), rule_style))
            .render(Rect::new(area.x, area.y, area.width, 1), buf);
        return Rect::ZERO;
    }

    let has_left = left.is_some_and(|(raw, _)| !raw.trim().is_empty());
    let mut right_seg: Option<(String, Style, usize)> = None;
    if let Some((raw, st)) = right {
        let trimmed = raw.trim();
        let min_left_reserve = if has_left { 10usize } else { 0usize };
        if !trimmed.is_empty() && total_w > min_left_reserve.saturating_add(6) {
            let max_right =
                (total_w / 2).min(total_w.saturating_sub(min_left_reserve.saturating_add(5)));
            if max_right >= 2 {
                let clipped = truncate_str_to_width(trimmed, max_right);
                if !clipped.is_empty() {
                    let text = format!(" {clipped} ");
                    let w = display_width(&text);
                    if w + 4 + min_left_reserve <= total_w {
                        right_seg = Some((text, st, w));
                    }
                }
            }
        }
    }

    let right_total = right_seg.as_ref().map_or(0, |(_, _, w)| w + 2);
    let mut left_seg: Option<(String, Style, usize)> = None;
    if let Some((raw, st)) = left {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let left_budget = total_w.saturating_sub(right_total).saturating_sub(5);
            if left_budget >= 2 {
                let clipped = truncate_str_to_width(trimmed, left_budget);
                if !clipped.is_empty() {
                    let text = format!(" {clipped} ");
                    let w = display_width(&text);
                    left_seg = Some((text, st, w));
                }
            }
        }
    }

    let mut spans = Vec::with_capacity(6);
    let mut used = 0usize;

    if let Some((l_text, l_style, l_w)) = left_seg {
        spans.push(Span::styled("──", rule_style));
        spans.push(Span::styled(l_text, l_style));
        used = used.saturating_add(2).saturating_add(l_w);
    }

    let fill = total_w.saturating_sub(used).saturating_sub(right_total);
    if fill > 0 {
        spans.push(Span::styled("─".repeat(fill), rule_style));
    }

    let mut label_rect = Rect::ZERO;
    if let Some((r_text, r_style, width)) = right_seg {
        // 两侧留白和末尾两格细线不属于文字的点击范围。
        let width = u16::try_from(width - 2).unwrap_or_default();
        label_rect = Rect::new(area.right() - 3 - width, area.y, width, 1);
        spans.push(Span::styled(r_text, r_style));
        spans.push(Span::styled("──", rule_style));
    }

    Line::from(spans).render(Rect::new(area.x, area.y, area.width, 1), buf);
    label_rect
}

/// 绘制带标题和可选右侧徽标的极简细线顶栏（`── Title ────────── badge ──`）。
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
    let trimmed_title = title.trim();
    let left = (!trimmed_title.is_empty()).then_some((trimmed_title, title_style));
    render_hairline_rule(
        Rect::new(area.x, area.y, area.width, 1),
        buf,
        border_style,
        left,
        right_badge,
    );
}

/// 绘制底部极简细线与快捷键提示（`── ↑/↓ move · Enter apply · Esc close ────`）。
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
    // 预留左侧 "──"(2) + 右侧至少 "─"(1) 以及尾部留白(1)
    let avail = box_w.saturating_sub(5);
    let mut hint_spans = render_key_hint_spans(hints, theme, avail);
    if !hint_spans.is_empty() && hint_spans.last().is_some_and(|s| s.content.as_ref() != " ") {
        hint_spans.push(Span::styled(" ", theme.dim));
    }
    let used: usize = hint_spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let fill = box_w.saturating_sub(2).saturating_sub(used);

    let mut spans = vec![Span::styled("──", border_style)];
    spans.extend(hint_spans);
    if fill > 0 {
        spans.push(Span::styled("─".repeat(fill), border_style));
    }
    Line::from(spans).render(Rect::new(area.x, y, area.width, 1), buf);
}

/// 绘制单行内容，保留两侧对称留白（无左右竖框，便于终端直接拖选复制）。
pub fn render_box_row(
    row_rect: Rect,
    buf: &mut Buffer,
    _border_style: Style,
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

    let mut spans = vec![Span::raw("  ")];
    spans.extend(clipped.spans);
    if pad > 0 {
        spans.push(Span::raw(" ".repeat(pad)));
    }
    spans.push(Span::raw("  "));
    Line::from(spans).render(row_rect, buf);
}

/// 绘制留白行。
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

#[cfg(test)]
mod tests {
    use super::*;

    fn row_str(buf: &Buffer, y: u16, w: u16) -> String {
        let mut out = String::new();
        let mut x = 0u16;
        while x < w {
            let sym = buf.cell((x, y)).map_or(" ", ratatui::buffer::Cell::symbol);
            out.push_str(sym);
            let step = u16::try_from(display_width(sym).max(1)).unwrap_or(1);
            x = x.saturating_add(step);
        }
        out
    }

    #[test]
    fn hairline_rule_preserves_left_title_on_narrow_widths_and_cjk() {
        let theme = ThemePalette::resolve_auto(false, true);
        for w in [0u16, 1, 5, 12, 16, 20, 40] {
            let area = Rect::new(0, 0, w, 1);
            let mut buf = Buffer::empty(area);
            render_hairline_rule(
                area,
                &mut buf,
                theme.rule,
                Some(("Settings", theme.brand)),
                Some(("~/.medal/config.toml", theme.dim)),
            );
            if w >= 12 {
                let row = row_str(&buf, 0, w);
                assert!(row.contains("Set"), "left title dropped at w={w}: {row:?}");
            }
        }
        let area = Rect::new(0, 0, 24, 1);
        let mut buf = Buffer::empty(area);
        render_hairline_rule(
            area,
            &mut buf,
            theme.rule,
            Some(("中文标题", theme.brand)),
            Some(("1/5", theme.dim)),
        );
        let cjk_row = row_str(&buf, 0, 24);
        assert!(cjk_row.contains("中文标题"), "{cjk_row:?}");
        assert!(cjk_row.contains("1/5"), "{cjk_row:?}");
    }

    #[test]
    fn bottom_hints_always_keep_trailing_space_before_rule() {
        let theme = ThemePalette::resolve_auto(false, true);
        let hints = &[("↑/↓", "move"), ("Enter", "apply"), ("Esc", "close")];
        for w in 12..=50 {
            let area = Rect::new(0, 0, w, 2);
            let mut buf = Buffer::empty(area);
            render_box_bottom_hints(area, &mut buf, hints, theme.rule, &theme);
            let row = row_str(&buf, 1, w);
            assert!(row.starts_with("──"), "w={w}: {row:?}");
            assert!(
                !row.contains("move─") && !row.contains("apply─") && !row.contains("close─"),
                "missing space before rule at w={w}: {row:?}"
            );
        }
    }
}
