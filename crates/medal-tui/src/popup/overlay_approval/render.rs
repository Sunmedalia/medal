//! 工具调用人工审批浮窗的 Ratatui 渲染辅助。

use medal_protocol::CapabilityKind;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use serde_json::Value;

use crate::chrome::render_key_hint_spans;
use crate::theme::ThemePalette;
use crate::transcript::format_tool_header;
use crate::wrap::{display_width, truncate_line_to_width, truncate_str_to_width};

use super::{ApprovalOverlayState, PendingApproval, escape_untrusted_text};

impl ApprovalOverlayState {
    /// 渲染审批卡片并返回（当输入拒绝理由时）硬件光标相对坐标。
    pub fn render(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        read_only: bool,
    ) -> Option<(u16, u16)> {
        self.render_with_lock(area, buf, theme, read_only, false)
    }

    /// 渲染审批卡片并展示热键安全解锁保护提示。
    pub fn render_with_lock(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        read_only: bool,
        hotkeys_locked: bool,
    ) -> Option<(u16, u16)> {
        let req = self.front()?;
        self.last_option_rects.set([Rect::ZERO; 4]);
        if area.width < 16 || area.height < 3 {
            return None;
        }
        if area.height < 6 {
            self.preview_meta.set((0, 0));
            render_compact_approval(req, area, buf, theme, read_only);
            return None;
        }

        let risk_style = approval_risk_style(req, theme);
        let rail = Span::styled("▎ ", risk_style);
        let inner_w = usize::from(area.width).saturating_sub(2);
        self.ensure_preview_cache(req, area.width, theme);
        let preview_empty = self
            .preview_cache
            .borrow()
            .as_ref()
            .is_none_or(|c| c.lines.is_empty());
        let vertical_opts =
            !self.editing_reason && (area.height >= 11 || (preview_empty && area.height >= 7));

        // 1. 顶栏：风险图标 + 队列进度 + 能力/联网徽标
        render_approval_header_row(
            req,
            self.queue.len(),
            hotkeys_locked,
            Rect::new(area.x, area.y, area.width, 1),
            inner_w,
            &rail,
            risk_style,
            buf,
            theme,
        );

        // 2. 目标摘要与原因行
        render_approval_target_row(
            req,
            Rect::new(area.x, area.y.saturating_add(1), area.width, 1),
            inner_w,
            &rail,
            buf,
            theme,
        );

        let (opts_rows, footer_rows, reason_rows) = if self.editing_reason {
            (1u16, 1u16, 2u16)
        } else if vertical_opts {
            (4u16, 1u16, 0u16)
        } else {
            (1u16, 1u16, 0u16)
        };
        let fixed_chrome = 2u16
            .saturating_add(opts_rows)
            .saturating_add(footer_rows)
            .saturating_add(reason_rows);
        let raw_middle = usize::from(area.height.saturating_sub(fixed_chrome));

        // 大屏且有充裕中间区时绘制上下柔和细分隔线；矮终端不浪费行高
        let use_hairlines = vertical_opts && raw_middle >= 3;
        let avail_preview = if use_hairlines {
            raw_middle.saturating_sub(2)
        } else {
            raw_middle
        };

        // 3. 预览滚动区
        let (preview_total, preview_start, preview_end) = self.render_preview_section(
            req,
            area,
            inner_w,
            &rail,
            use_hairlines,
            avail_preview,
            buf,
            theme,
        );

        // 4. 可选拒绝理由输入行与操作选项区
        let (cursor_pos, opt_rects) = self.render_action_section(
            req,
            area,
            inner_w,
            &rail,
            vertical_opts,
            opts_rows,
            footer_rows,
            reason_rows,
            read_only,
            buf,
            theme,
        );
        self.last_option_rects.set(opt_rects);

        // 5. 底部快捷键提示行（超屏预览时显式展示页/行位置与 PgUp/PgDn）
        let bottom_y = area.y.saturating_add(area.height.saturating_sub(1));
        render_approval_footer_row(
            Rect::new(area.x, bottom_y, area.width, 1),
            self.editing_reason,
            preview_total,
            preview_start,
            preview_end,
            buf,
            theme,
        );

        cursor_pos
    }

