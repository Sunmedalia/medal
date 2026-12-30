//! 交互式环境诊断与一键修复浮窗 (`/doctor`)。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Span;

use crate::chrome::{
    render_box_blank_row, render_box_bottom_hints, render_box_row, render_box_top,
};
use crate::state::TuiAction;
use crate::theme::ThemePalette;
use crate::wrap::{display_width, truncate_str_to_width};

const MAX_DOCTOR_ROWS: usize = 8;

/// 诊断严重级别（与 CLI `DiagnosticSeverity` 一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorSeverity {
    /// 正常。
    Ok,
    /// 信息提示。
    Info,
    /// 非致命告警。
    Warn,
    /// 严重错误。
    Error,
}

/// 渲染给用户的单条环境健康检查 DTO。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorCheckItem {
    /// 稳定检查 ID。
    pub id: String,
    /// 检查名称。
    pub title: String,
    /// 严重级别。
    pub severity: DoctorSeverity,
    /// 单行摘要。
    pub summary: String,
    /// 详细说明。
    pub detail: String,
    /// 可选关联修复动作稳定 ID。
    pub repair_id: Option<String>,
    /// 修复按钮标签。
    pub repair_label: Option<String>,
    /// 是否可安全包含在 `[a] Fix all` 批量修复中。
    pub safe_auto_fix: bool,
}

/// `/doctor` 交互浮窗状态机。
#[derive(Debug, Clone)]
pub struct DoctorOverlayState {
    /// 全部诊断项列表。
    pub checks: Vec<DoctorCheckItem>,
    /// 当前选中下标。
    pub selected: usize,
    /// 滚动起始下标。
    pub scroll: usize,
    /// 最近修复反馈消息。
    pub status_msg: Option<(String, bool)>,
}

impl DoctorOverlayState {
    /// 创建诊断浮窗并默认聚焦首条告警或错误项。
    pub fn new(checks: Vec<DoctorCheckItem>) -> Self {
        let initial = checks
            .iter()
            .position(|c| matches!(c.severity, DoctorSeverity::Error | DoctorSeverity::Warn))
            .unwrap_or(0);
        Self {
            checks,
            selected: initial,
            scroll: 0,
            status_msg: None,
        }
    }

    /// 刷新检查结果并保留合理选中位置。
    pub fn update_checks(&mut self, checks: Vec<DoctorCheckItem>, msg: Option<(String, bool)>) {
        self.checks = checks;
        if self.selected >= self.checks.len() {
            self.selected = self.checks.len().saturating_sub(1);
        }
        self.sync_scroll();
        if msg.is_some() {
            self.status_msg = msg;
        }
    }

    /// 返回包含的告警与错误总数。
    pub fn issue_count(&self) -> usize {
        self.checks
            .iter()
            .filter(|c| matches!(c.severity, DoctorSeverity::Warn | DoctorSeverity::Error))
            .count()
    }

    /// 计算所需渲染高度。
    pub fn desired_height(&self, max_height: u16) -> u16 {
        let rows = u16::try_from(self.checks.len().clamp(1, MAX_DOCTOR_ROWS)).unwrap_or(8);
        // 顶边 + 检查列表 + 详情/反馈(2行) + 底边
        rows.saturating_add(4).min(max_height.max(7))
    }

    /// 处理鼠标滚轮上下滚动诊断检查条目。
    pub fn handle_mouse_scroll(&mut self, up: bool) -> bool {
        if self.checks.is_empty() {
            return false;
        }
        if up {
            self.selected = self
                .selected
                .checked_sub(1)
                .unwrap_or(self.checks.len() - 1);
        } else {
            self.selected = (self.selected + 1) % self.checks.len();
        }
        self.sync_scroll();
        true
    }

