//! 快捷键与斜杠命令帮助浮窗渲染器。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::chrome::{render_box_bottom_hints, render_box_top};
use crate::theme::ThemePalette;
use crate::wrap::{display_width, truncate_str_to_width};

use super::SlashCommandItem;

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
    let box_w = usize::from(area.width);
    let inner_w = box_w.saturating_sub(4);

    let mut rows = vec![
        "Enter submit / steer  |  Alt+Enter queue / newline  |  Shift+Enter newline".to_owned(),
        "Shift+Tab mode  |  Ctrl+P models  |  Ctrl+T thinking  |  Alt+E/Click expand  |  Ctrl+Shift+C/Alt+C/Drag copy"
            .to_owned(),
        "Esc cancel/close  |  Esc Esc rewind  |  /login keys  |  /settings prefs  |  /doctor fix"
            .to_owned(),
        String::new(),
    ];
    for cmd in commands {
        let hint = cmd
            .arg_hint
            .as_deref()
            .map_or_else(String::new, |h| format!(" {h}"));
        rows.push(format!(
            "/{:<26} {}",
            format!("{}{hint}", cmd.name),
            cmd.summary
        ));
    }

    let visible = usize::from(area.height.saturating_sub(2));
    let max_scroll = rows.len().saturating_sub(visible);
    let start = scroll.min(max_scroll);
    let badge = if rows.len() > visible {
        format!(" {}/{} ", start + 1, rows.len())
    } else {
        format!(" {} cmds ", commands.len())
    };
    render_box_top(
        area,
        buf,
        " Keyboard Shortcuts & Commands ",
        Some((&badge, theme.dim)),
        theme.border_focus,
        theme.brand,
    );

    for row in 0..visible {
        let y = area
            .y
            .saturating_add(1)
            .saturating_add(u16::try_from(row).unwrap_or(0));
        let text = rows.get(start + row).map_or("", String::as_str);
        let clipped = truncate_str_to_width(text, inner_w);
        let pad = inner_w.saturating_sub(display_width(&clipped));
        Line::from(vec![
            Span::styled("  ", theme.border_focus),
            Span::styled(
                clipped,
                if start + row < 3 {
                    theme.info
                } else {
                    theme.normal
                },
            ),
            Span::raw(" ".repeat(pad)),
            Span::styled("  ", theme.border_focus),
        ])
        .render(Rect::new(area.x, y, area.width, 1), buf);
    }

    render_box_bottom_hints(
        area,
        buf,
        &[("↑/↓", "scroll"), ("Esc", "close")],
        theme.border_focus,
        theme,
    );
}
