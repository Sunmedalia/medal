//! 交互式配置编辑器浮窗 (`/settings` / `/config edit`)：实时切换并保存至当前配置文件。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use medal_core::CacheTtl;
use medal_protocol::PolicyMode;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Span;

use crate::chrome::{
    render_box_blank_row, render_box_bottom_hints, render_box_row, render_box_top,
};
use crate::composer::SingleLineInput;
use crate::state::TuiAction;
use crate::theme::{ThemePalette, ThemePreset};
use crate::wrap::{compact_model_display, display_width, truncate_str_to_width};

const MAX_SETTINGS_ROWS: usize = 10;

/// 交互式配置面板展示所需的当前生效设置快照。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SettingsSnapshot {
    pub approver: String,
    /// 当前模型 ID。
    pub model_id: String,
    /// 当前推理深度（`"off"` / `"low"` / `"medium"` / `"high"` / `"xhigh"` / `"max"`）。
    pub effort: String,
    /// 当前策略模式。
    pub policy_mode: PolicyMode,
    /// Prompt Cache 保留窗口。
    pub cache_ttl: CacheTtl,
    /// 是否启用 OS 沙箱。
    pub sandbox_enabled: bool,
    /// 启动选项是否锁定了沙箱开关。
    pub sandbox_locked: bool,
    /// 是否处于 `--sandbox read-only` 锁定状态。
    pub read_only: bool,
    /// 是否自动发现项目记忆文件。
    pub load_project_memory: bool,
    /// 是否实时展开 Thinking 预览。
    pub show_live_thinking: bool,
    /// 单步最大生成 Token 数。
    pub max_tokens: u32,
    /// 单轮 Turn 最大推理步数。
    pub max_turn_steps: usize,
    /// 全局 API Base URL（如有）。
    pub base_url: Option<String>,
    /// 工作区是否存在 `.medal.toml`。
    pub has_project_config: bool,
    /// 是否已显式信任 `.medal.toml`。
    pub trust_project_config: bool,
    /// 是否默认以全屏交互模式启动或处于全屏。
    pub fullscreen: bool,
    /// 全屏模式下是否启用鼠标滚轮滚动。
    pub mouse_scroll: bool,
    /// 是否在代码块左侧展示行号。
    pub markdown_line_numbers: bool,
    /// 当前生效的终端配色主题预设。
    pub theme_preset: ThemePreset,
    /// 设置写入的配置文件路径。
    pub config_path: String,
    /// 当前模型凭据来源摘要。
    pub api_key_summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingItemKind {
    Section(&'static str),
    ModelPicker,
    Approver,
    Effort,
    PolicyMode,
    CacheTtl,
    Sandbox,
    ProjectMemory,
    LiveThinking,
    ThemePreset,
    FullscreenMode,
    MouseScroll,
    MarkdownLineNumbers,
    CustomizeStatusBar,
    MaxTokens,
    MaxTurnSteps,
    BaseUrl,
    TrustProjectConfig,
    OpenAuth,
    SyncCatalog,
    OpenDoctor,
}

/// `/settings` 交互浮窗状态机。
#[derive(Debug, Clone)]
pub struct SettingsOverlayState {
    /// 当前设置快照。
    pub snapshot: SettingsSnapshot,
    /// 当前高亮逻辑行索引（仅停在可交互条目上）。
    pub selected: usize,
    /// 滚动偏移。
    pub scroll: usize,
    /// 若正在内联编辑文本/数字项，保存编辑中的 `(kind, draft)`。
    pub editing: Option<(usize, String)>,
    editing_cursor: usize,
    /// 最近一次保存或操作提示信息。
    pub status_msg: Option<(String, bool)>,
}

impl SettingsOverlayState {
    /// 构造设置面板状态。
    pub fn new(snapshot: SettingsSnapshot) -> Self {
        Self {
            snapshot,
            selected: 1,
            scroll: 0,
            editing: None,
            editing_cursor: 0,
            status_msg: None,
        }
    }

    /// 更新设置快照并展示操作回执。
    pub fn update_snapshot(&mut self, snapshot: SettingsSnapshot, msg: Option<(String, bool)>) {
        self.snapshot = snapshot;
        if msg.is_some() {
            self.status_msg = msg;
        }
    }

    fn rows(&self) -> Vec<SettingItemKind> {
        let mut out = vec![
            SettingItemKind::Section("Model & Inference"),
            SettingItemKind::ModelPicker,
            SettingItemKind::Effort,
            SettingItemKind::MaxTokens,
            SettingItemKind::CacheTtl,
            SettingItemKind::BaseUrl,
            SettingItemKind::LiveThinking,
            SettingItemKind::Section("Interface & Appearance"),
            SettingItemKind::ThemePreset,
            SettingItemKind::FullscreenMode,
            SettingItemKind::MouseScroll,
            SettingItemKind::MarkdownLineNumbers,
            SettingItemKind::CustomizeStatusBar,
            SettingItemKind::Section("Safety & Runtime"),
            SettingItemKind::PolicyMode,
            SettingItemKind::Approver,
            SettingItemKind::Sandbox,
            SettingItemKind::MaxTurnSteps,
            SettingItemKind::ProjectMemory,
        ];
        if self.snapshot.has_project_config {
            out.push(SettingItemKind::TrustProjectConfig);
        }
        out.extend([
            SettingItemKind::Section("Credentials & Maintenance"),
            SettingItemKind::OpenAuth,
            SettingItemKind::SyncCatalog,
            SettingItemKind::OpenDoctor,
        ]);
        out
    }

    /// 浮窗所需渲染高度。
    pub fn desired_height(&self, max_height: u16) -> u16 {
        let count = u16::try_from(self.rows().len().min(MAX_SETTINGS_ROWS)).unwrap_or(10);
        // 顶边 + 列表 + 状态行 + 底边
        count.saturating_add(3).min(max_height.max(6))
    }

    /// 处理终端粘贴（仅内联编辑态有效）。
    pub fn handle_paste(&mut self, raw: &str) {
        if let Some((_, ref mut draft)) = self.editing {
            SingleLineInput::paste_into(draft, &mut self.editing_cursor, raw);
        }
    }

    /// 处理鼠标滚轮上下滚动设置项。
    pub fn handle_mouse_scroll(&mut self, up: bool) -> bool {
        if self.editing.is_some() {
            return false;
        }
        let rows = self.rows();
        self.move_selection(&rows, !up);
        true
    }

    /// 处理按键事件；返回 `(keep_open, actions)`。
    pub fn handle_key(&mut self, key: KeyEvent) -> (bool, Vec<TuiAction>) {
        if let Some((idx, ref mut draft)) = self.editing {
            match key.code {
                KeyCode::Esc => {
                    self.editing = None;
                    self.editing_cursor = 0;
                }
                KeyCode::Enter => {
                    let val = draft.trim().to_owned();
                    let kind = self.rows().get(idx).copied();
                    self.editing = None;
                    self.editing_cursor = 0;
                    if let Some(k) = kind {
                        return (true, Self::commit_inline_value(k, val));
                    }
                }
                _ => {
                    let _ = SingleLineInput::edit_key(draft, &mut self.editing_cursor, key);
                }
            }
            return (true, Vec::new());
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let rows = self.rows();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if key.code == KeyCode::Esc || !ctrl => {
                return (false, Vec::new());
            }
            KeyCode::Up | KeyCode::Char('k') if key.code == KeyCode::Up || !ctrl => {
                self.move_selection(&rows, false);
            }
            KeyCode::Down | KeyCode::Char('j') if key.code == KeyCode::Down || !ctrl => {
                self.move_selection(&rows, true);
            }
            KeyCode::Left => {
                if let Some(&kind) = rows.get(self.selected) {
                    return self.activate_row(kind, false);
                }
            }
            KeyCode::Right | KeyCode::Enter | KeyCode::Char(' ') => {
                if let Some(&kind) = rows.get(self.selected) {
                    return self.activate_row(kind, true);
                }
            }
            KeyCode::Char('r') if !ctrl => {
                return (true, vec![TuiAction::ReloadConfigFromDisk]);
            }
            _ => {}
        }
        (true, Vec::new())
    }

    fn move_selection(&mut self, rows: &[SettingItemKind], forward: bool) {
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
            if !matches!(rows[idx], SettingItemKind::Section(_)) {
                self.selected = idx;
                self.sync_scroll();
                return;
            }
        }
    }

    fn sync_scroll(&mut self) {
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + MAX_SETTINGS_ROWS {
            self.scroll = self.selected + 1 - MAX_SETTINGS_ROWS;
        }
    }

    fn activate_row(&mut self, kind: SettingItemKind, forward: bool) -> (bool, Vec<TuiAction>) {
        match kind {
            SettingItemKind::Section(_) => (true, Vec::new()),
            SettingItemKind::Approver => (
                false,
                vec![TuiAction::ExecuteSlash {
                    name: "approver".into(),
                    args: String::new(),
                }],
            ),
            SettingItemKind::ModelPicker => (
                true,
                vec![TuiAction::ExecuteSlash {
                    name: "model".to_owned(),
                    args: String::new(),
                }],
            ),
            SettingItemKind::OpenAuth => (true, vec![TuiAction::OpenAuthForProvider(None)]),
            SettingItemKind::SyncCatalog => (true, vec![TuiAction::SyncModelsCatalog]),
            SettingItemKind::OpenDoctor => (true, vec![TuiAction::OpenDoctor]),
            SettingItemKind::CustomizeStatusBar => (true, vec![TuiAction::OpenStatusBar]),
            SettingItemKind::MaxTokens => {
                let s = self.snapshot.max_tokens.to_string();
                self.editing_cursor = s.len();
                self.editing = Some((self.selected, s));
                (true, Vec::new())
            }
            SettingItemKind::MaxTurnSteps => {
                let s = self.snapshot.max_turn_steps.to_string();
                self.editing_cursor = s.len();
                self.editing = Some((self.selected, s));
                (true, Vec::new())
            }
            SettingItemKind::BaseUrl => {
                let s = self.snapshot.base_url.clone().unwrap_or_default();
                self.editing_cursor = s.len();
                self.editing = Some((self.selected, s));
                (true, Vec::new())
            }
            other => self.activate_cycle_or_toggle(other, forward),
        }
    }

    fn activate_cycle_or_toggle(
        &mut self,
        kind: SettingItemKind,
        forward: bool,
    ) -> (bool, Vec<TuiAction>) {
        let update = |key: &str, value: String| {
            (
                true,
                vec![TuiAction::UpdateSetting {
                    key: key.to_owned(),
                    value,
                }],
            )
        };
        match kind {
            SettingItemKind::Effort => {
                let choices = ["off", "low", "medium", "high", "xhigh", "max"];
                update(
                    "effort",
                    cycle_choice(&choices, &self.snapshot.effort, forward).to_owned(),
                )
            }
            SettingItemKind::PolicyMode => {
                if self.snapshot.read_only {
                    self.status_msg = Some(("locked by --sandbox read-only".to_owned(), true));
                    return (true, Vec::new());
                }
                let current = match self.snapshot.policy_mode {
                    PolicyMode::Standard => "standard",
                    PolicyMode::AutoEdit => "auto-edit",
                    PolicyMode::Plan => "plan",
                    PolicyMode::BypassApprovals | PolicyMode::Yolo | _ => "auto",
                };
                let choices = ["standard", "auto-edit", "plan", "auto"];
                update(
                    "policy_mode",
                    cycle_choice(&choices, current, forward).to_owned(),
                )
            }
            SettingItemKind::CacheTtl => {
                let next = match self.snapshot.cache_ttl {
                    CacheTtl::Standard => "extended",
                    CacheTtl::Extended => "standard",
                };
                update("cache_ttl", next.to_owned())
            }
            SettingItemKind::Sandbox => {
                if self.snapshot.sandbox_locked {
                    self.status_msg = Some(("sandbox locked by CLI options".to_owned(), true));
                    return (true, Vec::new());
                }
                update("sandbox", (!self.snapshot.sandbox_enabled).to_string())
            }
            SettingItemKind::ProjectMemory => update(
                "load_project_memory",
                (!self.snapshot.load_project_memory).to_string(),
            ),
            SettingItemKind::LiveThinking => {
                let next = !self.snapshot.show_live_thinking;
                self.snapshot.show_live_thinking = next;
                update("show_live_thinking", next.to_string())
            }
            SettingItemKind::ThemePreset => {
                let choices = ["auto", "dark", "light", "high_contrast", "truecolor"];
                let current = match self.snapshot.theme_preset {
                    ThemePreset::Auto => "auto",
                    ThemePreset::Dark => "dark",
                    ThemePreset::Light => "light",
                    ThemePreset::HighContrast => "high_contrast",
                    ThemePreset::Truecolor => "truecolor",
                };
                update("theme", cycle_choice(&choices, current, forward).to_owned())
            }
            SettingItemKind::FullscreenMode => {
                let next = !self.snapshot.fullscreen;
                self.snapshot.fullscreen = next;
                update("fullscreen", next.to_string())
            }
            SettingItemKind::MouseScroll => {
                let next = !self.snapshot.mouse_scroll;
                self.snapshot.mouse_scroll = next;
                update("mouse_scroll", next.to_string())
            }
            SettingItemKind::MarkdownLineNumbers => {
                let next = !self.snapshot.markdown_line_numbers;
                self.snapshot.markdown_line_numbers = next;
                update("markdown_line_numbers", next.to_string())
            }
            SettingItemKind::TrustProjectConfig => update(
                "trust_project_config",
                (!self.snapshot.trust_project_config).to_string(),
            ),
            _ => (true, Vec::new()),
        }
    }

    fn commit_inline_value(kind: SettingItemKind, value: String) -> Vec<TuiAction> {
        let key = match kind {
            SettingItemKind::MaxTokens => "max_tokens",
            SettingItemKind::MaxTurnSteps => "max_turn_steps",
            SettingItemKind::BaseUrl => "base_url",
            _ => return Vec::new(),
        };
        vec![TuiAction::UpdateSetting {
            key: key.to_owned(),
            value,
        }]
    }

    /// 渲染 `/settings` 浮窗并在编辑数字/文本项时返回硬件光标坐标。
    pub fn render(&self, area: Rect, buf: &mut Buffer, theme: &ThemePalette) -> Option<(u16, u16)> {
        if area.width < 20 || area.height < 6 {
            return None;
        }
        render_box_top(
            area,
            buf,
            "Settings",
            Some((&self.snapshot.config_path, theme.dim)),
            theme.rule,
            theme.brand,
        );

        let rows = self.rows();
        let inner_w = usize::from(area.width).saturating_sub(4);
        let visible_rows = usize::from(area.height.saturating_sub(3));
        let mut eff_scroll = self.scroll;
        if visible_rows > 0 {
            if self.selected < eff_scroll {
                eff_scroll = self.selected;
            } else if self.selected >= eff_scroll + visible_rows {
                eff_scroll = self.selected + 1 - visible_rows;
            }
        }

        let mut cursor_pos = None;
        for row in 0..visible_rows {
            let idx = eff_scroll + row;
            let y = area
                .y
                .saturating_add(1)
                .saturating_add(u16::try_from(row).unwrap_or(0));
            let row_rect = Rect::new(area.x, y, area.width, 1);
            if let Some(pos) =
                self.render_setting_row(rows.get(idx).copied(), idx, row_rect, inner_w, buf, theme)
            {
                cursor_pos = Some(pos);
            }
        }

        self.render_settings_footer(area, buf, theme);
        cursor_pos
    }

    fn render_setting_row(
        &self,
        maybe_kind: Option<SettingItemKind>,
        idx: usize,
        row_rect: Rect,
        inner_w: usize,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) -> Option<(u16, u16)> {
        let Some(kind) = maybe_kind else {
            render_box_blank_row(row_rect, buf, theme.border_focus);
            return None;
        };
        if let SettingItemKind::Section(title) = kind {
            render_box_row(
                row_rect,
                buf,
                theme.border_focus,
                vec![Span::styled(title.to_owned(), theme.card_title)],
            );
            return None;
        }

        let is_sel = idx == self.selected;
        let (label, value_display, locked) = self.row_label_and_value(kind, idx);
        let row_style = if is_sel {
            theme.selection
        } else {
            theme.normal
        };
        let val_style = if is_sel {
            theme.selection
        } else if locked {
            theme.dim
        } else {
            theme.accent
        };

        let left_budget = (inner_w / 2).max(16).min(inner_w);
        let marker = if is_sel { "▸ " } else { "  " };
        let marker_st = if is_sel {
            theme.selection_marker
        } else {
            theme.dim
        };
        let left_label = truncate_str_to_width(label, left_budget.saturating_sub(2));
        let left_w = 2 + display_width(&left_label);
        let right_budget = inner_w.saturating_sub(left_w).saturating_sub(2);
        let (right_spans, right_w) = if kind == SettingItemKind::Effort {
            let level = crate::status_bar::effort_level_from_str(&self.snapshot.effort);
            let (_, meter_style, label_style) = theme.effort_badge(level);
            let m_st = if is_sel { theme.selection } else { meter_style };
            let track_st = if is_sel {
                theme.selection
            } else {
                theme.gauge_track
            };
            let lbl_st = if is_sel { theme.selection } else { label_style };
            let full_w = 5usize.saturating_add(1 + display_width(&self.snapshot.effort));
            if right_budget >= full_w && right_budget >= 12 {
                let mut rs = Vec::new();
                if level > 0 {
                    rs.push(Span::styled("●".repeat(level), m_st));
                }
                if level < 5 {
                    rs.push(Span::styled("○".repeat(5 - level), track_st));
                }
                rs.push(Span::styled(format!(" {}", self.snapshot.effort), lbl_st));
                (rs, full_w)
            } else {
                let txt = truncate_str_to_width(&self.snapshot.effort, right_budget);
                let w = display_width(&txt);
                (vec![Span::styled(txt, lbl_st)], w)
            }
        } else {
            let right_txt = if kind == SettingItemKind::ModelPicker && right_budget >= 2 {
                format!(
                    "{} ▸",
                    compact_model_display(&self.snapshot.model_id, right_budget.saturating_sub(2))
                )
            } else {
                truncate_str_to_width(&value_display, right_budget)
            };
            let w = display_width(&right_txt);
            (vec![Span::styled(right_txt, val_style)], w)
        };
        let pad_mid = inner_w.saturating_sub(left_w).saturating_sub(right_w);

        let mut row_spans = vec![
            Span::styled(marker, marker_st),
            Span::styled(left_label, row_style),
            Span::styled(" ".repeat(pad_mid), row_style),
        ];
        row_spans.extend(right_spans);
        render_box_row(row_rect, buf, theme.rule, row_spans);

        if let Some((edit_idx, _)) = &self.editing
            && *edit_idx == idx
        {
            let cx = row_rect
                .x
                .saturating_add(2)
                .saturating_add(u16::try_from(left_w + pad_mid + right_w).unwrap_or(0))
                .min(row_rect.x.saturating_add(row_rect.width.saturating_sub(3)));
            return Some((cx, row_rect.y));
        }
        None
    }

    fn render_settings_footer(&self, area: Rect, buf: &mut Buffer, theme: &ThemePalette) {
        let status_y = area.y.saturating_add(area.height.saturating_sub(2));
        let status_rect = Rect::new(area.x, status_y, area.width, 1);
        let status_span = if self.editing.is_some() {
            Span::styled("Editing", theme.info)
        } else if let Some((ref msg, is_err)) = self.status_msg {
            Span::styled(
                if is_err {
                    format!("✗ {msg}")
                } else {
                    format!("✓ {msg}")
                },
                if is_err { theme.error } else { theme.success },
            )
        } else {
            Span::raw("")
        };
        render_box_row(status_rect, buf, theme.border_focus, vec![status_span]);

        let hints: &[(&str, &str)] = if self.editing.is_some() {
            &[("Enter", "save"), ("Ctrl+U", "clear"), ("Esc", "cancel")]
        } else {
            &[
                ("←/→", "cycle"),
                ("Enter", "edit"),
                ("r", "reload"),
                ("Esc", "close"),
            ]
        };
        render_box_bottom_hints(area, buf, hints, theme.rule, theme);
    }

    fn sandbox_label(&self) -> String {
        if self.snapshot.read_only {
            "on (read-only locked)".to_owned()
        } else if self.snapshot.sandbox_locked {
            format!("{} (CLI locked)", on_off(self.snapshot.sandbox_enabled))
        } else {
            on_off(self.snapshot.sandbox_enabled)
        }
    }

    fn row_label_and_value(
        &self,
        kind: SettingItemKind,
        row_idx: usize,
    ) -> (&'static str, String, bool) {
        if let Some((edit_idx, ref draft)) = self.editing
            && edit_idx == row_idx
        {
            let lbl = match kind {
                SettingItemKind::MaxTokens => "Max Output Tokens",
                SettingItemKind::MaxTurnSteps => "Max Turn Steps",
                SettingItemKind::BaseUrl => "Global Base URL",
                _ => "Value",
            };
            return (lbl, format!("[{draft}]"), false);
        }

        match kind {
            SettingItemKind::Section(_) => ("", String::new(), false),
            SettingItemKind::ModelPicker => (
                "Default Model",
                format!("{} ▸", self.snapshot.model_id),
                false,
            ),
            SettingItemKind::Effort => ("Thinking Effort", self.snapshot.effort.clone(), false),
            SettingItemKind::Approver => {
                ("Approver", format!("{} ▸", self.snapshot.approver), false)
            }
            SettingItemKind::PolicyMode => (
                "Policy Mode",
                if self.snapshot.read_only {
                    "plan (read-only locked)".to_owned()
                } else {
                    format!("{:?}", self.snapshot.policy_mode)
                },
                self.snapshot.read_only,
            ),
            SettingItemKind::CacheTtl => (
                "Prompt Cache TTL",
                format!("{:?}", self.snapshot.cache_ttl),
                false,
            ),
            SettingItemKind::Sandbox => (
                "OS Process Sandbox",
                self.sandbox_label(),
                self.snapshot.sandbox_locked,
            ),
            SettingItemKind::ProjectMemory => (
                "Auto Project Memory",
                on_off(self.snapshot.load_project_memory),
                false,
            ),
            SettingItemKind::LiveThinking => (
                "Live Thinking Preview",
                if self.snapshot.show_live_thinking {
                    "expanded".to_owned()
                } else {
                    "collapsed".to_owned()
                },
                false,
            ),
            _ => self.secondary_row_label_and_value(kind),
        }
    }

    fn secondary_row_label_and_value(&self, kind: SettingItemKind) -> (&'static str, String, bool) {
        match kind {
            SettingItemKind::ThemePreset => (
                "Color Theme",
                self.snapshot.theme_preset.label().to_owned(),
                false,
            ),
            SettingItemKind::FullscreenMode => (
                "Fullscreen Mode (/fs)",
                on_off(self.snapshot.fullscreen),
                false,
            ),
            SettingItemKind::MouseScroll => (
                "Fullscreen Mouse Scroll",
                on_off(self.snapshot.mouse_scroll),
                false,
            ),
            SettingItemKind::MarkdownLineNumbers => (
                "Code Line Numbers",
                on_off(self.snapshot.markdown_line_numbers),
                false,
            ),
            SettingItemKind::CustomizeStatusBar => (
                "Status Bar & Charts",
                "Customize /statusbar ▸".to_owned(),
                false,
            ),
            SettingItemKind::MaxTokens => (
                "Max Output Tokens",
                self.snapshot.max_tokens.to_string(),
                false,
            ),
            SettingItemKind::MaxTurnSteps => (
                "Max Turn Steps",
                self.snapshot.max_turn_steps.to_string(),
                false,
            ),
            SettingItemKind::BaseUrl => (
                "Global Base URL",
                self.snapshot
                    .base_url
                    .clone()
                    .unwrap_or_else(|| "(provider default)".to_owned()),
                false,
            ),
            SettingItemKind::TrustProjectConfig => (
                "Trust .medal.toml",
                if self.snapshot.trust_project_config {
                    "trusted (session)".to_owned()
                } else {
                    "ignored".to_owned()
                },
                false,
            ),
            SettingItemKind::OpenAuth => (
                "API Keys & Gateways",
                format!("{} ▸", self.snapshot.api_key_summary),
                false,
            ),
            SettingItemKind::SyncCatalog => {
                ("Sync models.dev Catalog", "Run sync ▸".to_owned(), false)
            }
            SettingItemKind::OpenDoctor => ("Diagnostics & Repair", "Open ▸".to_owned(), false),
            _ => ("", String::new(), false),
        }
    }
}

