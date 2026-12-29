//! 类 `pi` 的交互式 API Key 与自定义网关配置浮窗 (`/login`)。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use medal_provider::WireProtocol;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::Span;

use crate::chrome::{
    render_box_blank_row, render_box_bottom_hints, render_box_row, render_box_top,
};
use crate::popup::{MAX_POPUP_ROWS, fuzzy_score};
use crate::state::TuiAction;
use crate::theme::ThemePalette;
use crate::wrap::{display_width, truncate_str_to_width};

/// 提供商列表中单条凭据概览条目（由桥接层生成传入纯状态机）。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ProviderAuthItem {
    /// 规范化提供商标识（或自定义哨兵 `"__custom__"`）。
    pub provider_id: String,
    /// 展示名称。
    pub display_name: String,
    /// 对应的默认环境变量名。
    pub default_env_var: String,
    /// 默认官方或已保存端点 URL。
    pub default_base_url: Option<String>,
    /// 默认线协议。
    pub protocol: WireProtocol,
    /// 是否为当前会话活跃模型所属提供商。
    pub is_active: bool,
    /// 脱敏状态摘要（如 `auth.json (sk-ant…9f2a)` / `env:OPENAI_API_KEY` / `not configured`）。
    pub status_label: String,
    /// 是否已在 `~/.medal/auth.json` 保存密钥。
    pub has_saved_key: bool,
    /// 环境变量中是否存在可用密钥。
    pub has_env_key: bool,
    /// 已保存的自定义 `base_url`（如有）。
    pub saved_base_url: Option<String>,
    /// 是否为“+ 新建自定义网关”入口项。
    pub is_custom_entry: bool,
}

/// 连通性探测异步状态。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AuthProbeStatus {
    /// 尚未发起探测。
    #[default]
    Idle,
    /// 正在请求远端 `/models` 探测中。
    Probing,
    /// 探测成功。
    Ok(String),
    /// 探测失败。
    Err(String),
}

/// 凭据配置表单中的焦点位置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormField {
    /// 自定义网关 Provider ID。
    ProviderId,
    /// API Key 输入框（支持掩码与明文切换）。
    ApiKey,
    /// Base URL 输入框。
    BaseUrl,
    /// 线协议选择（`OpenAiChat` / `OpenAiResponses` / `AnthropicMessages`）。
    Protocol,
    /// 默认模型 ID（仅自定义网关）。
    DefaultModel,
    /// 操作栏按钮。
    ActionBar,
}

/// 第二个视图：单个提供商或自定义网关的密钥与端点表单状态。
#[derive(Debug, Clone)]
pub struct ProviderFormState {
    /// 是否正在创建自定义兼容网关。
    pub is_custom: bool,
    /// 提供商标识输入文本。
    pub provider_id: String,
    /// 展示名称。
    pub display_name: String,
    /// 环境变量提示。
    pub default_env_var: String,
    /// API Key 输入缓冲。
    pub api_key: String,
    /// 是否以明文显示 API Key（默认 `false` 掩码）。
    pub reveal_key: bool,
    /// Base URL 输入缓冲。
    pub base_url: String,
    /// 官方默认 URL 提示。
    pub placeholder_base_url: String,
    /// 选用的线协议。
    pub protocol: WireProtocol,
    /// 自定义网关可选默认模型 ID。
    pub default_model: String,
    /// 原有 `auth.json` 是否已存密钥（留空保存时可保留旧密钥）。
    pub has_existing_saved_key: bool,
    /// 当前焦点字段。
    pub focus: FormField,
    /// 操作栏高亮按钮下标 (`0=Save, 1=Test, 2=Show/Hide, 3=Remove`)。
    pub action_idx: usize,
    /// 本表单提示错误消息。
    pub form_error: Option<String>,
}

impl ProviderFormState {
    fn from_item(item: &ProviderAuthItem) -> Self {
        if item.is_custom_entry {
            Self {
                is_custom: true,
                provider_id: "my-gateway".to_owned(),
                display_name: "Custom Gateway".to_owned(),
                default_env_var: "MEDAL_API_KEY".to_owned(),
                api_key: String::new(),
                reveal_key: false,
                base_url: "http://127.0.0.1:11434/v1".to_owned(),
                placeholder_base_url: "https://api.example.com/v1".to_owned(),
                protocol: WireProtocol::OpenAiChat,
                default_model: String::new(),
                has_existing_saved_key: false,
                focus: FormField::ProviderId,
                action_idx: 0,
                form_error: None,
            }
        } else {
            Self {
                is_custom: false,
                provider_id: item.provider_id.clone(),
                display_name: item.display_name.clone(),
                default_env_var: item.default_env_var.clone(),
                api_key: String::new(),
                reveal_key: false,
                base_url: item.saved_base_url.clone().unwrap_or_default(),
                placeholder_base_url: item
                    .default_base_url
                    .clone()
                    .unwrap_or_else(|| "(gateway url)".to_owned()),
                protocol: item.protocol,
                default_model: String::new(),
                has_existing_saved_key: item.has_saved_key,
                focus: FormField::ApiKey,
                action_idx: 0,
                form_error: None,
            }
        }
    }

