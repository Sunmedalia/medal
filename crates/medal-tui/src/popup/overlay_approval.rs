//! 工具调用人工审批浮窗与风险/Diff/命令预览渲染器。

use std::collections::VecDeque;

use medal_protocol::{CapabilityKind, ToolCallId, TurnId};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use serde_json::Value;

use crate::chrome::render_key_hint_spans;
use crate::diff::build_edit_preview_diff;
use crate::theme::ThemePalette;
use crate::transcript::format_tool_header;
use crate::wrap::{display_width, truncate_line_to_width, truncate_str_to_width, wrap_line};

/// 挂起的工具人工审批请求条目。
#[derive(Debug, Clone)]
pub struct PendingApproval {
    /// 所属 Turn ID。
    pub turn_id: TurnId,
    /// 调用 ID。
    pub call_id: ToolCallId,
    /// 工具名称。
    pub tool_name: String,
    /// 提议的入参 JSON。
    pub input: Value,
    /// 安全能力分类。
    pub capability: CapabilityKind,
    /// 触发确认的原因。
    pub reason: String,
}

impl PendingApproval {
    /// 是否为受细粒度命令前缀约束的 Shell 执行类工具。
    pub fn is_shell_tool(&self) -> bool {
        matches!(self.tool_name.as_str(), "shell_exec" | "shell_bg_start")
    }

    /// 计算 `[s]` 会话级放行按钮对应的安全决议；复合/联网/解释器 Shell 命令返回 `None`（禁用）。
    pub fn session_approval_decision(&self) -> Option<medal_protocol::ApprovalDecision> {
        if self.is_shell_tool() {
            medal_core::suggest_session_approval_scope(&self.tool_name, &self.input).map(
                |pattern| medal_protocol::ApprovalDecision::ApprovePatternForSession { pattern },
            )
        } else {
            Some(medal_protocol::ApprovalDecision::ApproveForSession)
        }
    }

    /// 返回 Shell 工具对应的细粒度作用域标签（例如 `Some("cargo test *")`）。
    pub fn session_scope_pattern(&self) -> Option<String> {
        if self.is_shell_tool() {
            medal_core::suggest_session_approval_scope(&self.tool_name, &self.input)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone)]
struct ApprovalPreviewCache {
    call_id: ToolCallId,
    width: u16,
    lines: Vec<Line<'static>>,
}

/// 审批内联覆盖层状态（支持并发工具多请求 FIFO 排队、滚动预览、风险分级与鼠标交互）。
#[derive(Debug, Clone, Default)]
pub struct ApprovalOverlayState {
    /// 排队中的待审批请求。
    pub queue: VecDeque<PendingApproval>,
    /// 当前选中按钮 (`0=once`, `1=session`, `2=auto-edit`, `3=deny`)。
    pub selected: usize,
    /// 是否正在输入拒绝理由。
    pub editing_reason: bool,
    /// 用户输入的拒绝理由草稿。
    pub reason_input: String,
    /// 拒绝理由光标字节偏移。
    pub(crate) reason_cursor: usize,
    /// 在覆盖其他浮窗弹出审批时，防止正在输入中的快捷键瞬间误确认的解锁 tick 阈值。
    pub hotkeys_armed_after_tick: u64,
    /// 预览滚动顶行偏移（行数）。
    preview_scroll: std::cell::Cell<usize>,
    /// 最近一次渲染时的 `(总预览行数, 可视预览行数)`。
    preview_meta: std::cell::Cell<(usize, usize)>,
    /// 最近一次渲染的 4 个选项命中矩形（`0=once`, `1=session`, `2=auto-edit`, `3=deny`）。
    last_option_rects: std::cell::Cell<[Rect; 4]>,
    preview_cache: std::cell::RefCell<Option<ApprovalPreviewCache>>,
}

impl ApprovalOverlayState {
    /// 推入一条待审批请求。
    pub fn push(&mut self, req: PendingApproval) {
        self.queue.push_back(req);
    }

    /// 取出当前队首审批请求并复位本地光标态。
    pub fn pop_front(&mut self) -> Option<PendingApproval> {
        let item = self.queue.pop_front();
        self.selected = 0;
        self.editing_reason = false;
        self.reason_input.clear();
        self.reason_cursor = 0;
        self.hotkeys_armed_after_tick = 0;
        self.preview_scroll.set(0);
        self.preview_meta.set((0, 0));
        self.last_option_rects.set([Rect::ZERO; 4]);
        *self.preview_cache.borrow_mut() = None;
        item
    }

