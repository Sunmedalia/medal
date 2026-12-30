//! 快捷键与斜杠命令帮助浮窗渲染器（键帽高亮 + 分栏命令列表 + 极简细线）。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Span;

use crate::chrome::{
    render_box_blank_row, render_box_bottom_hints, render_box_row, render_box_top,
    render_key_hint_spans,
};
use crate::theme::ThemePalette;
use crate::wrap::{display_width, truncate_str_to_width};

use super::SlashCommandItem;

enum HelpRow<'a> {
    Section(&'static str),
    Shortcuts(&'static [(&'static str, &'static str)]),
    Blank,
    Command { name: String, summary: &'a str },
}

/// 渲染分类快捷键与常用命令速查覆盖层。
pub fn render_help_overlay(
    scroll: usize,
    commands: &[SlashCommandItem],
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    if area.width < 16 || area.height < 5 {
        return;
    }
    let inner_w = usize::from(area.width).saturating_sub(4);

    let mut rows: Vec<HelpRow<'_>> = vec![
        HelpRow::Section("Shortcuts"),
        HelpRow::Shortcuts(&[
            ("Enter", "submit / steer"),
            ("Alt+Enter", "queue / newline"),
            ("Shift+Enter", "newline"),
        ]),
        HelpRow::Shortcuts(&[
            ("Shift+Tab", "cycle mode"),
            ("Ctrl+P", "models"),
            ("Ctrl+T", "thinking"),
            ("Ctrl+O", "inspect"),
            ("Alt+E", "peek"),
        ]),
        HelpRow::Shortcuts(&[
            ("Esc", "cancel / close"),
            ("Esc Esc", "rewind"),
            ("Ctrl+R", "history"),
            ("Ctrl+L", "redraw"),
        ]),
        HelpRow::Blank,
        HelpRow::Section("Slash Commands"),
    ];
    for cmd in commands {
        let hint = cmd
            .arg_hint
            .as_deref()
            .map_or_else(String::new, |h| format!(" {h}"));
        rows.push(HelpRow::Command {
            name: format!("/{}{hint}", cmd.name),
            summary: cmd.summary.as_str(),
        });
    }

    let visible = usize::from(area.height.saturating_sub(2));
    let max_scroll = rows.len().saturating_sub(visible);
    let start = scroll.min(max_scroll);
    let badge = if rows.len() > visible {
        format!("{}/{}", start + 1, rows.len())
    } else {
        format!("{} cmds", commands.len())
    };
    render_box_top(
        area,
        buf,
        "Keyboard Shortcuts & Commands",
        Some((&badge, theme.dim)),
        theme.rule,
        theme.brand,
    );

    let cmd_col_w = 26usize.min(inner_w / 2).max(12);
    for row in 0..visible {
        let y = area
            .y
            .saturating_add(1)
            .saturating_add(u16::try_from(row).unwrap_or(0));
        let row_rect = Rect::new(area.x, y, area.width, 1);
        match rows.get(start + row) {
            None | Some(HelpRow::Blank) => render_box_blank_row(row_rect, buf, theme.rule),
            Some(HelpRow::Section(title)) => {
                render_box_row(
                    row_rect,
                    buf,
                    theme.rule,
                    vec![Span::styled((*title).to_owned(), theme.card_title)],
                );
            }
            Some(HelpRow::Shortcuts(pairs)) => {
                let mut spans = render_key_hint_spans(pairs, theme, inner_w.saturating_add(1));
                if spans.first().is_some_and(|s| s.content.as_ref() == " ") {
                    spans.remove(0);
                }
                render_box_row(row_rect, buf, theme.rule, spans);
            }
            Some(HelpRow::Command { name, summary }) => {
                let left = truncate_str_to_width(name, cmd_col_w);
                let lw = display_width(&left);
                let pad = cmd_col_w.saturating_sub(lw).saturating_add(2);
                let desc_budget = inner_w.saturating_sub(lw + pad);
                let desc = truncate_str_to_width(summary, desc_budget);
                let mut spans = vec![Span::styled(left, theme.accent), Span::raw(" ".repeat(pad))];
                if !desc.is_empty() {
                    spans.push(Span::styled(desc, theme.dim));
                }
                render_box_row(row_rect, buf, theme.rule, spans);
            }
        }
    }

    render_box_bottom_hints(
        area,
        buf,
        &[("↑/↓", "scroll"), ("Esc", "close")],
        theme.rule,
        theme,
    );
}