    fn fields_order(&self) -> &'static [FormField] {
        if self.is_custom {
            &[
                FormField::ProviderId,
                FormField::BaseUrl,
                FormField::Protocol,
                FormField::ApiKey,
                FormField::DefaultModel,
                FormField::ActionBar,
            ]
        } else {
            &[FormField::ApiKey, FormField::BaseUrl, FormField::ActionBar]
        }
    }

    fn next_field(&mut self) {
        let order = self.fields_order();
        let pos = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        self.focus = order[(pos + 1) % order.len()];
    }

    fn prev_field(&mut self) {
        let order = self.fields_order();
        let pos = order.iter().position(|f| *f == self.focus).unwrap_or(0);
        self.focus = order[pos.checked_sub(1).unwrap_or(order.len() - 1)];
    }

    fn action_count(&self) -> usize {
        if self.has_existing_saved_key && !self.is_custom {
            4
        } else {
            3
        }
    }

    fn cycle_protocol(&mut self, forward: bool) {
        let list = [
            WireProtocol::OpenAiChat,
            WireProtocol::OpenAiResponses,
            WireProtocol::AnthropicMessages,
        ];
        let pos = list.iter().position(|p| *p == self.protocol).unwrap_or(0);
        let next = if forward {
            (pos + 1) % list.len()
        } else {
            pos.checked_sub(1).unwrap_or(list.len() - 1)
        };
        self.protocol = list[next];
    }

    fn active_text_mut(&mut self) -> Option<&mut String> {
        match self.focus {
            FormField::ProviderId => Some(&mut self.provider_id),
            FormField::ApiKey => Some(&mut self.api_key),
            FormField::BaseUrl => Some(&mut self.base_url),
            FormField::DefaultModel => Some(&mut self.default_model),
            FormField::Protocol | FormField::ActionBar => None,
        }
    }

    fn effective_probe_url(&self) -> Option<String> {
        let trimmed = self.base_url.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
        if !self.is_custom && self.placeholder_base_url.starts_with("http") {
            return Some(self.placeholder_base_url.clone());
        }
        None
    }
}

/// `/login` 浮窗当前页面模式。
#[derive(Debug, Clone)]
pub enum AuthViewMode {
    /// 提供商选择与状态总览列表。
    ProviderList,
    /// 单个提供商或自定义网关表单。
    Configure(Box<ProviderFormState>),
}

/// 类 `pi` 凭据配置交互浮窗状态机。
#[derive(Debug, Clone)]
pub struct AuthOverlayState {
    /// 原始提供商条目列表。
    pub items: Vec<ProviderAuthItem>,
    /// 模糊搜索关键词。
    pub filter: String,
    /// 过滤后的 `(原下标, 匹配位置)`。
    pub filtered: Vec<(usize, Vec<usize>)>,
    /// 当前选中下标。
    pub selected: usize,
    /// 列表滚动偏移。
    pub scroll: usize,
    /// 当前所在子视图。
    pub view: AuthViewMode,
    /// 连通性探测结果状态。
    pub probe_status: AuthProbeStatus,
    /// 底部保存/删除反馈消息。
    pub status_notice: Option<String>,
}

impl AuthOverlayState {
    /// 构建提供商列表视图，并可选自动打开目标提供商表单。
    pub fn new(items: Vec<ProviderAuthItem>, focus_provider: Option<&str>) -> Self {
        let mut st = Self {
            items,
            filter: String::new(),
            filtered: Vec::new(),
            selected: 0,
            scroll: 0,
            view: AuthViewMode::ProviderList,
            probe_status: AuthProbeStatus::Idle,
            status_notice: None,
        };
        st.refilter();
        if let Some(target) = focus_provider {
            let needle = target.trim().to_ascii_lowercase();
            if let Some(pos) = st
                .filtered
                .iter()
                .position(|(idx, _)| st.items[*idx].provider_id == needle)
            {
                st.selected = pos;
                let item = st.items[st.filtered[pos].0].clone();
                st.view = AuthViewMode::Configure(Box::new(ProviderFormState::from_item(&item)));
            }
        }
        st
    }

