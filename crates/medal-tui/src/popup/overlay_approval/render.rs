//! 权限确认面板。标题与操作固定，命令、变更和请求原因共用分页区域。

use medal_protocol::CapabilityKind;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use unicode_segmentation::UnicodeSegmentation;

use crate::chrome::{render_hairline_rule, render_key_hint_spans};
use crate::theme::ThemePalette;
use crate::wrap::{display_width, truncate_line_to_width, wrap_line};

use super::{ApprovalOverlayState, PendingApproval, escape_untrusted_text};

impl ApprovalOverlayState {
    /// 渲染审批卡片，返回拒绝理由的光标位置。
    pub fn render(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        read_only: bool,
    ) -> Option<(u16, u16)> {
        self.render_with_lock(area, buf, theme, read_only, false)
    }

    /// 快捷键保护期间仍然允许拒绝，隐藏其余操作的鼠标命中区。
    pub fn render_with_lock(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        read_only: bool,
        hotkeys_locked: bool,
    ) -> Option<(u16, u16)> {
        self.last_option_rects.set([Rect::ZERO; 4]);
        self.preview_meta.set((0, 0));
        let req = self.front()?;
        if area.is_empty() {
            return None;
        }
        let row = |y| Rect::new(area.x, y, area.width, 1);
        render_header(req, self.queue.len(), row(area.y), buf, theme);
        if area.height == 1 || area.width < 8 {
            return None;
        }
        let inset = |y| Rect::new(area.x + 2, y, area.width - 4, 1);
        let vertical = !self.editing_reason && area.height >= 9;
        let actions = if vertical { 4 } else { 1 };
        let footer = u16::from(area.height >= 4);
        let action_y = area.bottom() - footer - actions;
        let scope = req.session_scope_pattern().map(escape_untrusted_text);
        let show_scope = req.session_approval_decision().is_some()
            && scope.as_ref().is_some_and(|s| {
                !vertical || area.width < 40 || display_width(s) + 30 > usize::from(area.width)
            });

        self.ensure_preview_cache(req, area.width, theme);
        let cache = self.preview_cache.borrow();
        let preview = &cache.as_ref()?.lines;
        let scope_rows = if show_scope {
            wrap_line(
                &Line::styled(
                    format!("Session  {}", scope.as_deref().unwrap_or_default()),
                    theme.dim,
                ),
                area.width - 4,
                None,
                None,
            )
        } else {
            Vec::new()
        };
        let total = preview.len() + scope_rows.len();
        let room = action_y - area.y - 1;
        let gap = u16::from(room > 1 && usize::from(room) > total);
        let visible = usize::from(room - gap);
        let start = self.preview_scroll.get().min(total.saturating_sub(visible));
        self.preview_scroll.set(start);
        self.preview_meta.set((total, visible));
        let end = (start + visible).min(total);
        for (i, line) in preview
            .iter()
            .chain(&scope_rows)
            .skip(start)
            .take(visible)
            .enumerate()
        {
            let rect = inset(area.y + 1 + u16::try_from(i).unwrap_or(0));
            truncate_line_to_width(line, rect.width).render(rect, buf);
        }

        let cursor = if self.editing_reason {
            Some(self.render_reason(inset(action_y), buf, theme))
        } else {
            let choices = choices(req, read_only, scope.filter(|_| !show_scope));
            let mut rects = [Rect::ZERO; 4];
            if vertical {
                for (idx, choice) in choices.iter().enumerate() {
                    let rect = inset(action_y + u16::try_from(idx).unwrap_or(0));
                    let active = choice.enabled && (!hotkeys_locked || idx == 3);
                    choice.render(rect, buf, theme, idx == self.selected, active);
                    if active {
                        rects[idx] = rect;
                    }
                }
            } else {
                rects = render_compact(
                    &choices,
                    self.selected,
                    hotkeys_locked,
                    row(action_y),
                    buf,
                    theme,
                );
            }
            self.last_option_rects.set(rects);
            None
        };
        if footer > 0 {
            let range =
                (total > visible && visible > 0).then(|| format!("{}-{end}/{total}", start + 1));
            self.render_footer(
                row(area.bottom() - 1),
                buf,
                theme,
                hotkeys_locked,
                range.as_deref(),
            );
        }
        cursor
    }

    fn render_footer(
        &self,
        rect: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        locked: bool,
        range: Option<&str>,
    ) {
        let mut hints = Vec::new();
        if let Some(range) = range.filter(|_| !locked || self.editing_reason) {
            hints.push(("PgUp/PgDn", range));
        }
        if self.editing_reason {
            hints.extend([("Enter", "deny"), ("Esc", "back")]);
        } else if locked {
            hints.extend([("Unlocking…", ""), ("Esc", "deny")]);
        }
        if !self.editing_reason && !locked {
            hints.extend([
                ("Enter", "confirm"),
                ("Esc", "deny"),
                ("r", "reason"),
                ("↑/↓", "move"),
            ]);
        }
        let spans = render_key_hint_spans(&hints, theme, usize::from(rect.width));
        Line::from(spans).render(rect, buf);
    }