    /// 处理按键事件；返回 `(keep_open, actions)`。
    pub fn handle_key(&mut self, key: KeyEvent) -> (bool, Vec<TuiAction>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if key.code == KeyCode::Esc || !ctrl => {
                return (false, Vec::new());
            }
            KeyCode::Up | KeyCode::Char('k')
                if (key.code == KeyCode::Up || !ctrl) && !self.checks.is_empty() =>
            {
                self.selected = self
                    .selected
                    .checked_sub(1)
                    .unwrap_or(self.checks.len() - 1);
                self.sync_scroll();
            }
            KeyCode::Down | KeyCode::Char('j')
                if (key.code == KeyCode::Down || !ctrl) && !self.checks.is_empty() =>
            {
                self.selected = (self.selected + 1) % self.checks.len();
                self.sync_scroll();
            }
            KeyCode::Enter | KeyCode::Char('f') if key.code == KeyCode::Enter || !ctrl => {
                if let Some(item) = self.checks.get(self.selected) {
                    if let Some(ref repair_id) = item.repair_id {
                        return (
                            true,
                            vec![TuiAction::RunDoctorRepair {
                                repair_id: repair_id.clone(),
                            }],
                        );
                    }
                    self.status_msg =
                        Some(("No repair needed for selected check".to_owned(), false));
                }
            }
            KeyCode::Char('a') if !ctrl => {
                return (true, vec![TuiAction::RunDoctorRepairAll]);
            }
            KeyCode::Char('r') if !ctrl => {
                return (true, vec![TuiAction::RefreshDoctor]);
            }
            _ => {}
        }
        (true, Vec::new())
    }

    fn sync_scroll(&mut self) {
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + MAX_DOCTOR_ROWS {
            self.scroll = self.selected + 1 - MAX_DOCTOR_ROWS;
        }
    }

    /// 渲染 `/doctor` 浮窗。
    pub fn render(&self, area: Rect, buf: &mut Buffer, theme: &ThemePalette) -> Option<(u16, u16)> {
        if area.width < 20 || area.height < 7 {
            return None;
        }
        let issues = self.issue_count();
        let badge = if issues == 0 {
            (" all healthy ".to_owned(), theme.badge_ok)
        } else {
            (format!(" {issues} issue(s) "), theme.badge_warn)
        };
        render_box_top(
            area,
            buf,
            "Diagnostics",
            Some((&badge.0, badge.1)),
            theme.rule,
            theme.brand,
        );

        let inner_w = usize::from(area.width).saturating_sub(4);
        let visible_rows = usize::from(area.height.saturating_sub(4));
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
            let y = area
                .y
                .saturating_add(1)
                .saturating_add(u16::try_from(row).unwrap_or(0));
            let row_rect = Rect::new(area.x, y, area.width, 1);
            self.render_doctor_row(idx, row_rect, inner_w, buf, theme);
        }

        self.render_doctor_footer_rows(area, inner_w, buf, theme);
        None
    }

    fn render_doctor_row(
        &self,
        idx: usize,
        row_rect: Rect,
        inner_w: usize,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) {
        let Some(item) = self.checks.get(idx) else {
            render_box_blank_row(row_rect, buf, theme.border_focus);
            return;
        };
        let is_sel = idx == self.selected;
        let (icon, icon_style) = match item.severity {
            DoctorSeverity::Ok => ("[✓] ", theme.success),
            DoctorSeverity::Info => ("[i] ", theme.info),
            DoctorSeverity::Warn => ("[!] ", theme.warn),
            DoctorSeverity::Error => ("[✗] ", theme.error),
        };
        let row_style = if is_sel {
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
        let fix_tag = item
            .repair_label
            .as_deref()
            .map(|lbl| format!(" [{lbl}]"))
            .unwrap_or_default();
        let fix_w = display_width(&fix_tag);
        let title_part = format!("{:<15} ", item.title);
        let sum_budget = inner_w
            .saturating_sub(6)
            .saturating_sub(display_width(&title_part))
            .saturating_sub(fix_w);
        let sum_txt = truncate_str_to_width(&item.summary, sum_budget);
        let used = 6 + display_width(&title_part) + display_width(&sum_txt) + fix_w;
        let pad = inner_w.saturating_sub(used);

        let mut spans = vec![
            Span::styled(sel_mark, sel_st),
            Span::styled(icon, if is_sel { theme.selection } else { icon_style }),
            Span::styled(title_part, row_style),
            Span::styled(sum_txt, row_style),
        ];
        if pad > 0 {
            spans.push(Span::styled(" ".repeat(pad), row_style));
        }
        if !fix_tag.is_empty() {
            spans.push(Span::styled(
                fix_tag,
                if is_sel {
                    theme.selection
                } else if item.safe_auto_fix {
                    theme.accent
                } else {
                    theme.dim
                },
            ));
        }
        render_box_row(row_rect, buf, theme.border_focus, spans);
    }

    fn render_doctor_footer_rows(
        &self,
        area: Rect,
        inner_w: usize,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) {
        let detail_y = area.y.saturating_add(area.height.saturating_sub(3));
        let status_y = area.y.saturating_add(area.height.saturating_sub(2));
        let detail_text = self
            .checks
            .get(self.selected)
            .map_or("", |c| c.detail.as_str());
        render_box_row(
            Rect::new(area.x, detail_y, area.width, 1),
            buf,
            theme.border_focus,
            vec![Span::styled(
                truncate_str_to_width(detail_text, inner_w),
                theme.dim,
            )],
        );

        let status_span = if let Some((ref msg, is_err)) = self.status_msg {
            Span::styled(
                if is_err {
                    format!("✗ {msg}")
                } else {
                    format!("✓ {msg}")
                },
                if is_err { theme.error } else { theme.success },
            )
        } else {
            let auto_count = self
                .checks
                .iter()
                .filter(|c| c.safe_auto_fix && c.repair_id.is_some())
                .count();
            Span::styled(format!("Safe fixes: {auto_count}"), theme.dim)
        };
        render_box_row(
            Rect::new(area.x, status_y, area.width, 1),
            buf,
            theme.border_focus,
            vec![status_span],
        );

        render_box_bottom_hints(
            area,
            buf,
            &[
                ("↑/↓", "move"),
                ("f/Enter", "fix"),
                ("a", "fix safe"),
                ("r", "recheck"),
                ("Esc", "close"),
            ],
            theme.rule,
            theme,
        );
    }
}
