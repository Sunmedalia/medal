//! 通用模糊选择器（模型选择、历史会话选择、快捷菜单与 `/rewind` 锚点选择）。

use medal_protocol::SessionId;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

use crate::chrome::{render_box_bottom_hints, render_box_top, render_hairline_rule};
use crate::composer::SingleLineInput;
use crate::theme::ThemePalette;
use crate::wrap::{display_width, truncate_line_to_width, truncate_str_to_width};

use super::fuzzy::{fuzzy_score, highlight_matched_str};
use super::{MAX_POPUP_ROWS, ModelOption, SessionOption};

/// 通用模糊搜索选择器状态（驱动 Model Picker / Session Picker / Rewind Picker）。
#[derive(Debug, Clone)]
pub struct PickerState<T> {
    /// 面板标题。
    pub title: String,
    /// 实时过滤输入框文本。
    pub filter: String,
    /// 过滤框光标字节偏移。
    pub(crate) filter_cursor: usize,
    /// 原始候选项。
    pub items: Vec<T>,
    /// 过滤后的 `(原索引, 命中位置)` 列表。
    pub filtered: Vec<(usize, Vec<usize>)>,
    /// 当前高亮序号（在 `filtered` 中）。
    pub selected: usize,
    /// 滚动偏移。
    pub scroll: usize,
    /// 可选过滤开关（例如 Session Picker 的“全部工作区”切换）。
    pub show_all: bool,
}

impl<T> PickerState<T> {
    /// 构造选择器状态。
    pub fn new(title: impl Into<String>, items: Vec<T>, show_all: bool) -> Self {
        let filtered = (0..items.len()).map(|i| (i, Vec::new())).collect();
        Self {
            title: title.into(),
            filter: String::new(),
            filter_cursor: 0,
            items,
            filtered,
            selected: 0,
            scroll: 0,
            show_all,
        }
    }

    /// 向上移动光标。
    pub fn select_prev(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        if self.selected == 0 {
            self.selected = self.filtered.len() - 1;
        } else {
            self.selected -= 1;
        }
        self.sync_scroll();
    }

    /// 向下移动光标。
    pub fn select_next(&mut self) {
        if self.filtered.is_empty() {
            return;
        }
        self.selected = (self.selected + 1) % self.filtered.len();
        self.sync_scroll();
    }

    /// 返回当前选中原始项。
    pub fn selected_item(&self) -> Option<&T> {
        self.filtered
            .get(self.selected)
            .and_then(|(idx, _)| self.items.get(*idx))
    }

    fn sync_scroll(&mut self) {
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + MAX_POPUP_ROWS {
            self.scroll = self.selected + 1 - MAX_POPUP_ROWS;
        }
    }

    /// 使用给定字符串提取器重算模糊过滤排序。
    pub fn refilter(&mut self, mut key_fn: impl FnMut(&T) -> Option<String>) {
        let needle = self.filter.trim();
        let mut scored: Vec<(i32, usize, Vec<usize>)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| {
                let text = key_fn(item)?;
                let (score, idxs) = fuzzy_score(&text, needle)?;
                Some((score, idx, idxs))
            })
            .collect();
        if !needle.is_empty() {
            scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        }
        self.filtered = scored
            .into_iter()
            .map(|(_, idx, idxs)| (idx, idxs))
            .collect();
        self.selected = 0;
        self.scroll = 0;
    }
}

/// 模型交互选择器状态（支持过滤、仅显示已配置密钥模型、`Ctrl+K` 配置密钥与 `F5` 同步目录）。
#[derive(Debug, Clone)]
pub struct ModelPickerState {
    /// 通用模糊选择器内部状态。
    pub picker: PickerState<ModelOption>,
    /// 是否仅展示已具备可用凭据的模型（`Tab` 切换）。
    pub ready_only: bool,
    /// 保存网关后仅展示本次探测返回的模型，保留同名模型的提供商身份。
    pub discovered: Option<(String, std::collections::BTreeSet<String>)>,
}

impl ModelPickerState {
    /// 构造模型选择器状态（默认仅展示已完成登录或已配置可用凭据的模型）。
    pub fn new(models: Vec<ModelOption>) -> Self {
        let mut st = Self {
            picker: PickerState::new("Switch Model", models, false),
            ready_only: true,
            discovered: None,
        };
        st.refilter();
        st
    }

    /// 是否存在任意已完成登录或可用凭据配置的模型。
    pub fn has_any_ready(&self) -> bool {
        self.picker.items.iter().any(|m| m.auth_ready)
    }