    #[expect(clippy::too_many_arguments, reason = "internal approval action helper")]
    fn render_action_section(
        &self,
        req: &PendingApproval,
        area: Rect,
        inner_w: usize,
        rail: &Span<'static>,
        vertical_opts: bool,
        opts_rows: u16,
        footer_rows: u16,
        reason_rows: u16,
        read_only: bool,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> (Option<(u16, u16)>, [Rect; 4]) {
        let session_enabled = req.session_approval_decision().is_some();
        let session_scope = req.session_scope_pattern();
        let auto_edit_locked = !req.allows_auto_edit(read_only);
        let mut cur_y = area
            .y
            .saturating_add(area.height)
            .saturating_sub(footer_rows)
            .saturating_sub(opts_rows)
            .saturating_sub(reason_rows);
        let cursor_pos = self.editing_reason.then(|| {
            render_approval_hairline(
                Rect::new(area.x, cur_y, area.width, 1),
                inner_w,
                rail,
                "",
                buf,
                theme,
            );
            cur_y = cur_y.saturating_add(1);
            let pos = render_deny_reason_row(
                &self.reason_input,
                Rect::new(area.x, cur_y, area.width, 1),
                inner_w,
                rail,
                buf,
                theme,
            );
            cur_y = cur_y.saturating_add(1);
            pos
        });
        let opt_rects = if vertical_opts {
            render_approval_options_vertical(
                self.selected,
                auto_edit_locked,
                session_enabled,
                session_scope,
                is_sandbox_bypass_request(req),
                Rect::new(area.x, cur_y, area.width, opts_rows),
                inner_w,
                rail,
                buf,
                theme,
            )
        } else {
            render_approval_options_row(
                self.selected,
                auto_edit_locked,
                session_enabled,
                session_scope,
                Rect::new(area.x, cur_y, area.width, 1),
                inner_w,
                rail,
                buf,
                theme,
            )
        };
        (cursor_pos, opt_rects)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "internal approval preview helper"
    )]
    fn render_preview_section(
        &self,
        req: &PendingApproval,
        area: Rect,
        inner_w: usize,
        rail: &Span<'static>,
        use_hairlines: bool,
        avail_preview: usize,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> (usize, usize, usize) {
        if avail_preview == 0 {
            self.preview_meta.set((0, 0));
            return (0, 0, 0);
        }
        self.ensure_preview_cache(req, area.width, theme);
        let cache = self.preview_cache.borrow();
        let preview = cache.as_ref().map_or(&[][..], |c| c.lines.as_slice());
        let total = preview.len();
        let max_s = total.saturating_sub(avail_preview);
        let start = self.preview_scroll.get().min(max_s);
        self.preview_scroll.set(start);
        self.preview_meta.set((total, avail_preview));
        let end = start.saturating_add(avail_preview).min(total);

        let mut cur_y = area.y.saturating_add(2);
        if use_hairlines {
            let badge = if total > avail_preview {
                format!(" {}-{}/{} ", start + 1, end, total)
            } else {
                String::new()
            };
            render_approval_hairline(
                Rect::new(area.x, cur_y, area.width, 1),
                inner_w,
                rail,
                &badge,
                buf,
                theme,
            );
            cur_y = cur_y.saturating_add(1);
        }
        for row in 0..avail_preview {
            let y = cur_y.saturating_add(u16::try_from(row).unwrap_or(0));
            render_approval_preview_row(
                Rect::new(area.x, y, area.width, 1),
                inner_w,
                rail,
                preview.get(start + row),
                buf,
                theme,
            );
        }
        if use_hairlines {
            let bot_sep_y = cur_y.saturating_add(u16::try_from(avail_preview).unwrap_or(0));
            render_approval_hairline(
                Rect::new(area.x, bot_sep_y, area.width, 1),
                inner_w,
                rail,
                "",
                buf,
                theme,
            );
        }
        (total, start, end)
    }
}

fn is_sandbox_bypass_request(req: &PendingApproval) -> bool {
    req.input
        .get("bypass_sandbox")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn approval_risk_style(req: &PendingApproval, theme: &ThemePalette) -> Style {
    let allow_net = req
        .input
        .get("allow_network")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if is_sandbox_bypass_request(req)
        || allow_net
        || matches!(req.capability, CapabilityKind::Network)
    {
        theme.error
    } else if matches!(req.capability, CapabilityKind::ProcessExec) {
        theme.warn
    } else {
        theme.info
    }
}

#[expect(clippy::too_many_arguments, reason = "internal approval header helper")]
fn render_approval_header_row(
    req: &PendingApproval,
    queue_len: usize,
    hotkeys_locked: bool,
    row_rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    risk_style: Style,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let queue_badge = if queue_len > 1 {
        format!(" (1/{queue_len})")
    } else {
        String::new()
    };
    let bypass_sandbox = is_sandbox_bypass_request(req);
    let allow_net = req
        .input
        .get("allow_network")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cap_label = if hotkeys_locked {
        format!("{:?} · unlocking…", req.capability)
    } else if bypass_sandbox {
        format!("{:?} · OUTSIDE SANDBOX", req.capability)
    } else if allow_net {
        format!("{:?} · NET", req.capability)
    } else {
        format!("{:?}", req.capability)
    };
    let cap_w = display_width(&cap_label);
    let title = if bypass_sandbox {
        format!("⚠ OUTSIDE SANDBOX Approval{queue_badge}")
    } else {
        format!("⚠ Approval Required{queue_badge}")
    };
    let title_budget = inner_w.saturating_sub(cap_w.saturating_add(2)).max(12);
    let clipped_title = truncate_str_to_width(&title, title_budget);
    let used = display_width(&clipped_title);
    let mut spans = vec![rail.clone(), Span::styled(clipped_title, risk_style)];
    if used.saturating_add(cap_w).saturating_add(1) <= inner_w {
        let gap = inner_w.saturating_sub(used).saturating_sub(cap_w);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(
            cap_label,
            if bypass_sandbox || allow_net {
                theme.error
            } else {
                theme.dim
            },
        ));
    }
    Line::from(spans).render(row_rect, buf);
}

fn render_approval_target_row(
    req: &PendingApproval,
    row_rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let header = escape_untrusted_text(&format_tool_header(&req.tool_name, Some(&req.input)));
    let reason = escape_untrusted_text(&req.reason);
    let mut content_spans = Vec::new();
    if let Some((verb, rest)) = header.split_once('(') {
        content_spans.push(Span::styled(verb.to_owned(), theme.accent));
        content_spans.push(Span::styled(format!("({rest}"), theme.bold));
    } else {
        content_spans.push(Span::styled(header, theme.bold));
    }
    if !reason.trim().is_empty() {
        content_spans.push(Span::styled(format!("  {reason}"), theme.dim));
    }
    let clipped = truncate_line_to_width(
        &Line::from(content_spans),
        u16::try_from(inner_w).unwrap_or(u16::MAX),
    );
    let mut spans = vec![rail.clone()];
    spans.extend(clipped.spans);
    Line::from(spans).render(row_rect, buf);
}

fn render_approval_hairline(
    row_rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    badge: &str,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let bw = display_width(badge);
    let left_len = inner_w.saturating_sub(bw).saturating_sub(3);
    let right_len = inner_w.saturating_sub(left_len).saturating_sub(bw);
    let mut spans = vec![
        rail.clone(),
        Span::styled("─".repeat(left_len), theme.divider),
    ];
    if !badge.is_empty() {
        spans.push(Span::styled(badge.to_owned(), theme.dim));
    }
    if right_len > 0 {
        spans.push(Span::styled("─".repeat(right_len), theme.divider));
    }
    Line::from(spans).render(row_rect, buf);
}

fn render_approval_preview_row(
    row_rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    line_opt: Option<&Line<'static>>,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let mut spans = vec![rail.clone(), Span::styled("│ ", theme.divider)];
    let content_w = inner_w.saturating_sub(2);
    if let Some(line) = line_opt {
        let clipped = truncate_line_to_width(line, u16::try_from(content_w).unwrap_or(u16::MAX));
        spans.extend(clipped.spans);
    }
    Line::from(spans).render(row_rect, buf);
}

fn render_compact_approval(
    req: &PendingApproval,
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    read_only: bool,
) {
    let w = usize::from(area.width);
    let header = escape_untrusted_text(&format_tool_header(&req.tool_name, Some(&req.input)));
    let row0 = truncate_str_to_width(&format!("▎ ⚠ Approval Required: {header}"), w);
    Line::from(Span::styled(row0, theme.warn))
        .render(Rect::new(area.x, area.y, area.width, 1), buf);
    let session_enabled = req.session_approval_decision().is_some();
    let auto_edit_enabled = req.allows_auto_edit(read_only);
    let actions = match (session_enabled, auto_edit_enabled) {
        (true, true) => "  [y] once  [s] sess  [e] auto  [n] deny ",
        (true, false) => "  [y] once  [s] session  [n] deny ",
        (false, true) => "  [y] once  [e] auto  [n] deny ",
        (false, false) => "  [y] once  [n] deny ",
    };
    Line::from(Span::styled(truncate_str_to_width(actions, w), theme.bold)).render(
        Rect::new(area.x, area.y.saturating_add(1), area.width, 1),
        buf,
    );
}

fn render_deny_reason_row(
    reason: &str,
    row_rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    buf: &mut Buffer,
    theme: &ThemePalette,
) -> (u16, u16) {
    let prefix = "Deny reason › ";
    let clipped_val = truncate_str_to_width(reason, inner_w.saturating_sub(display_width(prefix)));
    let pad = inner_w
        .saturating_sub(display_width(prefix))
        .saturating_sub(display_width(&clipped_val));
    Line::from(vec![
        rail.clone(),
        Span::styled(prefix, theme.error),
        Span::styled(clipped_val.clone(), theme.normal),
        Span::raw(" ".repeat(pad)),
    ])
    .render(row_rect, buf);
    let cx = row_rect
        .x
        .saturating_add(2)
        .saturating_add(u16::try_from(display_width(prefix)).unwrap_or(0))
        .saturating_add(u16::try_from(display_width(&clipped_val)).unwrap_or(0));
    (cx, row_rect.y)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal vertical options renderer"
)]
fn render_approval_options_vertical(
    selected: usize,
    read_only: bool,
    session_enabled: bool,
    session_scope: Option<&str>,
    bypass_sandbox: bool,
    rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    buf: &mut Buffer,
    theme: &ThemePalette,
) -> [Rect; 4] {
    let session_desc = if !session_enabled {
        if bypass_sandbox {
            "Disabled for unsandboxed commands".to_owned()
        } else {
            "Unavailable for compound/network shell".to_owned()
        }
    } else if let Some(scope) = session_scope {
        format!(
            "Approve \"{}\" in this session",
            truncate_str_to_width(scope, 28)
        )
    } else {
        "Approve this tool for the rest of the session".to_owned()
    };
    let auto_desc = if read_only {
        "Locked by --sandbox read-only"
    } else {
        "Approve & auto-allow workspace file edits"
    };
    let rows_data: [(&str, &str, &str, bool); 4] = [
        ("[y]", "Allow once", "Run this tool call once", true),
        ("[s]", "Allow for session", &session_desc, session_enabled),
        ("[e]", "Auto-Edit mode", auto_desc, !read_only),
        ("[n]", "Deny", "Reject call (press r to add reason)", true),
    ];

    let mut rects = [Rect::ZERO; 4];
    for (idx, (keycap, label, desc, enabled)) in rows_data.iter().enumerate() {
        let y = rect.y.saturating_add(u16::try_from(idx).unwrap_or(0));
        let row_r = Rect::new(rect.x, y, rect.width, 1);
        rects[idx] = row_r;

        let is_sel = idx == selected;
        let marker = if is_sel { "▸ " } else { "  " };
        let key_style = if !enabled {
            theme.dim
        } else if is_sel {
            theme.selection
        } else {
            theme.key_hint
        };
        let label_style = if !enabled {
            theme.dim
        } else if is_sel {
            theme.selection
        } else {
            theme.normal
        };
        let desc_style = if is_sel && *enabled {
            theme.selection
        } else {
            theme.dim
        };

        let left_text = format!("{marker}{keycap} {label}");
        let left_col_w = 24usize.min(inner_w / 2).max(display_width(&left_text));
        let pad_mid = left_col_w
            .saturating_sub(display_width(&left_text))
            .saturating_add(2);
        let desc_budget = inner_w
            .saturating_sub(display_width(&left_text))
            .saturating_sub(pad_mid);
        let clipped_desc = truncate_str_to_width(desc, desc_budget);
        let used = display_width(&left_text)
            .saturating_add(pad_mid)
            .saturating_add(display_width(&clipped_desc));
        let pad_end = inner_w.saturating_sub(used);

        let mut spans = vec![
            rail.clone(),
            Span::styled(marker, label_style),
            Span::styled((*keycap).to_owned(), key_style),
            Span::styled(format!(" {label}"), label_style),
            Span::styled(" ".repeat(pad_mid), label_style),
        ];
        if desc_budget > 0 {
            spans.push(Span::styled(clipped_desc, desc_style));
        }
        if pad_end > 0 {
            spans.push(Span::styled(" ".repeat(pad_end), label_style));
        }
        truncate_line_to_width(&Line::from(spans), rect.width).render(row_r, buf);
    }
    rects
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal horizontal options renderer"
)]
fn render_approval_options_row(
    selected: usize,
    read_only: bool,
    session_enabled: bool,
    session_scope: Option<&str>,
    row_rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    buf: &mut Buffer,
    theme: &ThemePalette,
) -> [Rect; 4] {
    let scoped_session_label = session_scope.map(|scope| {
        let short = truncate_str_to_width(scope, 22);
        format!("[s] Session ({short})")
    });
    let full_session_label = scoped_session_label.as_deref().unwrap_or("[s] Session");
    let full_options = [
        ("[y] Once", true),
        (full_session_label, session_enabled),
        ("[e] Auto-Edit", !read_only),
        ("[n] Deny  [r] Reason", true),
    ];
    let compact_options = [
        ("[y]Once", true),
        ("[s]Sess", session_enabled),
        ("[e]Auto", !read_only),
        ("[n]/[r]", true),
    ];
    let mini_options = [
        ("[y]", true),
        ("[s]", session_enabled),
        ("[e]", !read_only),
        ("[n]/[r]", true),
    ];
    let options_width = |opts: &[(&str, bool); 4], sep_w: usize| -> usize {
        opts.iter().map(|(l, _)| display_width(l)).sum::<usize>() + sep_w * 3
    };
    let (options, sep) = if options_width(&full_options, 2) <= inner_w {
        (full_options, "  ")
    } else if options_width(&compact_options, 1) <= inner_w {
        (compact_options, " ")
    } else {
        (mini_options, " ")
    };

    let mut rects = [Rect::ZERO; 4];
    let max_x = row_rect.x.saturating_add(row_rect.width);
    let mut cursor_x = row_rect.x.saturating_add(2);
    let sep_w = u16::try_from(display_width(sep)).unwrap_or(1);
    let mut inner_spans = Vec::new();
    for (idx, (label, enabled)) in options.iter().enumerate() {
        if idx > 0 {
            inner_spans.push(Span::raw(sep));
            cursor_x = cursor_x.saturating_add(sep_w);
        }
        let w = u16::try_from(display_width(label)).unwrap_or(0);
        if cursor_x < max_x {
            let clipped_w = w.min(max_x.saturating_sub(cursor_x));
            rects[idx] = Rect::new(cursor_x, row_rect.y, clipped_w, 1);
        }
        cursor_x = cursor_x.saturating_add(w);
        let style = if !enabled {
            theme.dim
        } else if idx == selected {
            theme.selection
        } else {
            theme.normal
        };
        inner_spans.push(Span::styled((*label).to_owned(), style));
    }
    let inner_line = truncate_line_to_width(
        &Line::from(inner_spans),
        u16::try_from(inner_w).unwrap_or(u16::MAX),
    );
    let mut opt_spans = vec![rail.clone()];
    opt_spans.extend(inner_line.spans);
    Line::from(opt_spans).render(row_rect, buf);
    rects
}

fn render_approval_footer_row(
    row_rect: Rect,
    editing_reason: bool,
    preview_total: usize,
    preview_start: usize,
    preview_end: usize,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let has_more = preview_total > 0 && (preview_start > 0 || preview_end < preview_total);
    let range_str;
    let mut hints: Vec<(&str, &str)> = Vec::new();
    if has_more {
        range_str = format!("{}-{}/{preview_total}", preview_start + 1, preview_end);
        hints.push(("PgUp/PgDn", range_str.as_str()));
    }
    if editing_reason {
        hints.extend([("Enter", "deny"), ("Esc", "back")]);
    } else {
        hints.extend([("↑/↓", "move"), ("Enter", "confirm"), ("r", "reason")]);
    }
    let spans = render_key_hint_spans(&hints, theme, usize::from(row_rect.width));
    Line::from(spans).render(row_rect, buf);
}
