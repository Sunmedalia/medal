//! 全屏侧边滚动条几何计算与双击展开的「输入横条导览栏（Prompt Rail）」渲染及命中逻辑。

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};

use crate::theme::ThemePalette;
use crate::transcript::{TranscriptEntry, TranscriptLog};
use crate::wrap::{display_width, truncate_str_to_width, wrap_line_with_meta};

use super::TranscriptLineCache;

/// 展开后的右侧输入横条导览栏宽度（含左侧 1 列留白 + 4 列横条区）。
pub(super) const RAIL_WIDTH: u16 = 5;
const MIN_PANE_WIDTH_FOR_RAIL: u16 = 20;
const MIN_PANE_HEIGHT_FOR_RAIL: u16 = 3;
const MAX_PREVIEW_CARD_WIDTH: u16 = 54;
const MIN_PREVIEW_CARD_WIDTH: u16 = 18;
const MAX_PREVIEW_BODY_LINES: usize = 6;

/// 当前帧右侧滚动条的像素/单元格几何参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ScrollbarGeometry {
    pub rect: Rect,
    pub pane_rows: usize,
    pub total_rows: usize,
    pub max_scroll: usize,
    pub thumb_top: usize,
    pub thumb_h: usize,
    pub track_avail: usize,
}

impl ScrollbarGeometry {
    pub(super) fn compute(pane_rect: Rect, total_rows: usize, scroll: usize) -> Option<Self> {
        if pane_rect.width == 0 || pane_rect.height == 0 {
            return None;
        }
        let pane_rows = usize::from(pane_rect.height);
        let max_scroll = total_rows.saturating_sub(pane_rows);
        let sb_x = pane_rect
            .x
            .saturating_add(pane_rect.width.saturating_sub(1));
        let rect = Rect::new(sb_x, pane_rect.y, 1, pane_rect.height);
        let thumb_h = (pane_rows.saturating_mul(pane_rows) / total_rows.max(1)).clamp(1, pane_rows);
        let track_avail = pane_rows.saturating_sub(thumb_h);
        let thumb_top = scroll
            .min(max_scroll)
            .saturating_mul(track_avail)
            .checked_div(max_scroll)
            .unwrap_or(0);
        Some(Self {
            rect,
            pane_rows,
            total_rows,
            max_scroll,
            thumb_top,
            thumb_h,
            track_avail,
        })
    }

    pub(super) const fn is_scrollable(self) -> bool {
        self.total_rows > self.pane_rows && self.max_scroll > 0
    }

    pub(super) fn contains(self, col: u16, row: u16) -> bool {
        self.rect.contains((col, row).into())
    }

    pub(super) fn rel_row_clamped(self, row: u16) -> usize {
        if row <= self.rect.y {
            0
        } else {
            usize::from(row - self.rect.y).min(self.pane_rows.saturating_sub(1))
        }
    }

    pub(super) const fn hits_thumb(self, rel_row: usize) -> bool {
        rel_row >= self.thumb_top && rel_row < self.thumb_top.saturating_add(self.thumb_h)
    }

    pub(super) fn scroll_for_track_click(self, rel_row: usize) -> usize {
        if !self.is_scrollable() {
            return 0;
        }
        if rel_row == 0 {
            return 0;
        }
        if rel_row.saturating_add(1) >= self.pane_rows {
            return self.max_scroll;
        }
        let desired_top = rel_row
            .saturating_sub(self.thumb_h / 2)
            .min(self.track_avail);
        self.scroll_for_thumb_top(desired_top)
    }

    pub(super) fn scroll_for_thumb_drag(self, rel_row: usize, grab_offset: usize) -> usize {
        if !self.is_scrollable() {
            return 0;
        }
        let desired_top = rel_row.saturating_sub(grab_offset).min(self.track_avail);
        self.scroll_for_thumb_top(desired_top)
    }

    fn scroll_for_thumb_top(self, thumb_top: usize) -> usize {
        if self.track_avail == 0 || thumb_top == 0 {
            return 0;
        }
        if thumb_top >= self.track_avail {
            return self.max_scroll;
        }
        thumb_top
            .saturating_mul(self.max_scroll)
            .saturating_add(self.track_avail / 2)
            .checked_div(self.track_avail)
            .unwrap_or(0)
            .min(self.max_scroll)
    }
}