fn on_off(flag: bool) -> String {
    if flag { "on" } else { "off" }.to_owned()
}

fn cycle_choice<'a>(choices: &[&'a str], current: &str, forward: bool) -> &'a str {
    let cur = current.trim().to_ascii_lowercase();
    let pos = choices.iter().position(|c| *c == cur).unwrap_or(0);
    let next = if forward {
        (pos + 1) % choices.len()
    } else {
        pos.checked_sub(1).unwrap_or(choices.len() - 1)
    };
    choices[next]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot(theme_preset: ThemePreset) -> SettingsSnapshot {
        SettingsSnapshot {
            approver: "human".into(),
            model_id: "claude-sonnet-5-6".to_owned(),
            effort: "high".to_owned(),
            policy_mode: PolicyMode::Standard,
            cache_ttl: CacheTtl::Standard,
            sandbox_enabled: true,
            sandbox_locked: false,
            read_only: false,
            load_project_memory: true,
            show_live_thinking: false,
            max_tokens: 16_384,
            max_turn_steps: 32,
            base_url: None,
            has_project_config: false,
            trust_project_config: false,
            fullscreen: false,
            mouse_scroll: true,
            markdown_line_numbers: true,
            theme_preset,
            config_path: "~/.medal/config.toml".to_owned(),
            api_key_summary: "auth.json".to_owned(),
        }
    }

    #[test]
    fn settings_overlay_cycles_theme_preset_forward_and_backward() {
        let mut st = SettingsOverlayState::new(sample_snapshot(ThemePreset::Auto));
        let theme_idx = st
            .rows()
            .iter()
            .position(|r| matches!(r, SettingItemKind::ThemePreset))
            .expect("theme row present");
        st.selected = theme_idx;

        let (_, fwd) = st.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert_eq!(
            fwd,
            vec![TuiAction::UpdateSetting {
                key: "theme".to_owned(),
                value: "dark".to_owned(),
            }]
        );

        let (_, back) = st.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(
            back,
            vec![TuiAction::UpdateSetting {
                key: "theme".to_owned(),
                value: "truecolor".to_owned(),
            }]
        );

        st.update_snapshot(sample_snapshot(ThemePreset::Light), None);
        let area = Rect::new(0, 0, 72, 14);
        let mut buf = Buffer::empty(area);
        st.render(area, &mut buf, &ThemePalette::resolve_auto(true, true));
        let rendered: String = (0..14)
            .map(|y| {
                (0..72)
                    .map(|x| buf.cell((x, y)).unwrap().symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Color Theme"), "{rendered}");
        assert!(rendered.contains("Light"), "{rendered}");
    }
}