    fn render_reason(&self, rect: Rect, buf: &mut Buffer, theme: &ThemePalette) -> (u16, u16) {
        let prefix = if rect.width >= 22 {
            "Deny reason › "
        } else {
            "› "
        };
        let budget = usize::from(rect.width).saturating_sub(display_width(prefix) + 1);
        let cursor = medal_protocol::floor_char_boundary(
            &self.reason_input,
            self.reason_cursor.min(self.reason_input.len()),
        );
        let mut start = cursor;
        let mut before = 0;
        for (idx, g) in self.reason_input[..cursor].grapheme_indices(true).rev() {
            let w = display_width(g);
            if before + w > budget {
                break;
            }
            before += w;
            start = idx;
        }
        let line = Line::from(vec![
            Span::styled(prefix, theme.bold),
            Span::styled(self.reason_input[start..].to_owned(), theme.normal),
        ]);
        line.render(rect, buf);
        let col = u16::try_from(display_width(prefix) + before).unwrap_or(0);
        (rect.x + col.min(rect.width - 1), rect.y)
    }
}

fn is_sandbox_bypass_request(req: &PendingApproval) -> bool {
    req.input
        .get("bypass_sandbox")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

fn is_sandbox_override_request(req: &PendingApproval) -> bool {
    medal_core::has_sandbox_overrides(&req.input)
}

fn is_sandbox_retry_request(req: &PendingApproval) -> bool {
    req.reason.starts_with("[SANDBOX RETRY]")
}

#[allow(clippy::too_many_lines)]
fn render_header(
    req: &PendingApproval,
    count: usize,
    rect: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let shell = matches!(req.tool_name.as_str(), "shell_exec" | "shell_bg_start");
    let bypass = is_sandbox_bypass_request(req);
    let override_req = is_sandbox_override_request(req);
    let retry_req = is_sandbox_retry_request(req);
    let network = bypass
        || req.capability == CapabilityKind::Network
        || req
            .input
            .get("allow_network")
            .and_then(serde_json::Value::as_bool)
            == Some(true);
    let compact = rect.width < 48;
    let title = match req.tool_name.as_str() {
        "shell_exec" if bypass && retry_req => "Retry OUTSIDE SANDBOX?",
        "shell_exec" if bypass && compact => "Run OUTSIDE SANDBOX?",
        "shell_exec" if bypass => "Run command OUTSIDE SANDBOX?",
        "shell_bg_start" if bypass => "Run in background OUTSIDE SANDBOX?",
        "shell_exec" if retry_req => "Retry command with escalated sandbox?",
        "shell_exec" if override_req => "Run command with sandbox override?",
        "shell_bg_start" if override_req => "Run in background with sandbox override?",
        "shell_exec" if compact => "Run command?",
        "shell_exec" => "Run this command?",
        "shell_bg_start" => "Run in background?",
        "edit_file" | "multi_edit" => "Apply these changes?",
        "write_file" => "Write this file?",
        "spawn_subagent" => "Start a subagent?",
        _ => "Allow this tool?",
    };
    let queue = if count > 1 {
        format!("  1/{count}")
    } else {
        String::new()
    };
    let badge = if bypass {
        Some((
            if compact {
                "NO SANDBOX"
            } else {
                "OUTSIDE SANDBOX"
            },
            theme.error,
        ))
    } else if retry_req {
        Some((if compact { "RETRY" } else { "SANDBOX RETRY" }, theme.warn))
    } else if override_req {
        Some((
            if compact {
                "OVERRIDE"
            } else {
                "SANDBOX OVERRIDE"
            },
            theme.warn,
        ))
    } else if network {
        Some((
            if compact {
                "+ Net"
            } else {
                "Network requested"
            },
            theme.warn,
        ))
    } else if shell {
        Some((
            if compact {
                "No net"
            } else {
                "No network requested"
            },
            theme.dim,
        ))
    } else {
        match req.capability {
            CapabilityKind::FsRead => Some(("File read", theme.dim)),
            CapabilityKind::FsWrite => Some(("File write", theme.dim)),
            CapabilityKind::McpExternal => Some(("External tool", theme.warn)),
            CapabilityKind::ProcessExec => Some(("Run process", theme.warn)),
            _ => None,
        }
    };
    let title_style = if bypass { theme.error } else { theme.bold };
    if rect.width < 32 || (rect.width < 40 && count > 1) {
        let text = if bypass {
            format!("OUTSIDE SANDBOX · {title}{queue}")
        } else if network {
            format!("+ Net · {title}{queue}")
        } else if shell && rect.width >= 28 {
            format!("{title}{queue} · No net")
        } else {
            format!("{title}{queue}")
        };
        let style = if bypass {
            theme.error
        } else if network {
            theme.warn
        } else {
            theme.bold
        };
        truncate_line_to_width(&Line::styled(text, style), rect.width).render(rect, buf);
    } else {
        render_hairline_rule(
            rect,
            buf,
            theme.rule,
            Some((&format!("{title}{queue}"), title_style)),
            badge,
        );
    }
}

struct Choice {
    key: &'static str,
    label: &'static str,
    short: &'static str,
    detail: String,
    enabled: bool,
}

fn choices(req: &PendingApproval, read_only: bool, scope: Option<String>) -> [Choice; 4] {
    let session = req.session_approval_decision().is_some();
    let auto = req.allows_auto_edit(read_only);
    let detail = if !session {
        if is_sandbox_bypass_request(req) {
            "Disabled outside sandbox".to_owned()
        } else if is_sandbox_override_request(req) || is_sandbox_retry_request(req) {
            "Disabled for sandbox override".to_owned()
        } else {
            "Unavailable".to_owned()
        }
    } else if req.session_scope_pattern().is_some() {
        scope.unwrap_or_default()
    } else {
        format!("All calls to {}", escape_untrusted_text(&req.tool_name))
    };
    [
        Choice {
            key: "y",
            label: "Allow once",
            short: "Once",
            detail: String::new(),
            enabled: true,
        },
        Choice {
            key: "s",
            label: "Allow for session",
            short: "Session",
            detail,
            enabled: session,
        },
        Choice {
            key: "e",
            label: "Allow + Auto-Edit",
            short: "Auto-Edit",
            detail: if auto {
                "Also allow future workspace edits"
            } else if read_only {
                "Read-only sandbox"
            } else {
                "Unavailable"
            }
            .to_owned(),
            enabled: auto,
        },
        Choice {
            key: "n",
            label: "Deny",
            short: "Deny",
            detail: String::new(),
            enabled: true,
        },
    ]
}

impl Choice {
    fn render(
        &self,
        rect: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        selected: bool,
        active: bool,
    ) {
        let style = choice_style(theme, active, selected);
        let marker = if selected { "› " } else { "  " };
        let key = if active {
            format!("[{}]", self.key)
        } else {
            " — ".to_owned()
        };
        let label = if !self.enabled && rect.width < 40 {
            if self.key == "s" {
                "Session locked"
            } else {
                "Auto-Edit locked"
            }
        } else if rect.width >= 24 {
            self.label
        } else {
            self.short
        };
        let mut spans = vec![Span::styled(format!("{marker}{key} {label}"), style)];
        if !self.detail.is_empty() && rect.width >= 36 && (self.enabled || rect.width >= 40) {
            let gap = 26usize.saturating_sub(spans[0].width());
            let detail = if self.enabled && self.key == "e" && rect.width < 59 {
                "Future edits"
            } else {
                &self.detail
            };
            spans.push(Span::styled(
                format!("{}{detail}", " ".repeat(gap)),
                if selected && active { style } else { theme.dim },
            ));
        }
        if selected && active {
            buf.set_style(rect, style);
        }
        truncate_line_to_width(&Line::from(spans), rect.width).render(rect, buf);
    }
}

fn choice_style(theme: &ThemePalette, active: bool, selected: bool) -> Style {
    if !active {
        theme.dim
    } else if selected {
        theme.selection
    } else {
        theme.normal
    }
}

fn render_compact(
    choices: &[Choice; 4],
    selected: usize,
    locked: bool,
    rect: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
) -> [Rect; 4] {
    let mut rects = [Rect::ZERO; 4];
    let full_width: usize = choices.iter().map(|c| c.short.len() + 6).sum();
    if usize::from(rect.width) < full_width {
        let Some(choice) = choices.get(selected) else {
            return rects;
        };
        let active = choice.enabled && (!locked || selected == 3);
        let key = if active {
            format!("[{}]", choice.key)
        } else {
            " — ".to_owned()
        };
        let label = if rect.width >= 29 {
            choice.label
        } else {
            choice.short
        };
        let line = Line::from(vec![
            Span::styled("↑↓ ", theme.dim),
            Span::styled(format!("{key} {label}"), choice_style(theme, active, true)),
        ]);
        truncate_line_to_width(&line, rect.width).render(rect, buf);
        if active {
            rects[selected] = Rect::new(
                rect.x + 3,
                rect.y,
                (rect.width - 3).min(u16::try_from(label.len() + 4).unwrap_or(0)),
                1,
            );
        }
        return rects;
    }
    let mut x = rect.x + 1;
    for (idx, c) in choices.iter().enumerate() {
        let active = c.enabled && (!locked || idx == 3);
        let label = if active {
            format!("[{}] {}", c.key, c.short)
        } else {
            format!(" —  {}", c.short)
        };
        let width = u16::try_from(display_width(&label)).unwrap_or(0);
        let target = Rect::new(x, rect.y, width, 1);
        Line::styled(label, choice_style(theme, active, idx == selected)).render(target, buf);
        if active {
            rects[idx] = target;
        }
        x = x.saturating_add(width + 2);
    }
    rects
}