    /// 高亮当前正在使用的 `(provider_id, model_id)`。
    pub fn select_active(&mut self, provider_id: &str, model_id: &str) {
        if let Some(pos) = self.picker.filtered.iter().position(|(index, _)| {
            let m = &self.picker.items[*index];
            m.provider_id == provider_id && m.model_id == model_id
        }) {
            self.picker.selected = pos;
            self.picker.sync_scroll();
        }
    }

    /// 后台刷新元数据时保留选中项，避免用户按 Enter 时切到另一模型。
    pub(crate) fn refresh_models(&mut self, models: Vec<ModelOption>) {
        let current = self.picker.selected_item().cloned();
        self.picker.items = models;
        self.refilter();
        if let Some(selected) = current
            && let Some(pos) = self.picker.filtered.iter().position(|(index, _)| {
                let m = &self.picker.items[*index];
                m.provider_id == selected.provider_id && m.model_id == selected.model_id
            })
        {
            self.picker.selected = pos;
            self.picker.sync_scroll();
        }
    }

    /// 根据过滤词与 `ready_only` 开关重新过滤候选模型。
    pub fn refilter(&mut self) {
        let ready_only = self.ready_only;
        self.picker.refilter(|m| {
            if let Some((provider, ids)) = &self.discovered
                && (m.provider_id != *provider || !ids.contains(&m.model_id))
            {
                return None;
            }
            if ready_only && !m.auth_ready {
                return None;
            }
            Some(format!("{} {}", m.provider_id, m.model_id))
        });
    }
}

/// 会话恢复与管理选择器状态（支持工作区范围切换、内联重命名、导出与二次确认删除）。
#[derive(Debug, Clone)]
pub struct SessionPickerState {
    /// 通用模糊选择器内部状态。
    pub picker: PickerState<SessionOption>,
    /// 当前会话绑定的工作区根目录。
    pub workspace_path: String,
    /// 内联重命名草稿 `(session_id, draft_title)`。
    pub renaming: Option<(SessionId, String)>,
    /// 内联重命名光标字节偏移。
    pub(crate) renaming_cursor: usize,
    /// 等待删除二次确认的目标会话 ID。
    pub confirm_delete: Option<SessionId>,
    /// 底部提示消息。
    pub status_msg: Option<(String, bool)>,
}

impl SessionPickerState {
    /// 构造会话选择器并默认过滤当前工作区会话。
    pub fn new(sessions: Vec<SessionOption>, workspace_path: String) -> Self {
        let mut st = Self {
            picker: PickerState::new("Resume & Manage Sessions", sessions, false),
            workspace_path,
            renaming: None,
            renaming_cursor: 0,
            confirm_delete: None,
            status_msg: None,
        };
        st.refilter();
        st
    }

    /// 按过滤词与工作区作用域开关重新过滤会话列表。
    pub fn refilter(&mut self) {
        let show_all = self.picker.show_all;
        let ws = self.workspace_path.as_str();
        self.picker.refilter(|s| {
            if !show_all && s.workspace_root.as_deref().is_some_and(|w| w != ws) {
                None
            } else {
                Some(format!(
                    "{} {} {}",
                    s.id,
                    s.model,
                    s.title.as_deref().unwrap_or("")
                ))
            }
        });
    }
}

/// `/mode` 或 `/effort` 无参触发的轻量快速单选浮窗（支持 Turn 运行中直达展示）。
#[derive(Debug, Clone)]
pub struct QuickSelectItem {
    /// 提交给斜杠命令的参数值。
    pub value: String,
    /// 显示名。
    pub label: String,
    /// 右侧说明。
    pub description: String,
    /// 当前是否处于激活态。
    pub is_active: bool,
    /// 是否被当前安全策略锁定。
    pub locked: bool,
}

/// 通用单选快速面板状态。
#[derive(Debug, Clone)]
pub struct QuickSelectOverlayState {
    /// 面板标题。
    pub title: String,
    /// 选中后派发的命令名（如 `"mode"` / `"effort"`）。
    pub command_name: String,
    /// 候选项列表。
    pub items: Vec<QuickSelectItem>,
    /// 当前高亮下标。
    pub selected: usize,
    /// 列表滚动偏移。
    pub scroll: usize,
}

impl QuickSelectOverlayState {
    /// 创建快速选择器，默认高亮当前激活项。
    pub fn new(
        title: impl Into<String>,
        command_name: impl Into<String>,
        items: Vec<QuickSelectItem>,
    ) -> Self {
        let selected = items.iter().position(|it| it.is_active).unwrap_or(0);
        Self {
            title: title.into(),
            command_name: command_name.into(),
            items,
            selected,
            scroll: 0,
        }
    }

