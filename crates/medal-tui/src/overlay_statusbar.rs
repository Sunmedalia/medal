//! 交互式底部状态栏自定义面板 (`/statusbar` / `/statusline` / `/footer`)。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Span;

use crate::chrome::{
    render_box_blank_row, render_box_bottom_hints, render_box_row, render_box_top,
};
use crate::state::TuiAction;
use crate::status_bar::{
    ContextChartStyle, EffortChartStyle, StatusBarConfig, StatusBarLayout, StatusBarPreset,
    StatusBarView, StatusItemKind, TokenChartStyle, render_status_bar_preview,
};
use crate::theme::ThemePalette;
use crate::wrap::{display_width, truncate_str_to_width};

const MAX_STATUSBAR_ROWS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SbRowKind {
    Section(&'static str),
    Preset,
    Layout,
    ContextChart,
    ContextBarWidth,
    ContextShowTokens,
    EffortChart,
    TokensChart,
    Enabled,
    Module(StatusItemKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotPos {
    Row1Left,
    Row1Right,
    Row2Left,
    Row2Right,
}

impl SlotPos {
    const fn badge(self) -> &'static str {
        match self {
            Self::Row1Left => "R1-A",
            Self::Row1Right => "R1-B",
            Self::Row2Left => "R2-A",
            Self::Row2Right => "R2-B",
        }
    }
}

fn sanitize_statusbar_config(config: &mut StatusBarConfig) {
    let mut seen = Vec::new();
    for slot in [
        &mut config.left,
        &mut config.right,
        &mut config.second_left,
        &mut config.second_right,
    ] {
        slot.retain(|&k| {
            if k == StatusItemKind::Help || seen.contains(&k) {
                false
            } else {
                seen.push(k);
                true
            }
        });
    }
}

/// `/statusbar` 交互式配置器状态机（含顶部实时图形预览与模块自定义）。
#[derive(Debug, Clone)]
pub struct StatusBarOverlayState {
    /// 正在编辑的状态栏配置。
    pub config: StatusBarConfig,
    /// 当前选中行下标。
    pub selected: usize,
    /// 列表滚动偏移。
    pub scroll: usize,
    /// 操作回执 `(文本, 是否错误)`。
    pub status_msg: Option<(String, bool)>,
}

impl StatusBarOverlayState {
    /// 基于当前配置构造状态栏自定义浮窗。
    pub fn new(mut config: StatusBarConfig) -> Self {
        sanitize_statusbar_config(&mut config);
        Self {
            config,
            selected: 1,
            scroll: 0,
            status_msg: None,
        }
    }

    /// 持久化完成或失败后同步配置与反馈状态。
    pub fn update_saved(
        &mut self,
        mut config: StatusBarConfig,
        status_msg: Option<(String, bool)>,
    ) {
        sanitize_statusbar_config(&mut config);
        self.config = config;
        if let Some(msg) = status_msg {
            self.status_msg = Some(msg);
        }
    }

    fn rows() -> Vec<SbRowKind> {
        let mut out = vec![
            SbRowKind::Section("Layout & Graphical Charts"),
            SbRowKind::Preset,
            SbRowKind::Layout,
            SbRowKind::ContextChart,
            SbRowKind::ContextBarWidth,
            SbRowKind::ContextShowTokens,
            SbRowKind::EffortChart,
            SbRowKind::TokensChart,
            SbRowKind::Enabled,
            SbRowKind::Section("Visible Modules & Order (Space toggle · Tab row · [/] order)"),
        ];
        for kind in StatusItemKind::ALL {
            out.push(SbRowKind::Module(kind));
        }
        out
    }

    /// 浮窗所需显示高度（顶栏 + 1/2 行实时预览 + 列表 + 反馈 + 底栏）。
    pub fn desired_height(&self, max_height: u16) -> u16 {
        let preview_h = match self.config.layout {
            StatusBarLayout::SingleLine => 1u16,
            StatusBarLayout::TwoLine => 2u16,
        };
        let list_h = u16::try_from(Self::rows().len().min(MAX_STATUSBAR_ROWS)).unwrap_or(10);
        // 顶边框 + 预览分割线 + 预览行 + 列表 + 状态行 + 底边框
        preview_h.saturating_add(list_h + 4).min(max_height.max(8))
    }

    /// 处理鼠标滚轮滚动以移动设置项焦点。
    pub fn handle_mouse_scroll(&mut self, up: bool) -> bool {
        let rows = Self::rows();
        self.move_selection(&rows, !up);
        true
    }

    /// 处理按键事件；返回 `(keep_open, actions)`。
    pub fn handle_key(&mut self, key: KeyEvent) -> (bool, Vec<TuiAction>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let no_mod = !ctrl && !alt;
        let rows = Self::rows();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if key.code == KeyCode::Esc || no_mod => {
                return (false, Vec::new());
            }
            KeyCode::Up | KeyCode::Char('k') if key.code == KeyCode::Up || no_mod => {
                self.move_selection(&rows, false);
            }
            KeyCode::Down | KeyCode::Char('j') if key.code == KeyCode::Down || no_mod => {
                self.move_selection(&rows, true);
            }
            KeyCode::Left if no_mod => return self.mutate_selected(&rows, false),
            KeyCode::Right | KeyCode::Enter | KeyCode::Char(' ') if no_mod => {
                return self.mutate_selected(&rows, true);
            }
            KeyCode::Tab if no_mod => return self.cycle_module_slot(&rows),
            KeyCode::Char('[') if no_mod => return self.reorder_module(&rows, false),
            KeyCode::Char(']') if no_mod => return self.reorder_module(&rows, true),
            KeyCode::Char('p') if no_mod => return self.cycle_preset(true),
            KeyCode::Char('R') if no_mod => {
                self.config = StatusBarConfig::default();
                self.status_msg = Some(("Resetting to Balanced defaults…".to_owned(), false));
                return (
                    true,
                    vec![TuiAction::SaveStatusBarConfig(Box::new(
                        self.config.clone(),
                    ))],
                );
            }
            _ => {}
        }
        (true, Vec::new())
    }

    fn move_selection(&mut self, rows: &[SbRowKind], forward: bool) {
        if rows.is_empty() {
            return;
        }
        let mut idx = self.selected.min(rows.len() - 1);
        for _ in 0..rows.len() {
            idx = if forward {
                (idx + 1) % rows.len()
            } else {
                idx.checked_sub(1).unwrap_or(rows.len() - 1)
            };
            if !matches!(rows[idx], SbRowKind::Section(_)) {
                self.selected = idx;
                if self.selected <= 1 {
                    self.scroll = 0;
                } else if self.selected < self.scroll {
                    self.scroll = self.selected;
                } else if self.selected >= self.scroll + MAX_STATUSBAR_ROWS {
                    self.scroll = self.selected + 1 - MAX_STATUSBAR_ROWS;
                }
                return;
            }
        }
    }

    fn mutate_selected(&mut self, rows: &[SbRowKind], forward: bool) -> (bool, Vec<TuiAction>) {
        let Some(&kind) = rows.get(self.selected) else {
            return (true, Vec::new());
        };
        match kind {
            SbRowKind::Section(_) => return (true, Vec::new()),
            SbRowKind::Preset => return self.cycle_preset(forward),
            SbRowKind::Layout => {
                sanitize_statusbar_config(&mut self.config);
                self.config.layout = match self.config.layout {
                    StatusBarLayout::SingleLine => StatusBarLayout::TwoLine,
                    StatusBarLayout::TwoLine => StatusBarLayout::SingleLine,
                };
            }
            SbRowKind::ContextChart => {
                let styles = [
                    ContextChartStyle::Bar,
                    ContextChartStyle::Ring,
                    ContextChartStyle::Dots,
                    ContextChartStyle::Gauge,
                    ContextChartStyle::Text,
                ];
                let cur = styles
                    .iter()
                    .position(|s| *s == self.config.context_style)
                    .unwrap_or(0);
                let next = next_idx(cur, styles.len(), forward);
                self.config.context_style = styles[next];
            }
            SbRowKind::ContextBarWidth => {
                let w = self.config.context_bar_width.clamp(4, 16);
                self.config.context_bar_width = if forward {
                    if w >= 16 { 4 } else { (w + 2).min(16) }
                } else if w <= 4 {
                    16
                } else {
                    w.saturating_sub(2).max(4)
                };
            }
            SbRowKind::ContextShowTokens => {
                self.config.context_show_tokens = !self.config.context_show_tokens;
            }
            SbRowKind::EffortChart => {
                let styles = [
                    EffortChartStyle::Dots,
                    EffortChartStyle::Bars,
                    EffortChartStyle::Text,
                ];
                let cur = styles
                    .iter()
                    .position(|s| *s == self.config.effort_style)
                    .unwrap_or(0);
                self.config.effort_style = styles[next_idx(cur, styles.len(), forward)];
            }
            SbRowKind::TokensChart => {
                let styles = [
                    TokenChartStyle::Bar,
                    TokenChartStyle::Compact,
                    TokenChartStyle::Total,
                    TokenChartStyle::Detailed,
                ];
                let cur = styles
                    .iter()
                    .position(|s| *s == self.config.tokens_style)
                    .unwrap_or(0);
                self.config.tokens_style = styles[next_idx(cur, styles.len(), forward)];
            }
            SbRowKind::Enabled => {
                self.config.enabled = !self.config.enabled;
            }
            SbRowKind::Module(item) => {
                if self.find_visible_item_slot(item).is_some() {
                    self.remove_item_from_all_slots(item);
                } else {
                    self.remove_item_from_all_slots(item);
                    self.push_item_to_default_slot(item);
                }
            }
        }
        self.status_msg = Some(("Saving status bar…".to_owned(), false));
        (
            true,
            vec![TuiAction::SaveStatusBarConfig(Box::new(
                self.config.clone(),
            ))],
        )
    }

    fn cycle_preset(&mut self, forward: bool) -> (bool, Vec<TuiAction>) {
        let presets = [
            StatusBarPreset::Balanced,
            StatusBarPreset::Rich,
            StatusBarPreset::Minimal,
            StatusBarPreset::Compact,
        ];
        let cur = self
            .config
            .matching_preset()
            .and_then(|p| presets.iter().position(|x| *x == p))
            .unwrap_or(presets.len() - 1);
        let next = presets[next_idx(cur, presets.len(), forward)];
        self.config = StatusBarConfig::from_preset(next);
        self.status_msg = Some((format!("Applying preset: {}…", next.label()), false));
        (
            true,
            vec![TuiAction::SaveStatusBarConfig(Box::new(
                self.config.clone(),
            ))],
        )
    }

    fn cycle_module_slot(&mut self, rows: &[SbRowKind]) -> (bool, Vec<TuiAction>) {
        let Some(&SbRowKind::Module(item)) = rows.get(self.selected) else {
            return (true, Vec::new());
        };
        sanitize_statusbar_config(&mut self.config);
        let cur = self.find_visible_item_slot(item);
        let next_slot = match (self.config.layout, cur) {
            (_, Some(SlotPos::Row1Left)) => SlotPos::Row1Right,
            (StatusBarLayout::TwoLine, Some(SlotPos::Row1Right)) => SlotPos::Row2Left,
            (StatusBarLayout::TwoLine, Some(SlotPos::Row2Left)) => SlotPos::Row2Right,
            _ => SlotPos::Row1Left,
        };
        self.remove_item_from_all_slots(item);
        self.slot_mut(next_slot).push(item);
        self.status_msg = Some((
            format!("Moved {} -> {}", item.label(), next_slot.badge()),
            false,
        ));
        (
            true,
            vec![TuiAction::SaveStatusBarConfig(Box::new(
                self.config.clone(),
            ))],
        )
    }

    fn reorder_module(&mut self, rows: &[SbRowKind], forward: bool) -> (bool, Vec<TuiAction>) {
        let Some(&SbRowKind::Module(item)) = rows.get(self.selected) else {
            return (true, Vec::new());
        };
        let Some(slot) = self.find_visible_item_slot(item) else {
            return (true, Vec::new());
        };
        let vec = self.slot_mut(slot);
        let Some(pos) = vec.iter().position(|x| *x == item) else {
            return (true, Vec::new());
        };
        if forward && pos + 1 < vec.len() {
            vec.swap(pos, pos + 1);
        } else if !forward && pos > 0 {
            vec.swap(pos, pos - 1);
        } else {
            return (true, Vec::new());
        }
        self.status_msg = Some((
            format!("Reordered {} in {}", item.label(), slot.badge()),
            false,
        ));
        (
            true,
            vec![TuiAction::SaveStatusBarConfig(Box::new(
                self.config.clone(),
            ))],
        )
    }

    fn find_visible_item_slot(&self, item: StatusItemKind) -> Option<SlotPos> {
        if self.config.left.contains(&item) {
            Some(SlotPos::Row1Left)
        } else if self.config.right.contains(&item) {
            Some(SlotPos::Row1Right)
        } else if self.config.layout == StatusBarLayout::TwoLine {
            if self.config.second_left.contains(&item) {
                Some(SlotPos::Row2Left)
            } else if self.config.second_right.contains(&item) {
                Some(SlotPos::Row2Right)
            } else {
                None
            }
        } else {
            None
        }
    }

    fn find_item_slot(&self, item: StatusItemKind) -> Option<SlotPos> {
        if self.config.left.contains(&item) {
            Some(SlotPos::Row1Left)
        } else if self.config.right.contains(&item) {
            Some(SlotPos::Row1Right)
        } else if self.config.second_left.contains(&item) {
            Some(SlotPos::Row2Left)
        } else if self.config.second_right.contains(&item) {
            Some(SlotPos::Row2Right)
        } else {
            None
        }
    }

    fn remove_item_from_all_slots(&mut self, item: StatusItemKind) {
        self.config.left.retain(|x| *x != item);
        self.config.right.retain(|x| *x != item);
        self.config.second_left.retain(|x| *x != item);
        self.config.second_right.retain(|x| *x != item);
    }

    fn push_item_to_default_slot(&mut self, item: StatusItemKind) {
        let target = match item {
            StatusItemKind::Model
            | StatusItemKind::Effort
            | StatusItemKind::Context
            | StatusItemKind::Tokens
            | StatusItemKind::Cost => SlotPos::Row1Right,
            StatusItemKind::Workspace | StatusItemKind::Git | StatusItemKind::Session
                if self.config.layout == StatusBarLayout::TwoLine =>
            {
                SlotPos::Row2Left
            }
            StatusItemKind::ScreenMode if self.config.layout == StatusBarLayout::TwoLine => {
                SlotPos::Row2Right
            }
            _ => SlotPos::Row1Left,
        };
        self.slot_mut(target).push(item);
    }

    fn slot_mut(&mut self, slot: SlotPos) -> &mut Vec<StatusItemKind> {
        match slot {
            SlotPos::Row1Left => &mut self.config.left,
            SlotPos::Row1Right => &mut self.config.right,
            SlotPos::Row2Left => &mut self.config.second_left,
            SlotPos::Row2Right => &mut self.config.second_right,
        }
    }

    /// 渲染 `/statusbar` 定制面板及顶部实时图形预览。
    pub fn render(
        &self,
        live_view: &StatusBarView<'_>,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> Option<(u16, u16)> {
        if area.width < 22 || area.height < 8 {
            return None;
        }
        render_box_top(
            area,
            buf,
            "Customize Status Bar",
            Some(("Preview & Layout", theme.dim)),
            theme.rule,
            theme.brand,
        );

        let preview_h = match self.config.layout {
            StatusBarLayout::SingleLine => 1u16,
            StatusBarLayout::TwoLine => 2u16,
        };
        let preview_rect = Rect::new(
            area.x.saturating_add(1),
            area.y.saturating_add(1),
            area.width.saturating_sub(2),
            preview_h,
        );
        render_status_bar_preview(&self.config, live_view, preview_rect, buf, theme);

        let div_y = area.y.saturating_add(1 + preview_h);
        let rows = Self::rows();
        let inner_w = usize::from(area.width).saturating_sub(4);
        render_box_row(
            Rect::new(area.x, div_y, area.width, 1),
            buf,
            theme.border_focus,
            vec![Span::styled("─".repeat(inner_w), theme.divider)],
        );

        let list_start_y = div_y.saturating_add(1);
        let footer_y = area.y.saturating_add(area.height.saturating_sub(2));
        let visible_rows = usize::from(footer_y.saturating_sub(list_start_y));
        let mut eff_scroll = self.scroll;
        if visible_rows > 0 {
            if self.selected < eff_scroll {
                eff_scroll = self.selected;
            } else if self.selected >= eff_scroll + visible_rows {
                eff_scroll = self.selected + 1 - visible_rows;
            }
        }

        for row in 0..visible_rows {
            let idx = eff_scroll + row;
            let y = list_start_y.saturating_add(u16::try_from(row).unwrap_or(0));
            let row_rect = Rect::new(area.x, y, area.width, 1);
            self.render_row(rows.get(idx).copied(), idx, row_rect, inner_w, buf, theme);
        }

        let (status_txt, status_style) = match &self.status_msg {
            Some((msg, true)) => (msg.as_str(), theme.error),
            Some((msg, false)) => (msg.as_str(), theme.dim),
            None => (
                "Saved automatically to [tui.status_bar] in config.toml",
                theme.dim,
            ),
        };
        render_box_row(
            Rect::new(area.x, footer_y, area.width, 1),
            buf,
            theme.border_focus,
            vec![Span::styled(
                truncate_str_to_width(status_txt, inner_w),
                status_style,
            )],
        );

        render_box_bottom_hints(
            area,
            buf,
            &[
                ("Space/←/→", "toggle/style"),
                ("Tab", "group"),
                ("[/]", "order"),
                ("p", "preset"),
                ("R", "reset"),
                ("Esc", "close"),
            ],
            theme.rule,
            theme,
        );
        None
    }

    fn render_row(
        &self,
        maybe_kind: Option<SbRowKind>,
        idx: usize,
        row_rect: Rect,
        inner_w: usize,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) {
        let Some(kind) = maybe_kind else {
            render_box_blank_row(row_rect, buf, theme.border_focus);
            return;
        };
        if let SbRowKind::Section(title) = kind {
            render_box_row(
                row_rect,
                buf,
                theme.border_focus,
                vec![Span::styled(format!("── {title} "), theme.card_title)],
            );
            return;
        }

        let is_sel = idx == self.selected;
        let row_style = if is_sel {
            theme.selection
        } else {
            theme.normal
        };
        let (label, value, active) = self.row_label_and_value(kind);
        let val_style = if is_sel {
            theme.selection
        } else if active {
            theme.accent
        } else {
            theme.dim
        };

        let left_budget = (inner_w * 3 / 5).min(inner_w.saturating_sub(8)).max(8);
        let marker = if is_sel { "▸ " } else { "  " };
        let marker_style = if is_sel {
            theme.selection_marker
        } else {
            row_style
        };
        let label_txt = truncate_str_to_width(&label, left_budget.saturating_sub(2));
        let left_w = 2 + display_width(&label_txt);
        let right_budget = inner_w.saturating_sub(left_w).saturating_sub(2);
        let right_txt = truncate_str_to_width(&value, right_budget);
        let pad = inner_w
            .saturating_sub(left_w)
            .saturating_sub(display_width(&right_txt));

        render_box_row(
            row_rect,
            buf,
            theme.rule,
            vec![
                Span::styled(marker, marker_style),
                Span::styled(label_txt, row_style),
                Span::styled(" ".repeat(pad), row_style),
                Span::styled(right_txt, val_style),
            ],
        );
    }

    fn row_label_and_value(&self, kind: SbRowKind) -> (String, String, bool) {
        match kind {
            SbRowKind::Section(_) => (String::new(), String::new(), false),
            SbRowKind::Preset => (
                "Preset Scheme".to_owned(),
                self.config
                    .matching_preset()
                    .map_or_else(|| "Custom".to_owned(), |p| p.label().to_owned()),
                true,
            ),
            SbRowKind::Layout => (
                "Row Layout".to_owned(),
                match self.config.layout {
                    StatusBarLayout::SingleLine => "1 row (compact)".to_owned(),
                    StatusBarLayout::TwoLine => "2 rows (rich)".to_owned(),
                },
                true,
            ),
            SbRowKind::ContextChart => (
                "Context Usage Style".to_owned(),
                match self.config.context_style {
                    ContextChartStyle::Bar => "Bar (███▌░░░░ %)".to_owned(),
                    ContextChartStyle::Ring => "Ring (◔ ◑ ◕ ● %)".to_owned(),
                    ContextChartStyle::Dots => "Dots (●●●○○ %)".to_owned(),
                    ContextChartStyle::Gauge => "Gauge (━━╸── %)".to_owned(),
                    ContextChartStyle::Text => "Text (% ctx)".to_owned(),
                },
                true,
            ),
            SbRowKind::ContextBarWidth => (
                "Context Chart Width".to_owned(),
                format!("{} cells", self.config.context_bar_width.clamp(4, 16)),
                true,
            ),
            SbRowKind::ContextShowTokens => (
                "Context Token Ratio".to_owned(),
                if self.config.context_show_tokens {
                    "shown (84k/200k)".to_owned()
                } else {
                    "hidden".to_owned()
                },
                self.config.context_show_tokens,
            ),
            SbRowKind::EffortChart => (
                "Effort Style".to_owned(),
                match self.config.effort_style {
                    EffortChartStyle::Dots => "Dots (●●●○○)".to_owned(),
                    EffortChartStyle::Bars => "Bars (▁▂▃▄▅)".to_owned(),
                    EffortChartStyle::Text => "Text (low, medium, high…)".to_owned(),
                },
                true,
            ),
            SbRowKind::TokensChart => (
                "Token Usage Style".to_owned(),
                match self.config.tokens_style {
                    TokenChartStyle::Bar => "Stacked Bar (▓▓▓▒░)".to_owned(),
                    TokenChartStyle::Compact => "Compact (in/out)".to_owned(),
                    TokenChartStyle::Total => "Total (15.6k tok)".to_owned(),
                    TokenChartStyle::Detailed => "Detailed (in/out + cache)".to_owned(),
                },
                true,
            ),
            SbRowKind::Enabled => (
                "Status Bar Enabled".to_owned(),
                if self.config.enabled {
                    "on".to_owned()
                } else {
                    "off".to_owned()
                },
                self.config.enabled,
            ),
            SbRowKind::Module(item) => {
                if let Some(slot) = self.find_visible_item_slot(item) {
                    (
                        format!("[✓] {}", item.label()),
                        format!("[{}]", slot.badge()),
                        true,
                    )
                } else if let Some(hidden_slot) = self.find_item_slot(item) {
                    (
                        format!("[ ] {}", item.label()),
                        format!("row2 ({})", hidden_slot.badge()),
                        false,
                    )
                } else {
                    (format!("[ ] {}", item.label()), "hidden".to_owned(), false)
                }
            }
        }
    }
}

fn next_idx(cur: usize, len: usize, forward: bool) -> usize {
    if forward {
        (cur + 1) % len
    } else {
        cur.checked_sub(1).unwrap_or(len - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status_bar::StatusBarView;
    use medal_core::ThinkingMode;
    use medal_protocol::{PolicyMode, SessionId, TokenUsage};

    fn dummy_view() -> StatusBarView<'static> {
        StatusBarView {
            approver: None,
            policy_mode: PolicyMode::Standard,
            sandbox_enabled: true,
            model_id: "claude-sonnet-5-6",
            provider_ready: true,
            thinking: ThinkingMode::Adaptive {
                display: medal_core::ThinkingDisplay::Summarized,
            },
            effort: Some("high"),
            context_utilization_percent: 45,
            context_estimated_tokens: 90_000,
            context_window: 200_000,
            cumulative_usage: TokenUsage::default(),
            estimated_cost_usd: None,
            workspace_name: "medal",
            git_branch: Some("main"),
            session_id: SessionId::new(),
            bg_job_count: 0,
            bg_jobs_summary: None,
            is_fullscreen: false,
            ctrl_c_armed: false,
            esc_armed: false,
        }
    }

    fn row_line(buf: &Buffer, y: u16, width: u16) -> String {
        (0..width)
            .filter_map(|x| buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
            .collect()
    }

    #[test]
    fn statusbar_overlay_cycles_presets_charts_modules_and_renders() {
        let mut st = StatusBarOverlayState::new(StatusBarConfig::default());

        // Row 1 is Preset -> Right switches Balanced -> Rich (TwoLine)
        let (keep, acts) = st.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(keep);
        assert_eq!(st.config.layout, StatusBarLayout::TwoLine);
        assert!(matches!(
            acts.as_slice(),
            [TuiAction::SaveStatusBarConfig(_)]
        ));

        // Down to Layout -> Enter toggles TwoLine -> SingleLine
        st.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        st.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(st.config.layout, StatusBarLayout::SingleLine);

        // Down to ContextChart -> Space cycles Bar -> Ring -> Dots -> Gauge -> Text
        st.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        st.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert_eq!(st.config.context_style, ContextChartStyle::Ring);
        st.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert_eq!(st.config.context_style, ContextChartStyle::Dots);

        // Navigate down to first module (Mode); in 2-row mode Tab cycles R1-A -> R1-B -> R2-A
        st.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        st.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(st.config.layout, StatusBarLayout::TwoLine);
        for _ in 0..7 {
            st.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        }
        let (_, tab_acts) = st.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(
            tab_acts.as_slice(),
            [TuiAction::SaveStatusBarConfig(_)]
        ));
        assert!(st.config.right.contains(&StatusItemKind::Mode));
        assert!(!st.config.left.contains(&StatusItemKind::Mode));

        let (_, tab_acts2) = st.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(
            tab_acts2.as_slice(),
            [TuiAction::SaveStatusBarConfig(_)]
        ));
        assert!(st.config.second_left.contains(&StatusItemKind::Mode));
        assert!(!st.config.right.contains(&StatusItemKind::Mode));

        let (_, ord_acts) = st.handle_key(KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE));
        assert!(matches!(
            ord_acts.as_slice(),
            [TuiAction::SaveStatusBarConfig(_)]
        ));

        // Render in color and monochrome (NO_COLOR)
        for color in [true, false] {
            let area = Rect::new(0, 0, 104, 16);
            let mut buf = Buffer::empty(area);
            st.render(
                &dummy_view(),
                area,
                &mut buf,
                &ThemePalette::adaptive(color),
            );
            let text = (0..16)
                .map(|y| row_line(&buf, y, 104))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(text.contains("Customize Status Bar"));
            assert!(text.contains("45%"));
            assert!(!text.contains("Help Shortcut"));
        }

        // 'R' resets to defaults; Esc closes
        let (keep_reset, reset_acts) =
            st.handle_key(KeyEvent::new(KeyCode::Char('R'), KeyModifiers::NONE));
        assert!(keep_reset);
        assert_eq!(st.config, StatusBarConfig::default());
        assert!(matches!(
            reset_acts.as_slice(),
            [TuiAction::SaveStatusBarConfig(_)]
        ));

        let (keep_esc, _) = st.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!keep_esc);
    }

    #[test]
    fn single_line_mode_handles_row2_modules_and_enabled_toggle_and_error_rollback() {
        let mut cfg = StatusBarConfig::from_preset(StatusBarPreset::Balanced);
        cfg.layout = StatusBarLayout::SingleLine;
        cfg.second_left = vec![StatusItemKind::Tokens];
        cfg.left.retain(|k| *k != StatusItemKind::Tokens);
        cfg.right.retain(|k| *k != StatusItemKind::Tokens);
        let mut st = StatusBarOverlayState::new(cfg.clone());

        let rows = StatusBarOverlayState::rows();
        let enabled_idx = rows
            .iter()
            .position(|r| matches!(r, SbRowKind::Enabled))
            .unwrap();
        st.selected = enabled_idx;
        let (keep, acts) = st.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert!(keep);
        assert!(!st.config.enabled);
        assert!(matches!(
            acts.as_slice(),
            [TuiAction::SaveStatusBarConfig(_)]
        ));

        let tokens_idx = rows
            .iter()
            .position(|r| matches!(r, SbRowKind::Module(StatusItemKind::Tokens)))
            .unwrap();
        st.selected = tokens_idx;
        let (_, enable_acts) = st.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        assert!(matches!(
            enable_acts.as_slice(),
            [TuiAction::SaveStatusBarConfig(_)]
        ));
        assert!(
            st.config.left.contains(&StatusItemKind::Tokens)
                || st.config.right.contains(&StatusItemKind::Tokens)
        );
        assert!(!st.config.second_left.contains(&StatusItemKind::Tokens));

        st.update_saved(cfg.clone(), Some(("save failed".to_owned(), true)));
        assert_eq!(st.config, cfg);
        assert_eq!(st.status_msg, Some(("save failed".to_owned(), true)));
    }
}