    pub(crate) fn page_preview(&self, forward: bool) {
        let (total, visible) = self.preview_meta.get();
        let step = visible.max(1);
        let max_s = total.saturating_sub(visible);
        let cur = self.preview_scroll.get().min(max_s);
        let next = if forward {
            cur.saturating_add(step).min(max_s)
        } else {
            cur.saturating_sub(step)
        };
        self.preview_scroll.set(next);
    }

    pub(crate) fn scroll_preview(&self, delta: isize) -> bool {
        let (total, visible) = self.preview_meta.get();
        if visible == 0 || total <= visible {
            return false;
        }
        let max_s = total.saturating_sub(visible);
        let cur = self.preview_scroll.get().min(max_s);
        let next = if delta >= 0 {
            cur.saturating_add(delta.unsigned_abs()).min(max_s)
        } else {
            cur.saturating_sub(delta.unsigned_abs())
        };
        if next == cur {
            return false;
        }
        self.preview_scroll.set(next);
        true
    }

    pub(crate) fn hit_test_option(&self, col: u16, row: u16) -> Option<usize> {
        let rects = self.last_option_rects.get();
        rects.iter().position(|r| {
            r.width > 0
                && r.height > 0
                && col >= r.x
                && col < r.x.saturating_add(r.width)
                && row >= r.y
                && row < r.y.saturating_add(r.height)
        })
    }

    fn ensure_preview_cache(&self, req: &PendingApproval, width: u16, theme: &ThemePalette) {
        let hit = self
            .preview_cache
            .borrow()
            .as_ref()
            .is_some_and(|c| c.call_id == req.call_id && c.width == width);
        if hit {
            return;
        }
        let lines = build_approval_preview_lines(req, width, theme);
        *self.preview_cache.borrow_mut() = Some(ApprovalPreviewCache {
            call_id: req.call_id.clone(),
            width,
            lines,
        });
    }

    /// 返回队首待审请求只读引用。
    pub fn front(&self) -> Option<&PendingApproval> {
        self.queue.front()
    }