    /// 处理鼠标滚轮上下滚动选中项。
    pub fn handle_mouse_scroll(&mut self, up: bool) -> bool {
        if self.items.is_empty() {
            return false;
        }
        if up {
            self.selected = self.selected.checked_sub(1).unwrap_or(self.items.len() - 1);
        } else {
            self.selected = (self.selected + 1) % self.items.len();
        }
        true
    }

    /// 渲染快速选择器浮窗。
    pub fn render(&self, area: Rect, buf: &mut Buffer, theme: &ThemePalette) -> Option<(u16, u16)> {
        if area.width < 18 || area.height < 4 {
            return None;
        }
        render_box_top(area, buf, &self.title, None, theme.rule, theme.brand);
        let inner_w = usize::from(area.width).saturating_sub(4);
        let visible = usize::from(area.height.saturating_sub(2));
        let mut eff_scroll = self.scroll;
        if visible > 0 {
            if self.selected < eff_scroll {
                eff_scroll = self.selected;
            } else if self.selected >= eff_scroll + visible {
                eff_scroll = self.selected + 1 - visible;
            }
        }
        for row in 0..visible {
            let idx = eff_scroll + row;
            let y = area
                .y
                .saturating_add(1)
                .saturating_add(u16::try_from(row).unwrap_or(0));
            let Some(item) = self.items.get(idx) else {
                Line::from(vec![
                    Span::styled("  ", theme.border_focus),
                    Span::raw(" ".repeat(inner_w)),
                    Span::styled("  ", theme.border_focus),
                ])
                .render(Rect::new(area.x, y, area.width, 1), buf);
                continue;
            };
            let is_sel = idx == self.selected;
            let row_rect = Rect::new(area.x, y, area.width, 1);
            if self.command_name == "effort" {
                render_effort_quick_select_row(item, is_sel, inner_w, row_rect, buf, theme);
                continue;
            }
            let row_st = if is_sel {
                theme.selection
            } else {
                theme.normal
            };
            let sel_mark = if is_sel { "▸ " } else { "  " };
            let sel_st = if is_sel {
                theme.selection_marker
            } else {
                theme.dim
            };
            let mark = if item.is_active { "✓ " } else { "  " };
            let mark_st = if item.is_active && !is_sel {
                theme.success
            } else {
                row_st
            };
            let left_label =
                truncate_str_to_width(&item.label, (inner_w / 2).max(12).saturating_sub(4));
            let left_w = 4 + display_width(&left_label);
            let desc = truncate_str_to_width(&item.description, inner_w.saturating_sub(left_w + 2));
            let pad = inner_w
                .saturating_sub(left_w)
                .saturating_sub(display_width(&desc));
            let desc_st = if is_sel {
                theme.selection
            } else if item.locked {
                theme.warn
            } else {
                theme.dim
            };
            Line::from(vec![
                Span::raw("  "),
                Span::styled(sel_mark, sel_st),
                Span::styled(mark, mark_st),
                Span::styled(left_label, row_st),
                Span::styled(" ".repeat(pad), row_st),
                Span::styled(desc, desc_st),
                Span::raw("  "),
            ])
            .render(row_rect, buf);
        }
        render_box_bottom_hints(
            area,
            buf,
            &[("↑/↓", "move"), ("Enter", "apply"), ("Esc", "close")],
            theme.rule,
            theme,
        );
        None
    }
}