/// 滚动条左键按下/拖拽态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ScrollbarDragState {
    pub grab_offset: usize,
    pub dragged: bool,
    pub clicked_track: bool,
    pub pre_click_scroll: usize,
    pub pre_click_follow_tail: bool,
    pub press_row: u16,
}

/// 导览栏中单条用户输入（`UserMessage`）的定位索引。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PromptRailEntry {
    /// 1-based 用户输入序号。
    pub prompt_num: usize,
    /// 对应的 `TranscriptLog` 条目索引。
    pub entry_idx: usize,
    /// 该条目在全屏视觉行缓存中的起始行。
    pub start_line: usize,
    /// 横条视觉长度（2..=4 列），微弱反映输入长度层次。
    pub bar_len: u8,
}

/// 导览栏屏幕上单个可见横条的垂直命中槽。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PromptRailSlot {
    pub y_start: u16,
    pub y_end: u16,
    pub bar_y: u16,
    pub prompt_idx: usize,
}

/// 导览栏左键按压与滑动状态机。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum RailScrubState {
    #[default]
    Idle,
    Pressed,
    Dragged,
}

/// 双击滚动条展开的侧边输入横条导览栏状态。
#[derive(Debug, Clone, Default)]
pub(super) struct PromptRailState {
    pub open: bool,
    pub rail_scroll: usize,
    pub hovered_idx: Option<usize>,
    pub active_idx: Option<usize>,
    pub scrub: RailScrubState,
    pub last_rail_click: Option<(u64, u16)>,
    pub entries: Vec<PromptRailEntry>,
    pub slots: Vec<PromptRailSlot>,
    pub rail_rect: Rect,
    pub preview_rect: Rect,
    pub has_overflow_arrows: bool,
}

impl PromptRailState {
    pub(super) const fn can_fit(pane_rect: Rect) -> bool {
        pane_rect.width >= MIN_PANE_WIDTH_FOR_RAIL && pane_rect.height >= MIN_PANE_HEIGHT_FOR_RAIL
    }

    pub(super) const fn is_scrubbing(&self) -> bool {
        !matches!(self.scrub, RailScrubState::Idle)
    }

    pub(super) fn preview_hover_contains(&self, col: u16, row: u16) -> bool {
        if self.preview_rect.width == 0 || self.preview_rect.height == 0 {
            return false;
        }
        let in_preview = self.preview_rect.contains((col, row).into());
        let in_bridge = self.rail_rect.width > 0
            && row >= self.preview_rect.y
            && row < self.preview_rect.bottom()
            && col >= self.preview_rect.right()
            && col < self.rail_rect.x;
        in_preview || in_bridge
    }

    /// 滚轮或点击溢出箭头滚动导览栏后，尽量将悬停项保持在指针所在行（或可见窗口边界内）。
    pub(super) fn sync_hover_after_rail_scroll(&mut self, pointer_row: u16, scrolled_up: bool) {
        if self.entries.is_empty() {
            self.hovered_idx = None;
            return;
        }
        let cap = self.visible_capacity().max(1);
        let top = self.rail_scroll;
        let bot = top
            .saturating_add(cap.saturating_sub(1))
            .min(self.entries.len().saturating_sub(1));
        if self.has_overflow_arrows {
            let list_y = self.rail_rect.y.saturating_add(1);
            let list_end = self.rail_rect.bottom().saturating_sub(1);
            if pointer_row >= list_y && pointer_row < list_end {
                let offset = usize::from(pointer_row.saturating_sub(list_y));
                self.hovered_idx = Some(top.saturating_add(offset).min(bot));
                return;
            }
        } else if self.rail_rect.height > 0
            && pointer_row >= self.rail_rect.y
            && pointer_row < self.rail_rect.bottom()
        {
            let offset = usize::from(pointer_row.saturating_sub(self.rail_rect.y));
            self.hovered_idx = Some(top.saturating_add(offset).min(bot));
            return;
        }
        if !self.hovered_idx.is_some_and(|h| h >= top && h <= bot) {
            self.hovered_idx = Some(if scrolled_up { top } else { bot });
        }
    }

    pub(super) fn close(&mut self) -> bool {
        if !self.open {
            return false;
        }
        self.open = false;
        self.hovered_idx = None;
        self.scrub = RailScrubState::Idle;
        self.last_rail_click = None;
        self.slots.clear();
        self.rail_rect = Rect::ZERO;
        self.preview_rect = Rect::ZERO;
        self.has_overflow_arrows = false;
        true
    }