    /// 审批卡片所需渲染高度（大屏优先展示纵向选项说明与充裕预览，矮终端优雅降级且严格不超 `max_height`）。
    pub fn desired_height(&self, width: u16, max_height: u16, theme: &ThemePalette) -> u16 {
        let Some(req) = self.front() else {
            return 0;
        };
        if max_height == 0 {
            return 0;
        }
        self.ensure_preview_cache(req, width, theme);
        let raw_preview = self
            .preview_cache
            .borrow()
            .as_ref()
            .map_or(0, |c| c.lines.len());
        if !self.editing_reason && max_height >= 11 {
            if raw_preview == 0 {
                // 顶栏(1) + 摘要(1) + 4个纵向选项(4) + 底提示(1) = 7
                return 7u16.min(max_height);
            }
            // 顶栏(1) + 摘要(1) + 预览顶线(1) + 预览(<=10) + 预览底线(1) + 4个纵向选项(4) + 底提示(1)
            let total = 9usize.saturating_add(raw_preview.min(10));
            return u16::try_from(total)
                .unwrap_or(max_height)
                .clamp(11, max_height);
        }
        let preview_lines = raw_preview.min(6);
        let chrome = if self.editing_reason { 6usize } else { 4usize };
        let total = chrome.saturating_add(preview_lines);
        let min_h = 7u16.min(max_height);
        u16::try_from(total)
            .unwrap_or(max_height)
            .clamp(min_h, max_height)
    }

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
                read_only,
                session_enabled,
                session_scope.as_deref(),
                Rect::new(area.x, cur_y, area.width, opts_rows),
                inner_w,
                rail,
                buf,
                theme,
            )
        } else {
            render_approval_options_row(
                self.selected,
                read_only,
                session_enabled,
                session_scope.as_deref(),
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

fn approval_risk_style(req: &PendingApproval, theme: &ThemePalette) -> Style {
    let allow_net = req
        .input
        .get("allow_network")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if allow_net || matches!(req.capability, CapabilityKind::Network) {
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
    let allow_net = req
        .input
        .get("allow_network")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let cap_label = if hotkeys_locked {
        format!("{:?} · unlocking…", req.capability)
    } else if allow_net {
        format!("{:?} · NET", req.capability)
    } else {
        format!("{:?}", req.capability)
    };
    let cap_w = display_width(&cap_label);
    let title = format!("⚠ Approval Required{queue_badge}");
    let title_budget = inner_w.saturating_sub(cap_w.saturating_add(2)).max(12);
    let clipped_title = truncate_str_to_width(&title, title_budget);
    let used = display_width(&clipped_title);
    let mut spans = vec![rail.clone(), Span::styled(clipped_title, risk_style)];
    if used.saturating_add(cap_w).saturating_add(1) <= inner_w {
        let gap = inner_w.saturating_sub(used).saturating_sub(cap_w);
        spans.push(Span::raw(" ".repeat(gap)));
        spans.push(Span::styled(
            cap_label,
            if allow_net { theme.error } else { theme.dim },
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
    let actions = if read_only {
        "  [y] once  [s] session  [n] deny "
    } else {
        "  [y] once  [s] sess  [e] auto  [n] deny "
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
    rect: Rect,
    inner_w: usize,
    rail: &Span<'static>,
    buf: &mut Buffer,
    theme: &ThemePalette,
) -> [Rect; 4] {
    let session_desc = if !session_enabled {
        "Unavailable for compound/network shell".to_owned()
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

fn is_untrusted_terminal_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )
}

pub(crate) fn escape_untrusted_text(line: &str) -> String {
    let mut text = String::with_capacity(line.len());
    for ch in line.chars() {
        if is_untrusted_terminal_char(ch) {
            text.extend(ch.escape_debug());
        } else {
            text.push(ch);
        }
    }
    text
}

pub(super) fn build_approval_preview_lines(
    req: &PendingApproval,
    width: u16,
    theme: &ThemePalette,
) -> Vec<Line<'static>> {
    let cols = width.saturating_sub(4).max(1);
    if req.tool_name == "edit_file"
        && let (Some(path), Some(old), Some(new)) = (
            req.input.get("path").and_then(Value::as_str),
            req.input.get("old_text").and_then(Value::as_str),
            req.input.get("new_text").and_then(Value::as_str),
        )
    {
        let mut out = Vec::new();
        for mut line in build_edit_preview_diff(path, old, new, None, theme) {
            for span in &mut line.spans {
                if span.content.chars().any(is_untrusted_terminal_char) {
                    span.content = escape_untrusted_text(span.content.as_ref()).into();
                }
            }
            out.extend(wrap_line(&line, cols, None, None));
        }
        return out;
    }

    if req.tool_name == "multi_edit"
        && let Some(preview) = build_multi_edit_preview_lines(&req.input, cols, theme)
    {
        return preview;
    }

    if req.tool_name == "write_file"
        && let Some(preview) = build_write_file_preview_lines(&req.input, cols, theme)
    {
        return preview;
    }

    if matches!(req.tool_name.as_str(), "shell_exec" | "shell_bg_start")
        && let Some(preview) = build_shell_preview_lines(req, cols, theme)
    {
        return preview;
    }

    if req.tool_name == "spawn_subagent"
        && let Some(preview) = build_subagent_preview_lines(&req.input, cols, theme)
    {
        return preview;
    }

    let (pretty, truncated_bytes) =
        format_bounded_json_preview(&req.input, MAX_APPROVAL_JSON_PREVIEW_BYTES);
    let mut out = Vec::new();
    let mut hit_line_cap = false;
    for line in pretty.lines() {
        let safe = escape_untrusted_text(line);
        let wrapped = wrap_line(
            &Line::from(Span::styled(format!("  {safe}"), theme.normal)),
            cols,
            None,
            None,
        );
        if out.len().saturating_add(wrapped.len()) > MAX_APPROVAL_JSON_PREVIEW_LINES {
            let room = MAX_APPROVAL_JSON_PREVIEW_LINES.saturating_sub(out.len());
            out.extend(wrapped.into_iter().take(room));
            hit_line_cap = true;
            break;
        }
        out.extend(wrapped);
    }
    if truncated_bytes || hit_line_cap {
        let note = if truncated_bytes {
            "  … (JSON preview truncated at 16 KiB)"
        } else {
            "  … (JSON preview truncated at 200 lines)"
        };
        out.push(Line::from(Span::styled(note, theme.dim)));
    }
    out
}

const MAX_APPROVAL_JSON_PREVIEW_BYTES: usize = 16 * 1024;
pub(super) const MAX_APPROVAL_JSON_PREVIEW_LINES: usize = 200;

struct BoundedPreviewWriter {
    buf: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl std::io::Write for BoundedPreviewWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if self.buf.len() >= self.limit {
            self.truncated = true;
            return Err(std::io::Error::other("preview byte cap reached"));
        }
        let room = self.limit.saturating_sub(self.buf.len());
        if data.len() <= room {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        } else {
            self.buf.extend_from_slice(&data[..room]);
            self.truncated = true;
            Err(std::io::Error::other("preview byte cap reached"))
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn format_bounded_json_preview(value: &Value, max_bytes: usize) -> (String, bool) {
    let mut writer = BoundedPreviewWriter {
        buf: Vec::with_capacity(max_bytes.min(4096)),
        limit: max_bytes,
        truncated: false,
    };
    let _ = serde_json::to_writer_pretty(&mut writer, value);
    let mut valid_len = writer.buf.len();
    while valid_len > 0 && std::str::from_utf8(&writer.buf[..valid_len]).is_err() {
        valid_len -= 1;
    }
    writer.buf.truncate(valid_len);
    let text = String::from_utf8(writer.buf).unwrap_or_default();
    (text, writer.truncated)
}

fn build_shell_preview_lines(
    req: &PendingApproval,
    cols: u16,
    theme: &ThemePalette,
) -> Option<Vec<Line<'static>>> {
    let cmd = req.input.get("command").and_then(Value::as_str)?;
    let network = req
        .input
        .get("allow_network")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let bg_tag = if req.tool_name == "shell_bg_start" {
        " (background)"
    } else {
        ""
    };
    let mut out = wrap_line(
        &Line::styled(format!("allow_network: {network}{bg_tag}"), theme.warn),
        cols,
        None,
        None,
    );
    if let Some(cwd) = req.input.get("cwd").and_then(Value::as_str) {
        let safe_cwd = escape_untrusted_text(&format!("{cwd:?}"));
        out.extend(wrap_line(
            &Line::styled(format!("cwd: {safe_cwd}"), theme.dim),
            cols,
            None,
            None,
        ));
    }
    for (idx, line) in cmd.split('\n').enumerate() {
        let prefix = if idx == 0 { "$ " } else { "| " };
        let text = format!("{prefix}{}", escape_untrusted_text(line));
        out.extend(wrap_line(
            &Line::styled(text, theme.shell_accent),
            cols,
            None,
            None,
        ));
    }
    Some(out)
}

fn build_subagent_preview_lines(
    input: &Value,
    cols: u16,
    theme: &ThemePalette,
) -> Option<Vec<Line<'static>>> {
    let prompt = input.get("prompt").and_then(Value::as_str)?;
    let read_only = input
        .get("read_only")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let model = input
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("inherit");
    let effort = input
        .get("effort")
        .and_then(Value::as_str)
        .unwrap_or("inherit");
    let mode_label = if read_only {
        "read-only (parallel)"
    } else {
        "standard (serial)"
    };
    let safe_model = escape_untrusted_text(model);
    let safe_effort = escape_untrusted_text(effort);
    let mut out = wrap_line(
        &Line::styled(
            format!("mode: {mode_label} · model: {safe_model} · effort: {safe_effort}"),
            theme.info,
        ),
        cols,
        None,
        None,
    );
    for line in prompt.lines().take(20) {
        out.extend(wrap_line(
            &Line::styled(escape_untrusted_text(line), theme.normal),
            cols,
            None,
            None,
        ));
    }
    Some(out)
}

fn build_multi_edit_preview_lines(
    input: &Value,
    cols: u16,
    theme: &ThemePalette,
) -> Option<Vec<Line<'static>>> {
    let path = input.get("path").and_then(Value::as_str)?;
    let edits = input.get("edits").and_then(Value::as_array)?;
    let mut out = Vec::new();
    for (idx, edit) in edits.iter().enumerate() {
        let (Some(old), Some(new)) = (
            edit.get("old_text").and_then(Value::as_str),
            edit.get("new_text").and_then(Value::as_str),
        ) else {
            continue;
        };
        let label = format!("{path} [edit #{}/{}]", idx + 1, edits.len());
        for mut line in build_edit_preview_diff(&label, old, new, None, theme) {
            for span in &mut line.spans {
                if span.content.chars().any(is_untrusted_terminal_char) {
                    span.content = escape_untrusted_text(span.content.as_ref()).into();
                }
            }
            out.extend(wrap_line(&line, cols, None, None));
        }
    }
    (!out.is_empty()).then_some(out)
}

fn build_write_file_preview_lines(
    input: &Value,
    cols: u16,
    theme: &ThemePalette,
) -> Option<Vec<Line<'static>>> {
    let path = input.get("path").and_then(Value::as_str)?;
    let content = input.get("content").and_then(Value::as_str)?;
    let total_lines = content.lines().count();
    let mut out = wrap_line(
        &Line::styled(
            format!(
                "+++ {} ({} bytes, {} lines)",
                escape_untrusted_text(path),
                content.len(),
                total_lines
            ),
            theme.diff_header,
        ),
        cols,
        None,
        None,
    );
    for (idx, raw) in content.lines().take(80).enumerate() {
        let safe = escape_untrusted_text(raw);
        let line = Line::styled(format!("  +{:>3} | {safe}", idx + 1), theme.diff_add);
        out.extend(wrap_line(&line, cols, None, None));
    }
    if total_lines > 80 {
        out.push(Line::styled(
            format!("  … +{} more line(s)", total_lines - 80),
            theme.dim,
        ));
    }
    Some(out)
}