    /// 当后台刷新提供商列表或探测状态时原地更新视图。
    pub fn update_items(
        &mut self,
        items: Vec<ProviderAuthItem>,
        probe_status: Option<AuthProbeStatus>,
    ) {
        self.items = items;
        self.refilter();
        if let Some(ps) = probe_status {
            self.probe_status = ps;
        }
        if let AuthViewMode::Configure(ref mut form) = self.view
            && !form.is_custom
            && let Some(updated) = self
                .items
                .iter()
                .find(|it| it.provider_id == form.provider_id)
        {
            form.has_existing_saved_key = updated.has_saved_key;
        }
    }

    /// 浮窗是否包含运行中的探测 Spinner。
    pub const fn is_probing(&self) -> bool {
        matches!(self.probe_status, AuthProbeStatus::Probing)
    }

    /// 计算所需渲染高度。
    pub fn desired_height(&self, max_height: u16) -> u16 {
        match &self.view {
            AuthViewMode::ProviderList => {
                let rows = u16::try_from(self.filtered.len().clamp(1, MAX_POPUP_ROWS)).unwrap_or(8);
                let extra = u16::from(
                    self.probe_status != AuthProbeStatus::Idle || self.status_notice.is_some(),
                );
                // 顶边 + 过滤框 + 列表 + (状态行) + 底边
                rows.saturating_add(3 + extra).min(max_height.max(6))
            }
            AuthViewMode::Configure(form) => {
                let body_rows: u16 = if form.is_custom { 8 } else { 5 };
                let err_rows = u16::from(form.form_error.is_some());
                let probe_rows =
                    u16::from(form.is_custom || self.probe_status != AuthProbeStatus::Idle);
                body_rows
                    .saturating_add(2 + err_rows + probe_rows)
                    .min(max_height.max(7))
            }
        }
    }