    pub(super) fn reset_transient(&mut self) {
        self.scrub = RailScrubState::Idle;
        self.last_rail_click = None;
        self.slots.clear();
        self.rail_rect = Rect::ZERO;
        self.preview_rect = Rect::ZERO;
    }

    /// 同步当前会话全部 `UserMessage` 索引与当前视口所在轮次。
    pub(super) fn sync_entries(
        &mut self,
        cache: Option<&TranscriptLineCache>,
        transcript: &TranscriptLog,
        viewport_scroll: usize,
        pane_rows: usize,
    ) {
        self.entries = collect_prompt_entries(cache, transcript);
        if self.entries.is_empty() {
            self.active_idx = None;
            self.hovered_idx = None;
            self.rail_scroll = 0;
            return;
        }
        let anchor_row = viewport_scroll.saturating_add(pane_rows / 3);
        let active = self
            .entries
            .iter()
            .rposition(|e| e.start_line <= anchor_row)
            .unwrap_or(0);
        self.active_idx = Some(active);
        if let Some(h) = self.hovered_idx
            && h >= self.entries.len()
        {
            self.hovered_idx = Some(self.entries.len().saturating_sub(1));
        }
        self.rail_scroll = self.rail_scroll.min(self.entries.len().saturating_sub(1));
    }

    pub(super) fn ensure_index_visible(&mut self, idx: usize, visible_slots: usize) {
        if visible_slots == 0 || self.entries.is_empty() {
            return;
        }
        let max_scroll = self.entries.len().saturating_sub(visible_slots);
        if idx < self.rail_scroll {
            self.rail_scroll = idx;
        } else if idx >= self.rail_scroll.saturating_add(visible_slots) {
            self.rail_scroll = idx
                .saturating_add(1)
                .saturating_sub(visible_slots)
                .min(max_scroll);
        } else {
            self.rail_scroll = self.rail_scroll.min(max_scroll);
        }
    }

    pub(super) fn visible_capacity(&self) -> usize {
        let h = usize::from(self.rail_rect.height);
        if self.has_overflow_arrows {
            h.saturating_sub(2)
        } else {
            h
        }
    }

    pub(super) fn scroll_rail(&mut self, up: bool, step: usize) -> bool {
        let cap = self.visible_capacity().max(1);
        let max_scroll = self.entries.len().saturating_sub(cap);
        let next = if up {
            self.rail_scroll.saturating_sub(step)
        } else {
            self.rail_scroll.saturating_add(step).min(max_scroll)
        };
        if next == self.rail_scroll {
            return false;
        }
        self.rail_scroll = next;
        true
    }

    pub(super) fn slot_at_row(&self, row: u16) -> Option<usize> {
        self.slots
            .iter()
            .find(|s| row >= s.y_start && row < s.y_end)
            .map(|s| s.prompt_idx)
    }

    pub(super) fn slot_at_row_clamped(&self, row: u16) -> Option<usize> {
        if let Some(idx) = self.slot_at_row(row) {
            return Some(idx);
        }
        let first = self.slots.first()?;
        let last = self.slots.last()?;
        if row < first.y_start {
            Some(first.prompt_idx)
        } else {
            Some(last.prompt_idx)
        }
    }

    /// 渲染右侧输入横条导览栏与（如有悬停/选中项时的）左侧浮动预览卡片。
    pub(super) fn render(
        &mut self,
        pane_rect: Rect,
        transcript: &TranscriptLog,
        theme: &ThemePalette,
        buf: &mut Buffer,
    ) {
        self.slots.clear();
        self.rail_rect = Rect::ZERO;
        self.preview_rect = Rect::ZERO;
        self.has_overflow_arrows = false;

        if !self.open || self.entries.is_empty() || !Self::can_fit(pane_rect) {
            return;
        }

        let pane_rows = usize::from(pane_rect.height);
        let rail_x = pane_rect
            .x
            .saturating_add(pane_rect.width.saturating_sub(RAIL_WIDTH));
        let rail_rect = Rect::new(rail_x, pane_rect.y, RAIL_WIDTH, pane_rect.height);
        self.rail_rect = rail_rect;

        clear_floating_rect(rail_rect, pane_rect, buf);

        let overflow = self.entries.len() > pane_rows;
        let (list_y, list_h) = if overflow && pane_rows >= 4 {
            self.has_overflow_arrows = true;
            (pane_rect.y.saturating_add(1), pane_rows.saturating_sub(2))
        } else {
            (pane_rect.y, pane_rows)
        };
        if list_h == 0 {
            return;
        }

        let max_scroll = self.entries.len().saturating_sub(list_h);
        self.rail_scroll = self.rail_scroll.min(max_scroll);

        if self.has_overflow_arrows {
            self.render_overflow_indicators(rail_rect, theme, buf);
        }

        let hovered_bar_y =
            self.render_visible_bars(pane_rect, rail_x, list_y, list_h, overflow, theme, buf);

        if let (Some(hovered), Some(bar_y)) = (self.hovered_idx, hovered_bar_y)
            && let Some(entry) = self.entries.get(hovered).copied()
        {
            self.preview_rect = render_prompt_preview_card(
                pane_rect,
                rail_rect,
                bar_y,
                entry,
                self.entries.len(),
                transcript,
                theme,
                buf,
            );
        }
    }