fn render_effort_quick_select_row(
    item: &QuickSelectItem,
    is_sel: bool,
    inner_w: usize,
    row_rect: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let level = crate::status_bar::effort_level_from_str(&item.value);
    let (_icon, meter_style, label_style) = theme.effort_badge(level);
    let row_st = if is_sel {
        theme.selection
    } else {
        theme.normal
    };
    let mark = if item.is_active { "✓ " } else { "  " };
    let mark_st = if item.is_active && !is_sel {
        theme.success
    } else {
        row_st
    };
    let m_st = if is_sel { theme.selection } else { meter_style };
    let track_st = if is_sel {
        theme.selection
    } else {
        theme.gauge_track
    };
    let lbl_st = if is_sel { theme.selection } else { label_style };

    let sel_mark = if is_sel { "▸ " } else { "  " };
    let sel_st = if is_sel {
        theme.selection_marker
    } else {
        theme.dim
    };
    let mut left_spans = vec![Span::styled(sel_mark, sel_st), Span::styled(mark, mark_st)];
    if level > 0 {
        left_spans.push(Span::styled("●".repeat(level), m_st));
    }
    if level < 5 {
        left_spans.push(Span::styled("○".repeat(5 - level), track_st));
    }
    left_spans.push(Span::styled(format!(" {}", item.label), lbl_st));

    let left_budget = (inner_w / 2).max(12);
    let left_line = truncate_line_to_width(
        &Line::from(left_spans),
        u16::try_from(left_budget).unwrap_or(u16::MAX),
    );
    let left_w: usize = left_line
        .spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum();
    let desc = truncate_str_to_width(&item.description, inner_w.saturating_sub(left_w + 2));
    let pad = inner_w
        .saturating_sub(left_w)
        .saturating_sub(display_width(&desc));
    let desc_st = if is_sel {
        theme.selection
    } else if item.locked {
        theme.warn
    } else {
        theme.dim
    };

    let mut spans = vec![Span::styled("  ", theme.border_focus)];
    spans.extend(left_line.spans);
    if pad > 0 {
        spans.push(Span::styled(" ".repeat(pad), row_st));
    }
    spans.push(Span::styled(desc, desc_st));
    spans.push(Span::styled("  ", theme.border_focus));
    Line::from(spans).render(row_rect, buf);
}

pub(super) fn picker_height(row_count: usize, max_height: u16) -> u16 {
    let rows = u16::try_from(row_count.clamp(1, MAX_POPUP_ROWS)).unwrap_or(8);
    // 顶部边框 + 过滤栏 + 行列表 + 底部提示边框
    rows.saturating_add(3).min(max_height.max(4))
}

/// 渲染通用模糊选择器浮窗并给出滤框硬件光标坐标。
pub fn render_picker_box<T>(
    picker: &PickerState<T>,
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    format_row: impl FnMut(&T) -> (String, String, bool),
    footer_hint: &str,
) -> Option<(u16, u16)> {
    render_picker_box_with_empty(
        picker,
        area,
        buf,
        theme,
        format_row,
        footer_hint,
        "(no matching items)",
    )
}

/// 同 [`render_picker_box`]，允许自定义空状态引导文本。
pub fn render_picker_box_with_empty<T>(
    picker: &PickerState<T>,
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    mut format_row: impl FnMut(&T) -> (String, String, bool),
    footer_hint: &str,
    empty_message: &str,
) -> Option<(u16, u16)> {
    if area.width < 16 || area.height < 4 {
        return None;
    }
    let box_w = usize::from(area.width);
    let inner_w = box_w.saturating_sub(4);
    let cursor = render_picker_chrome(picker, area, buf, theme, box_w, inner_w, footer_hint);

    let visible_rows = usize::from(area.height.saturating_sub(3));
    let mut effective_scroll = picker.scroll;
    if visible_rows > 0 {
        if picker.selected < effective_scroll {
            effective_scroll = picker.selected;
        } else if picker.selected >= effective_scroll + visible_rows {
            effective_scroll = picker.selected + 1 - visible_rows;
        }
    }

    if picker.filtered.is_empty() {
        let msg = truncate_str_to_width(empty_message, inner_w);
        let pad = inner_w.saturating_sub(display_width(&msg));
        Line::from(vec![
            Span::styled("  ", theme.border_focus),
            Span::styled(msg, theme.dim),
            Span::raw(" ".repeat(pad)),
            Span::styled("  ", theme.border_focus),
        ])
        .render(
            Rect::new(area.x, area.y.saturating_add(2), area.width, 1),
            buf,
        );
    }

    let needle = picker.filter.trim();
    for row in 0..visible_rows {
        let y = area
            .y
            .saturating_add(2)
            .saturating_add(u16::try_from(row).unwrap_or(0));
        let Some((orig_idx, _)) = picker.filtered.get(effective_scroll + row) else {
            if !(picker.filtered.is_empty() && row == 0) {
                Line::from(vec![
                    Span::styled("  ", theme.border_focus),
                    Span::raw(" ".repeat(inner_w)),
                    Span::styled("  ", theme.border_focus),
                ])
                .render(Rect::new(area.x, y, area.width, 1), buf);
            }
            continue;
        };
        let (left_label, right_meta, is_active) = format_row(&picker.items[*orig_idx]);
        let label_idxs = if needle.is_empty() {
            Vec::new()
        } else {
            fuzzy_score(&left_label, needle).map_or_else(Vec::new, |(_, pos)| pos)
        };
        render_picker_item_row(
            Rect::new(area.x, y, area.width, 1),
            buf,
            theme,
            inner_w,
            effective_scroll + row == picker.selected,
            &left_label,
            &right_meta,
            is_active,
            &label_idxs,
        );
    }

    Some(cursor)
}

