//! 工具调用人工审批浮窗与风险/Diff/命令预览渲染器。

mod preview;
mod render;

use std::collections::VecDeque;

use medal_protocol::{ApprovalDecision, ApprovalOptions, CapabilityKind, ToolCallId, TurnId};
use ratatui::layout::Rect;
use ratatui::text::Line;
use serde_json::Value;

use crate::theme::ThemePalette;

#[cfg(test)]
pub(super) use preview::MAX_APPROVAL_JSON_PREVIEW_LINES;
pub(super) use preview::build_approval_preview_lines;
pub(crate) use preview::escape_untrusted_text;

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
    /// 由执行内核统一计算好的可用审批选项与会话授权范围。
    pub options: ApprovalOptions,
}

impl PendingApproval {
    /// 返回 `[s]` 会话级放行按钮对应的安全决议（由 Core 预先计算，禁用时为 `None`）。
    pub const fn session_approval_decision(&self) -> Option<&ApprovalDecision> {
        self.options.session_decision.as_ref()
    }

    /// 返回细粒度会话级授权作用域标签（例如 `Some("cargo test *")`）。
    pub fn session_scope_pattern(&self) -> Option<&str> {
        self.options.session_scope.as_deref()
    }

    /// 判断本次审批是否允许通过 `[e]` 切换至 `Auto-Edit` 模式。
    pub const fn allows_auto_edit(&self, read_only: bool) -> bool {
        self.options.allow_auto_edit && !read_only
    }
}

#[derive(Debug, Clone)]
struct ApprovalPreviewCache {
    call_id: ToolCallId,
    width: u16,
    theme_key: u64,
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
        let theme_key = theme.cache_key();
        let hit = self.preview_cache.borrow().as_ref().is_some_and(|c| {
            c.call_id == req.call_id && c.width == width && c.theme_key == theme_key
        });
        if hit {
            return;
        }
        let cols = width.saturating_sub(4).max(1);
        let mut lines = Vec::new();
        if !matches!(
            req.tool_name.as_str(),
            "edit_file"
                | "multi_edit"
                | "write_file"
                | "shell_exec"
                | "shell_bg_start"
                | "spawn_subagent"
        ) {
            lines.extend(crate::wrap::wrap_line(
                &Line::from(ratatui::text::Span::styled(
                    escape_untrusted_text(&req.tool_name),
                    theme.bold,
                )),
                cols,
                None,
                None,
            ));
        }
        lines.extend(build_approval_preview_lines(req, width, theme));
        if !req.reason.trim().is_empty() {
            lines.extend(crate::wrap::wrap_line(
                &Line::styled(
                    format!("Reason  {}", escape_untrusted_text(&req.reason)),
                    theme.dim,
                ),
                cols,
                None,
                None,
            ));
        }
        *self.preview_cache.borrow_mut() = Some(ApprovalPreviewCache {
            call_id: req.call_id.clone(),
            width,
            theme_key,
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
        // 标题、预览、留白、四个操作与底部提示。拒绝理由编辑沿用原高度。
        let preview = u16::try_from(raw_preview.min(10)).unwrap_or(10);
        (7 + preview).clamp(9, 17).min(max_height)
    }
}