    #[expect(clippy::too_many_arguments, reason = "internal rail bar layout")]
    fn render_visible_bars(
        &mut self,
        pane_rect: Rect,
        rail_x: u16,
        list_y: u16,
        list_h: usize,
        overflow: bool,
        theme: &ThemePalette,
        buf: &mut Buffer,
    ) -> Option<u16> {
        let step = if !overflow && self.entries.len().saturating_mul(2) <= list_h {
            2usize
        } else {
            1usize
        };
        let visible_count = if overflow {
            list_h.min(self.entries.len().saturating_sub(self.rail_scroll))
        } else {
            self.entries.len().min(list_h)
        };
        let used_h = if visible_count == 0 {
            0
        } else {
            visible_count
                .saturating_mul(step)
                .saturating_sub(usize::from(step > 1))
        };
        let start_offset = if overflow {
            0
        } else {
            list_h.saturating_sub(used_h) / 2
        };

        let mut hovered_bar_y = None;
        for vis_i in 0..visible_count {
            let prompt_idx = self.rail_scroll.saturating_add(vis_i);
            let Some(entry) = self.entries.get(prompt_idx).copied() else {
                break;
            };
            let rel_y = start_offset.saturating_add(vis_i.saturating_mul(step));
            let bar_y = list_y.saturating_add(u16::try_from(rel_y).unwrap_or(0));
            let y_end = bar_y
                .saturating_add(u16::try_from(step).unwrap_or(1))
                .min(pane_rect.bottom());
            self.slots.push(PromptRailSlot {
                y_start: bar_y,
                y_end,
                bar_y,
                prompt_idx,
            });
            let is_hovered = self.hovered_idx == Some(prompt_idx);
            let is_active = self.active_idx == Some(prompt_idx);
            if is_hovered {
                hovered_bar_y = Some(bar_y);
            }
            render_rail_bar(
                rail_x,
                bar_y,
                entry.bar_len,
                is_hovered,
                is_active,
                theme,
                buf,
            );
        }
        hovered_bar_y
    }

    fn render_overflow_indicators(&self, rail_rect: Rect, theme: &ThemePalette, buf: &mut Buffer) {
        let cap = self.visible_capacity();
        let can_up = self.rail_scroll > 0;
        let can_down = self.rail_scroll.saturating_add(cap) < self.entries.len();
        let up_style = if can_up { theme.accent } else { theme.dim };
        let down_style = if can_down { theme.accent } else { theme.dim };
        let up_label = if can_up { "  ▲  " } else { "  ·  " };
        let down_label = if can_down { "  ▼  " } else { "  ·  " };
        Line::from(Span::styled(up_label, up_style))
            .render(Rect::new(rail_rect.x, rail_rect.y, rail_rect.width, 1), buf);
        let bottom_y = rail_rect
            .y
            .saturating_add(rail_rect.height.saturating_sub(1));
        Line::from(Span::styled(down_label, down_style))
            .render(Rect::new(rail_rect.x, bottom_y, rail_rect.width, 1), buf);
    }
}