fn render_picker_chrome<T>(
    picker: &PickerState<T>,
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    _box_w: usize,
    inner_w: usize,
    footer_hint: &str,
) -> (u16, u16) {
    let count_badge = format!("{}", picker.filtered.len());
    render_box_top(
        area,
        buf,
        &picker.title,
        Some((&count_badge, theme.dim)),
        theme.rule,
        theme.brand,
    );

    let filter_y = area.y.saturating_add(1);
    let filter_prefix = "❯ ";
    let prefix_w = display_width(filter_prefix);
    let filter_budget = inner_w.saturating_sub(prefix_w);
    let filter_text = truncate_str_to_width(&picker.filter, filter_budget);
    let (display_span, used_w) = if picker.filter.is_empty() {
        let ph = truncate_str_to_width("Type to filter…", filter_budget);
        let w = display_width(&ph);
        (Span::styled(ph, theme.dim), w)
    } else {
        let w = display_width(&filter_text);
        (Span::styled(filter_text.clone(), theme.normal), w)
    };
    let f_pad = filter_budget.saturating_sub(used_w);
    Line::from(vec![
        Span::raw("  "),
        Span::styled(filter_prefix, theme.input_focus),
        display_span,
        Span::raw(" ".repeat(f_pad)),
        Span::raw("  "),
    ])
    .render(Rect::new(area.x, filter_y, area.width, 1), buf);

    let bottom_y = area.y.saturating_add(area.height.saturating_sub(1));
    let trimmed_hint = footer_hint.trim();
    render_hairline_rule(
        Rect::new(area.x, bottom_y, area.width, 1),
        buf,
        theme.rule,
        (!trimmed_hint.is_empty()).then_some((trimmed_hint, theme.dim)),
        None,
    );

    let cursor_col = SingleLineInput::cursor_col(&picker.filter, picker.filter_cursor)
        .min(display_width(&filter_text));
    let cx = area
        .x
        .saturating_add(2 + u16::try_from(prefix_w).unwrap_or(0))
        .saturating_add(u16::try_from(cursor_col).unwrap_or(0));
    (cx, filter_y)
}

#[expect(clippy::too_many_arguments, reason = "internal picker row helper")]
fn render_picker_item_row(
    row_rect: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    inner_w: usize,
    is_sel: bool,
    left_label: &str,
    right_meta: &str,
    is_active: bool,
    idxs: &[usize],
) {
    let sel_mark = if is_sel { "▸ " } else { "  " };
    let sel_st = if is_sel {
        theme.selection_marker
    } else {
        theme.dim
    };
    let marker = if is_active { "✓ " } else { "  " };
    let base_style = if is_sel {
        theme.selection
    } else {
        theme.normal
    };
    let hl_style = if is_sel {
        theme.selection
    } else {
        theme.match_highlight
    };
    let meta_style = if is_sel { theme.selection } else { theme.dim };

    let meta_w = display_width(right_meta);
    let reserved_right = if meta_w > 0 {
        meta_w.min(inner_w / 2).saturating_add(2)
    } else {
        0
    };
    let left_budget = inner_w
        .saturating_sub(reserved_right)
        .max((inner_w * 58 / 100).max(18))
        .min(inner_w);
    let mut spans = vec![
        Span::raw("  "),
        Span::styled(sel_mark, sel_st),
        Span::styled(
            marker,
            if is_active && !is_sel {
                theme.success
            } else {
                base_style
            },
        ),
    ];
    let mut left_spans = highlight_matched_str(
        left_label,
        idxs,
        base_style,
        hl_style,
        left_budget.saturating_sub(4),
    );
    let left_w: usize = 4 + left_spans
        .iter()
        .map(|s| display_width(s.content.as_ref()))
        .sum::<usize>();
    spans.append(&mut left_spans);

    let right_budget = inner_w.saturating_sub(left_w).saturating_sub(2);
    if right_budget > 4 && !right_meta.is_empty() {
        spans.push(Span::styled("  ", base_style));
        let meta = truncate_str_to_width(right_meta, right_budget);
        let used = left_w + 2 + display_width(&meta);
        spans.push(Span::styled(meta, meta_style));
        let pad = inner_w.saturating_sub(used);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), base_style));
        }
    } else {
        let pad = inner_w.saturating_sub(left_w);
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), base_style));
        }
    }
    spans.push(Span::raw("  "));
    Line::from(spans).render(row_rect, buf);
}
