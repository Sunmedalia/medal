//! 工具调用人工审批浮窗与风险/Diff/命令预览渲染器。

mod preview;
mod render;

use std::collections::VecDeque;

use medal_protocol::{CapabilityKind, ToolCallId, TurnId};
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
}