pub(super) fn collect_prompt_entries(
    cache: Option<&TranscriptLineCache>,
    transcript: &TranscriptLog,
) -> Vec<PromptRailEntry> {
    let mut out = Vec::new();
    let entries = transcript.entries();
    if let Some(c) = cache {
        for item in &c.entries {
            if let Some(TranscriptEntry::UserMessage { text, .. }) = entries.get(item.entry_idx) {
                let prompt_num = out.len().saturating_add(1);
                out.push(PromptRailEntry {
                    prompt_num,
                    entry_idx: item.entry_idx,
                    start_line: item.start_line,
                    bar_len: bar_len_for_prompt(text),
                });
            }
        }
        return out;
    }
    for (entry_idx, entry) in entries.iter().enumerate() {
        if let TranscriptEntry::UserMessage { text, .. } = entry {
            let prompt_num = out.len().saturating_add(1);
            out.push(PromptRailEntry {
                prompt_num,
                entry_idx,
                start_line: 0,
                bar_len: bar_len_for_prompt(text),
            });
        }
    }
    out
}

fn bar_len_for_prompt(text: &str) -> u8 {
    let chars = text.trim().chars().count();
    if chars <= 24 {
        2
    } else if chars <= 80 {
        3
    } else {
        4
    }
}

fn render_rail_bar(
    rail_x: u16,
    y: u16,
    bar_len: u8,
    is_hovered: bool,
    is_active: bool,
    theme: &ThemePalette,
    buf: &mut Buffer,
) {
    let (label, style) = if is_hovered {
        (" ▸━━━", theme.accent.add_modifier(Modifier::BOLD))
    } else if is_active {
        ("  ━━━", theme.user_bar)
    } else {
        let s = match bar_len {
            2 => "   ──",
            3 => "  ───",
            _ => " ────",
        };
        (s, theme.dim)
    };
    Line::from(Span::styled(label, style)).render(Rect::new(rail_x, y, RAIL_WIDTH, 1), buf);
}