    fn refilter(&mut self) {
        let needle = self.filter.trim();
        let mut scored: Vec<(i32, usize, Vec<usize>)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(idx, item)| {
                let key = format!("{} {}", item.provider_id, item.display_name);
                let (score, idxs) = fuzzy_score(&key, needle)?;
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

    fn selected_item(&self) -> Option<&ProviderAuthItem> {
        self.filtered
            .get(self.selected)
            .and_then(|(idx, _)| self.items.get(*idx))
    }

    /// 处理终端粘贴事件（向激活文本框写入并清理换行）。
    pub fn handle_paste(&mut self, raw: &str) {
        let cleaned: String = raw
            .chars()
            .filter(|c| !matches!(c, '\r' | '\n' | '\t'))
            .collect();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            return;
        }
        match &mut self.view {
            AuthViewMode::ProviderList => {
                self.filter.push_str(trimmed);
                self.refilter();
            }
            AuthViewMode::Configure(form) => {
                form.form_error = None;
                if let Some(buf) = form.active_text_mut() {
                    buf.push_str(trimmed);
                }
            }
        }
    }

    /// 处理按键事件；返回 `(keep_open, actions)`。
    pub fn handle_key(&mut self, key: KeyEvent) -> (bool, Vec<TuiAction>) {
        match &self.view {
            AuthViewMode::ProviderList => self.handle_list_key(key),
            AuthViewMode::Configure(_) => self.handle_form_key(key),
        }
    }

    fn handle_list_key(&mut self, key: KeyEvent) -> (bool, Vec<TuiAction>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        match key.code {
            KeyCode::Esc => return (false, Vec::new()),
            KeyCode::Up if !self.filtered.is_empty() => {
                self.selected = self
                    .selected
                    .checked_sub(1)
                    .unwrap_or(self.filtered.len() - 1);
                self.sync_scroll();
            }
            KeyCode::Down if !self.filtered.is_empty() => {
                self.selected = (self.selected + 1) % self.filtered.len();
                self.sync_scroll();
            }
            KeyCode::Enter => {
                if let Some(item) = self.selected_item().cloned() {
                    self.probe_status = AuthProbeStatus::Idle;
                    self.status_notice = None;
                    self.view =
                        AuthViewMode::Configure(Box::new(ProviderFormState::from_item(&item)));
                }
            }
            KeyCode::Char('x') if ctrl => {
                if let Some(item) = self.selected_item().cloned()
                    && item.has_saved_key
                    && !item.is_custom_entry
                {
                    return (
                        true,
                        vec![TuiAction::RemoveProviderAuth {
                            provider_id: item.provider_id,
                        }],
                    );
                }
            }
            KeyCode::Tab => {
                if let Some(item) = self.selected_item().cloned()
                    && !item.is_custom_entry
                    && let Some(url) = item.saved_base_url.or(item.default_base_url)
                {
                    self.probe_status = AuthProbeStatus::Probing;
                    return (
                        true,
                        vec![TuiAction::TestProviderConnection {
                            provider_id: item.provider_id,
                            api_key: None,
                            base_url: url,
                            protocol: item.protocol,
                        }],
                    );
                }
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.refilter();
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                self.filter.push(c);
                self.refilter();
            }
            _ => {}
        }
        (true, Vec::new())
    }

    fn handle_form_key(&mut self, key: KeyEvent) -> (bool, Vec<TuiAction>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let AuthViewMode::Configure(ref mut form) = self.view else {
            return (true, Vec::new());
        };

        if key.code == KeyCode::Esc {
            self.probe_status = AuthProbeStatus::Idle;
            self.view = AuthViewMode::ProviderList;
            return (true, Vec::new());
        }
        if key.code == KeyCode::BackTab || (key.code == KeyCode::Tab && shift) {
            form.prev_field();
            return (true, Vec::new());
        }
        if key.code == KeyCode::Tab {
            form.next_field();
            return (true, Vec::new());
        }
        if key.code == KeyCode::Up {
            form.prev_field();
            return (true, Vec::new());
        }
        if key.code == KeyCode::Down {
            form.next_field();
            return (true, Vec::new());
        }

        if form.focus == FormField::Protocol {
            match key.code {
                KeyCode::Left => form.cycle_protocol(false),
                KeyCode::Right | KeyCode::Char(' ') => form.cycle_protocol(true),
                _ => {}
            }
            return (true, Vec::new());
        }

        if form.focus == FormField::ActionBar {
            let count = form.action_count();
            match key.code {
                KeyCode::Left => {
                    form.action_idx = form.action_idx.checked_sub(1).unwrap_or(count - 1);
                }
                KeyCode::Right => form.action_idx = (form.action_idx + 1) % count,
                KeyCode::Enter | KeyCode::Char(' ') => {
                    return self.trigger_form_action();
                }
                _ => {}
            }
            return (true, Vec::new());
        }

        if key.code == KeyCode::Enter {
            if form.focus == FormField::ApiKey && !form.is_custom {
                return self.submit_save();
            }
            form.next_field();
            return (true, Vec::new());
        }

        if ctrl && key.code == KeyCode::Char('u') {
            form.form_error = None;
            if let Some(buf) = form.active_text_mut() {
                buf.clear();
            }
            return (true, Vec::new());
        }
        if ctrl && key.code == KeyCode::Char('s') {
            return self.submit_save();
        }
        if ctrl && key.code == KeyCode::Char('t') {
            return self.submit_probe();
        }

        match key.code {
            KeyCode::Backspace => {
                form.form_error = None;
                if let Some(buf) = form.active_text_mut() {
                    buf.pop();
                }
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                form.form_error = None;
                if let Some(buf) = form.active_text_mut() {
                    buf.push(c);
                }
            }
            _ => {}
        }
        (true, Vec::new())
    }

    fn trigger_form_action(&mut self) -> (bool, Vec<TuiAction>) {
        let idx = match &self.view {
            AuthViewMode::Configure(form) => form.action_idx,
            AuthViewMode::ProviderList => return (true, Vec::new()),
        };
        match idx {
            0 => self.submit_save(),
            1 => self.submit_probe(),
            2 => {
                if let AuthViewMode::Configure(ref mut form) = self.view {
                    form.reveal_key = !form.reveal_key;
                }
                (true, Vec::new())
            }
            _ => {
                let pid = match &self.view {
                    AuthViewMode::Configure(form) => form.provider_id.clone(),
                    AuthViewMode::ProviderList => return (true, Vec::new()),
                };
                self.probe_status = AuthProbeStatus::Idle;
                (
                    true,
                    vec![TuiAction::RemoveProviderAuth { provider_id: pid }],
                )
            }
        }
    }

    fn submit_save(&mut self) -> (bool, Vec<TuiAction>) {
        let AuthViewMode::Configure(ref mut form) = self.view else {
            return (true, Vec::new());
        };
        let pid = form.provider_id.trim().to_ascii_lowercase();
        if pid.is_empty() {
            form.form_error = Some("Provider ID must not be empty".to_owned());
            return (true, Vec::new());
        }
        let url_clean = form.base_url.trim().to_owned();
        if !url_clean.is_empty()
            && !url_clean.starts_with("http://")
            && !url_clean.starts_with("https://")
        {
            form.form_error = Some("Base URL must start with http:// or https://".to_owned());
            return (true, Vec::new());
        }
        let key_clean = form.api_key.trim().to_owned();
        if !form.is_custom && key_clean.is_empty() && !form.has_existing_saved_key {
            form.form_error = Some("Enter an API key or press Esc to go back".to_owned());
            return (true, Vec::new());
        }
        if form.is_custom && url_clean.is_empty() {
            form.form_error = Some("Custom gateway requires a Base URL".to_owned());
            return (true, Vec::new());
        }

        let action = TuiAction::SaveProviderAuth {
            provider_id: pid,
            api_key: (!key_clean.is_empty()).then_some(key_clean),
            base_url: (!url_clean.is_empty()).then_some(url_clean),
            protocol: form.is_custom.then_some(form.protocol),
            default_model: (!form.default_model.trim().is_empty())
                .then(|| form.default_model.trim().to_owned()),
            is_custom: form.is_custom,
        };
        self.view = AuthViewMode::ProviderList;
        (true, vec![action])
    }

    fn submit_probe(&mut self) -> (bool, Vec<TuiAction>) {
        let AuthViewMode::Configure(ref mut form) = self.view else {
            return (true, Vec::new());
        };
        let Some(url) = form.effective_probe_url() else {
            form.form_error = Some("Enter a Base URL to test connection".to_owned());
            return (true, Vec::new());
        };
        let key = (!form.api_key.trim().is_empty()).then(|| form.api_key.trim().to_owned());
        let action = TuiAction::TestProviderConnection {
            provider_id: form.provider_id.clone(),
            api_key: key,
            base_url: url,
            protocol: form.protocol,
        };
        self.probe_status = AuthProbeStatus::Probing;
        (true, vec![action])
    }

    fn sync_scroll(&mut self) {
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + MAX_POPUP_ROWS {
            self.scroll = self.selected + 1 - MAX_POPUP_ROWS;
        }
    }

    /// 渲染 `/login` 浮窗并返回硬件光标相对位置。
    pub fn render(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        tick_count: u64,
    ) -> Option<(u16, u16)> {
        if area.width < 18 || area.height < 6 {
            return None;
        }
        match &self.view {
            AuthViewMode::ProviderList => Some(self.render_list(area, buf, theme, tick_count)),
            AuthViewMode::Configure(form) => self.render_form(form, area, buf, theme, tick_count),
        }
    }

    fn render_list(
        &self,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        tick_count: u64,
    ) -> (u16, u16) {
        let title = format!(" API Keys & Gateways ({}) ", self.filtered.len());
        render_box_top(
            area,
            buf,
            &title,
            Some((" ~/.medal/auth.json ", theme.dim)),
            theme.border_focus,
            theme.brand,
        );

        let inner_w = usize::from(area.width).saturating_sub(4);
        let filter_y = area.y.saturating_add(1);
        let filter_pfx = "Filter: ";
        let filter_txt =
            truncate_str_to_width(&self.filter, inner_w.saturating_sub(filter_pfx.len()));
        render_box_row(
            Rect::new(area.x, filter_y, area.width, 1),
            buf,
            theme.border_focus,
            vec![
                Span::styled(filter_pfx, theme.dim),
                Span::styled(filter_txt.clone(), theme.normal),
            ],
        );

        let has_status_row =
            self.probe_status != AuthProbeStatus::Idle || self.status_notice.is_some();
        let reserved = 3 + u16::from(has_status_row);
        let visible_rows = usize::from(area.height.saturating_sub(reserved));
        let mut eff_scroll = self.scroll;
        if visible_rows > 0 {
            if self.selected < eff_scroll {
                eff_scroll = self.selected;
            } else if self.selected >= eff_scroll + visible_rows {
                eff_scroll = self.selected + 1 - visible_rows;
            }
        }

        for row in 0..visible_rows {
            let y = area
                .y
                .saturating_add(2)
                .saturating_add(u16::try_from(row).unwrap_or(0));
            let row_rect = Rect::new(area.x, y, area.width, 1);
            self.render_provider_row(row, eff_scroll, row_rect, inner_w, buf, theme);
        }

        if has_status_row {
            let sy = area.y.saturating_add(area.height.saturating_sub(2));
            self.render_status_line(Rect::new(area.x, sy, area.width, 1), buf, theme, tick_count);
        }

        render_box_bottom_hints(
            area,
            buf,
            &[
                ("↑/↓", "move"),
                ("Enter", "configure"),
                ("Tab", "test"),
                ("Ctrl+X", "remove"),
                ("Esc", "close"),
            ],
            theme.border_focus,
            theme,
        );

        let cx = area
            .x
            .saturating_add(2 + u16::try_from(filter_pfx.len()).unwrap_or(0))
            .saturating_add(u16::try_from(display_width(&filter_txt)).unwrap_or(0));
        (cx, filter_y)
    }

    fn render_provider_row(
        &self,
        row: usize,
        eff_scroll: usize,
        row_rect: Rect,
        inner_w: usize,
        buf: &mut Buffer,
        theme: &ThemePalette,
    ) {
        let Some((orig_idx, _)) = self.filtered.get(eff_scroll + row) else {
            if row == 0 && self.filtered.is_empty() {
                render_box_row(
                    row_rect,
                    buf,
                    theme.border_focus,
                    vec![Span::styled("(no matching providers)", theme.dim)],
                );
            } else {
                render_box_blank_row(row_rect, buf, theme.border_focus);
            }
            return;
        };

        let item = &self.items[*orig_idx];
        let is_sel = eff_scroll + row == self.selected;
        let row_style = if is_sel {
            theme.selection
        } else {
            theme.normal
        };
        let (icon, icon_style) = if item.is_custom_entry {
            ("+ ", theme.accent)
        } else if item.has_saved_key || item.has_env_key {
            ("● ", theme.badge_ok)
        } else {
            ("○ ", theme.dim)
        };
        let active_tag = if item.is_active { " (active)" } else { "" };
        let left = format!("{}{}", item.provider_id, active_tag);
        let left_budget = (inner_w / 2).max(16).min(inner_w);
        let left_clipped = truncate_str_to_width(&left, left_budget.saturating_sub(2));
        let left_w = 2 + display_width(&left_clipped);

        let mut spans = vec![
            Span::styled(icon, if is_sel { theme.selection } else { icon_style }),
            Span::styled(left_clipped, row_style),
        ];

        let right_budget = inner_w.saturating_sub(left_w).saturating_sub(2);
        if right_budget > 4 {
            let status = truncate_str_to_width(&item.status_label, right_budget);
            let pad_mid = inner_w
                .saturating_sub(left_w)
                .saturating_sub(display_width(&status));
            spans.push(Span::styled(" ".repeat(pad_mid), row_style));
            spans.push(Span::styled(
                status,
                if is_sel {
                    theme.selection
                } else if item.has_saved_key || item.has_env_key {
                    theme.dim
                } else {
                    theme.warn
                },
            ));
        }
        render_box_row(row_rect, buf, theme.border_focus, spans);
    }

    fn render_form(
        &self,
        form: &ProviderFormState,
        area: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        tick_count: u64,
    ) -> Option<(u16, u16)> {
        let title = if form.is_custom {
            " Custom Gateway Configuration ".to_owned()
        } else {
            format!(" Configure {} ({}) ", form.display_name, form.provider_id)
        };
        render_box_top(area, buf, &title, None, theme.border_focus, theme.brand);

        let inner_w = usize::from(area.width).saturating_sub(4);
        let mut y = area.y.saturating_add(1);
        let max_y = area.y.saturating_add(area.height.saturating_sub(1));

        let mut cursor_pos = if form.is_custom {
            render_custom_gateway_fields(form, area, &mut y, max_y, buf, theme, inner_w)
        } else {
            None
        };
        cursor_pos = cursor_pos.or_else(|| {
            render_standard_form_fields(form, area, &mut y, max_y, buf, theme, inner_w)
        });

        if let Some(ref err) = form.form_error
            && y < max_y
        {
            render_box_row(
                Rect::new(area.x, y, area.width, 1),
                buf,
                theme.border_focus,
                vec![Span::styled(format!("✗ {err}"), theme.error)],
            );
            y = y.saturating_add(1);
        }

        if self.probe_status != AuthProbeStatus::Idle && y < max_y {
            self.render_status_line(Rect::new(area.x, y, area.width, 1), buf, theme, tick_count);
            y = y.saturating_add(1);
        }

        if y < max_y {
            render_form_action_bar(form, Rect::new(area.x, y, area.width, 1), buf, theme);
            y = y.saturating_add(1);
        }

        while y < max_y {
            render_box_blank_row(Rect::new(area.x, y, area.width, 1), buf, theme.border_focus);
            y = y.saturating_add(1);
        }

        render_box_bottom_hints(
            area,
            buf,
            &[
                ("Enter", "save"),
                ("Tab", "field"),
                ("Ctrl+T", "test"),
                ("Ctrl+U", "clear"),
                ("Esc", "back"),
            ],
            theme.border_focus,
            theme,
        );
        cursor_pos
    }

    fn render_status_line(
        &self,
        row_rect: Rect,
        buf: &mut Buffer,
        theme: &ThemePalette,
        tick_count: u64,
    ) {
        let span = match &self.probe_status {
            AuthProbeStatus::Probing => {
                const FRAMES: [&str; 6] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴"];
                let sp = FRAMES[usize::try_from(tick_count).unwrap_or(0) % FRAMES.len()];
                Span::styled(
                    format!("{sp} Testing endpoint & discovering models..."),
                    theme.info,
                )
            }
            AuthProbeStatus::Ok(msg) => Span::styled(format!("✓ {msg}"), theme.success),
            AuthProbeStatus::Err(msg) => Span::styled(format!("✗ {msg}"), theme.error),
            AuthProbeStatus::Idle => {
                if let Some(ref note) = self.status_notice {
                    Span::styled(note.clone(), theme.info)
                } else {
                    Span::raw("")
                }
            }
        };
        render_box_row(row_rect, buf, theme.border_focus, vec![span]);
    }
}

fn render_custom_gateway_fields(
    form: &ProviderFormState,
    area: Rect,
    y: &mut u16,
    max_y: u16,
    buf: &mut Buffer,
    theme: &ThemePalette,
    inner_w: usize,
) -> Option<(u16, u16)> {
    let mut cursor_pos = None;
    if *y < max_y {
        cursor_pos = cursor_pos.or_else(|| {
            render_form_input_row(
                Rect::new(area.x, *y, area.width, 1),
                buf,
                theme,
                "Provider ID: ",
                &form.provider_id,
                "e.g. ollama",
                form.focus == FormField::ProviderId,
                false,
                inner_w,
            )
        });
        *y = y.saturating_add(1);
    }
    if *y < max_y {
        cursor_pos = cursor_pos.or_else(|| {
            render_form_input_row(
                Rect::new(area.x, *y, area.width, 1),
                buf,
                theme,
                "Base URL:    ",
                &form.base_url,
                &form.placeholder_base_url,
                form.focus == FormField::BaseUrl,
                false,
                inner_w,
            )
        });
        *y = y.saturating_add(1);
    }
    if *y < max_y {
        let proto_label = match form.protocol {
            WireProtocol::OpenAiChat => "OpenAI Chat (/v1/chat/completions)",
            WireProtocol::OpenAiResponses => "OpenAI Responses (/v1/responses)",
            WireProtocol::AnthropicMessages => "Anthropic Messages (/v1/messages)",
        };
        let focused = form.focus == FormField::Protocol;
        render_box_row(
            Rect::new(area.x, *y, area.width, 1),
            buf,
            theme.border_focus,
            vec![
                Span::styled(
                    "Protocol:    ",
                    if focused {
                        theme.input_focus
                    } else {
                        theme.dim
                    },
                ),
                Span::styled(
                    format!("◀ {proto_label} ▶"),
                    if focused {
                        theme.selection
                    } else {
                        theme.normal
                    },
                ),
            ],
        );
        *y = y.saturating_add(1);
    }
    cursor_pos
}

fn render_standard_form_fields(
    form: &ProviderFormState,
    area: Rect,
    y: &mut u16,
    max_y: u16,
    buf: &mut Buffer,
    theme: &ThemePalette,
    inner_w: usize,
) -> Option<(u16, u16)> {
    let mut cursor_pos = None;
    if *y < max_y {
        let placeholder = if form.has_existing_saved_key {
            "(saved in auth.json · type to replace or leave blank)"
        } else if form.is_custom {
            "(optional for local gateway)"
        } else {
            "paste API key here (or set env)"
        };
        let masked_display = if form.reveal_key {
            form.api_key.clone()
        } else {
            mask_live_input(&form.api_key)
        };
        cursor_pos = cursor_pos.or_else(|| {
            render_form_input_row(
                Rect::new(area.x, *y, area.width, 1),
                buf,
                theme,
                "API Key:     ",
                &masked_display,
                placeholder,
                form.focus == FormField::ApiKey,
                true,
                inner_w,
            )
        });
        *y = y.saturating_add(1);
    }

    if form.is_custom && *y < max_y {
        cursor_pos = cursor_pos.or_else(|| {
            render_form_input_row(
                Rect::new(area.x, *y, area.width, 1),
                buf,
                theme,
                "Model ID:    ",
                &form.default_model,
                "(optional, e.g. qwen3-coder)",
                form.focus == FormField::DefaultModel,
                false,
                inner_w,
            )
        });
        *y = y.saturating_add(1);
    } else if !form.is_custom && *y < max_y {
        let ph = format!("(default: {})", form.placeholder_base_url);
        cursor_pos = cursor_pos.or_else(|| {
            render_form_input_row(
                Rect::new(area.x, *y, area.width, 1),
                buf,
                theme,
                "Base URL:    ",
                &form.base_url,
                &ph,
                form.focus == FormField::BaseUrl,
                false,
                inner_w,
            )
        });
        *y = y.saturating_add(1);
    }

    if !form.is_custom && *y < max_y {
        render_box_row(
            Rect::new(area.x, *y, area.width, 1),
            buf,
            theme.border_focus,
            vec![Span::styled(
                format!(
                    "Env fallback: {} (auth.json overrides env)",
                    form.default_env_var
                ),
                theme.dim,
            )],
        );
        *y = y.saturating_add(1);
    }
    cursor_pos
}

fn render_form_action_bar(
    form: &ProviderFormState,
    row_rect: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    let mut btns: Vec<Span<'static>> = Vec::new();
    let labels = [
        "[Save & Apply]",
        "[Test & Discover]",
        if form.reveal_key {
            "[Hide Key]"
        } else {
            "[Show Key]"
        },
        "[Remove]",
    ];
    let count = form.action_count();
    for (idx, lbl) in labels.iter().take(count).enumerate() {
        if idx > 0 {
            btns.push(Span::raw("  "));
        }
        let style = if form.focus == FormField::ActionBar && form.action_idx == idx {
            theme.selection
        } else if idx == 0 {
            theme.accent
        } else {
            theme.normal
        };
        btns.push(Span::styled((*lbl).to_owned(), style));
    }
    render_box_row(row_rect, buf, theme.border_focus, btns);
}

#[expect(clippy::too_many_arguments, reason = "internal form row helper")]
fn render_form_input_row(
    row_rect: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    label: &str,
    value: &str,
    placeholder: &str,
    focused: bool,
    is_secret: bool,
    inner_w: usize,
) -> Option<(u16, u16)> {
    let label_style = if focused {
        theme.input_focus
    } else {
        theme.dim
    };
    let label_w = display_width(label);
    let val_budget = inner_w.saturating_sub(label_w);
    let (shown, val_style) = if value.is_empty() {
        (truncate_str_to_width(placeholder, val_budget), theme.dim)
    } else {
        let shown = tail_clip_to_width(value, val_budget);
        let style = if is_secret { theme.warn } else { theme.normal };
        (shown, style)
    };
    render_box_row(
        row_rect,
        buf,
        theme.border_focus,
        vec![
            Span::styled(label.to_owned(), label_style),
            Span::styled(shown.clone(), val_style),
        ],
    );
    focused.then(|| {
        let typed_w = if value.is_empty() {
            0
        } else {
            display_width(&shown)
        };
        let cx = row_rect
            .x
            .saturating_add(2)
            .saturating_add(u16::try_from(label_w + typed_w).unwrap_or(0))
            .min(row_rect.x.saturating_add(row_rect.width.saturating_sub(2)));
        (cx, row_rect.y)
    })
}

fn mask_live_input(raw: &str) -> String {
    let len = raw.chars().count();
    if len == 0 {
        return String::new();
    }
    if len <= 6 {
        return "•".repeat(len);
    }
    let tail: String = raw
        .chars()
        .rev()
        .take(4)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{}{tail}", "•".repeat((len - 4).min(18)))
}

fn tail_clip_to_width(text: &str, max_width: usize) -> String {
    if display_width(text) <= max_width {
        return text.to_owned();
    }
    let mut rev_chars = Vec::new();
    let mut used = 1usize;
    for ch in text.chars().rev() {
        let cw = crate::wrap::char_display_width(ch);
        if used.saturating_add(cw) > max_width {
            break;
        }
        used = used.saturating_add(cw);
        rev_chars.push(ch);
    }
    rev_chars.reverse();
    let suffix: String = rev_chars.into_iter().collect();
    format!("…{suffix}")
}