#[expect(clippy::too_many_arguments, reason = "floating preview card layout")]
fn render_prompt_preview_card(
    pane_rect: Rect,
    rail_rect: Rect,
    bar_y: u16,
    entry: PromptRailEntry,
    total_prompts: usize,
    transcript: &TranscriptLog,
    theme: &ThemePalette,
    buf: &mut Buffer,
) -> Rect {
    let Some(TranscriptEntry::UserMessage { text, attachments }) =
        transcript.entries().get(entry.entry_idx)
    else {
        return Rect::ZERO;
    };
    let avail_w = rail_rect.x.saturating_sub(pane_rect.x).saturating_sub(1);
    if avail_w < MIN_PREVIEW_CARD_WIDTH || pane_rect.height < 4 {
        return Rect::ZERO;
    }

    let card_w = avail_w.min(MAX_PREVIEW_CARD_WIDTH);
    let inner_w = card_w.saturating_sub(4);
    let max_body_lines = usize::from(pane_rect.height)
        .saturating_sub(3 + usize::from(!attachments.is_empty()))
        .clamp(1, MAX_PREVIEW_BODY_LINES);

    let wrapped_all = wrap_prompt_preview_lines(text, inner_w);
    let omitted = wrapped_all.len().saturating_sub(max_body_lines);
    let mut body_lines: Vec<String> = wrapped_all.into_iter().take(max_body_lines).collect();
    if omitted > 0
        && let Some(last) = body_lines.last_mut()
    {
        let suffix = format!("… (+{} more lines)", omitted.saturating_add(1));
        *last = truncate_str_to_width(&suffix, usize::from(inner_w));
    }
    if body_lines.is_empty() {
        body_lines.push("(empty prompt)".to_owned());
    }

    let attach_line = (!attachments.is_empty()).then(|| {
        let joined = attachments
            .iter()
            .map(|a| a.display_path.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        truncate_str_to_width(&format!("@ {joined}"), usize::from(inner_w))
    });

    let card_h_usize = 2usize
        .saturating_add(body_lines.len())
        .saturating_add(usize::from(attach_line.is_some()));
    let card_h = u16::try_from(card_h_usize)
        .unwrap_or(pane_rect.height)
        .min(pane_rect.height);
    let ideal_y = bar_y.saturating_sub(card_h / 2);
    let max_y = pane_rect.bottom().saturating_sub(card_h);
    let card_y = ideal_y.clamp(pane_rect.y, max_y);
    let card_x = rail_rect.x.saturating_sub(card_w).saturating_sub(1);
    let card_rect = Rect::new(card_x, card_y, card_w, card_h);

    clear_floating_rect(card_rect, pane_rect, buf);

    let border_st = theme.border_focus;
    let title = format!("#{} / {}", entry.prompt_num, total_prompts);
    render_rounded_top(card_rect, &title, border_st, theme.card_title, buf);

    let mut cur_y = card_rect.y.saturating_add(1);
    let content_bottom = card_rect.bottom().saturating_sub(1);
    for text_line in &body_lines {
        if cur_y >= content_bottom {
            break;
        }
        render_rounded_row(
            card_rect.x,
            cur_y,
            card_rect.width,
            text_line,
            border_st,
            theme.user_text,
            buf,
        );
        cur_y = cur_y.saturating_add(1);
    }
    if let Some(att) = &attach_line
        && cur_y < content_bottom
    {
        render_rounded_row(
            card_rect.x,
            cur_y,
            card_rect.width,
            att,
            border_st,
            theme.info,
            buf,
        );
    }

    render_rounded_bottom(card_rect, "Click jump · Esc", border_st, theme.dim, buf);
    card_rect
}

fn wrap_prompt_preview_lines(text: &str, inner_w: u16) -> Vec<String> {
    if inner_w == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for raw_line in text.lines() {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        for (wl, _) in
            wrap_line_with_meta(&Line::from(raw_line.to_owned()), inner_w, None, None, false)
        {
            let joined: String = wl.spans.iter().map(|s| s.content.as_ref()).collect();
            out.push(joined);
        }
    }
    out
}

fn render_rounded_top(
    rect: Rect,
    title: &str,
    border_st: ratatui::style::Style,
    title_st: ratatui::style::Style,
    buf: &mut Buffer,
) {
    let w = usize::from(rect.width);
    if w < 4 {
        return;
    }
    let max_title = w.saturating_sub(5);
    let clipped = truncate_str_to_width(title, max_title);
    let label = format!(" {clipped} ");
    let label_w = display_width(&label);
    let fill = w.saturating_sub(3).saturating_sub(label_w);
    let line = Line::from(vec![
        Span::styled("╭─", border_st),
        Span::styled(label, title_st),
        Span::styled(format!("{}╮", "─".repeat(fill)), border_st),
    ]);
    line.render(Rect::new(rect.x, rect.y, rect.width, 1), buf);
}

fn render_rounded_bottom(
    rect: Rect,
    hint: &str,
    border_st: ratatui::style::Style,
    hint_st: ratatui::style::Style,
    buf: &mut Buffer,
) {
    let w = usize::from(rect.width);
    if w < 4 {
        return;
    }
    let y = rect.bottom().saturating_sub(1);
    let max_hint = w.saturating_sub(5);
    let clipped = truncate_str_to_width(hint, max_hint);
    let label = format!(" {clipped} ");
    let label_w = display_width(&label);
    let fill = w.saturating_sub(3).saturating_sub(label_w);
    let line = Line::from(vec![
        Span::styled("╰─", border_st),
        Span::styled(label, hint_st),
        Span::styled(format!("{}╯", "─".repeat(fill)), border_st),
    ]);
    line.render(Rect::new(rect.x, y, rect.width, 1), buf);
}

fn render_rounded_row(
    x: u16,
    y: u16,
    width: u16,
    content: &str,
    border_st: ratatui::style::Style,
    text_st: ratatui::style::Style,
    buf: &mut Buffer,
) {
    let inner_w = usize::from(width.saturating_sub(4));
    let clipped = truncate_str_to_width(content, inner_w);
    let pad = inner_w.saturating_sub(display_width(&clipped));
    let line = Line::from(vec![
        Span::styled("│ ", border_st),
        Span::styled(clipped, text_st),
        Span::raw(" ".repeat(pad)),
        Span::styled(" │", border_st),
    ]);
    line.render(Rect::new(x, y, width, 1), buf);
}

/// 清空浮窗区域并修复左右紧邻边界可能被裁切的宽字符残影。
fn clear_floating_rect(rect: Rect, bounds: Rect, buf: &mut Buffer) {
    Clear.render(rect, buf);
    for y in rect.y..rect.bottom() {
        if rect.x > bounds.x {
            let left_x = rect.x.saturating_sub(1);
            if let Some(cell) = buf.cell_mut((left_x, y))
                && display_width(cell.symbol()) > 1
            {
                cell.set_symbol(" ");
            }
        }
        let right_x = rect.right();
        if right_x < bounds.right()
            && let Some(cell) = buf.cell_mut((right_x, y))
            && cell.symbol().is_empty()
        {
            cell.set_symbol(" ");
        }
    }
}
