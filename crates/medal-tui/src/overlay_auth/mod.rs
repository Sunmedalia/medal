//! 类 `pi` 的交互式 API Key 与自定义网关配置浮窗 (`/login`)。

mod render;
#[cfg(test)]
mod tests;

use std::fmt;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use medal_protocol::WireProtocol;

use crate::composer::SingleLineInput;
use crate::popup::{MAX_POPUP_ROWS, fuzzy_score};
use crate::state::TuiAction;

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
#[derive(Clone)]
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
    provider_id_cursor: usize,
    api_key_cursor: usize,
    base_url_cursor: usize,
    default_model_cursor: usize,
}

impl fmt::Debug for ProviderFormState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderFormState")
            .field("is_custom", &self.is_custom)
            .field("provider_id", &self.provider_id)
            .field("display_name", &self.display_name)
            .field("default_env_var", &self.default_env_var)
            .field("api_key", &"<redacted>")
            .field("reveal_key", &self.reveal_key)
            .field("base_url", &self.base_url)
            .field("placeholder_base_url", &self.placeholder_base_url)
            .field("protocol", &self.protocol)
            .field("default_model", &self.default_model)
            .field("has_existing_saved_key", &self.has_existing_saved_key)
            .field("focus", &self.focus)
            .field("action_idx", &self.action_idx)
            .field("form_error", &self.form_error)
            .finish_non_exhaustive()
    }
}

impl ProviderFormState {
    fn from_item(item: &ProviderAuthItem) -> Self {
        if item.is_custom_entry {
            Self {
                is_custom: true,
                provider_id: String::new(),
                display_name: "Custom Gateway".to_owned(),
                default_env_var: "MEDAL_API_KEY".to_owned(),
                api_key: String::new(),
                reveal_key: false,
                base_url: String::new(),
                placeholder_base_url: "https://api.example.com/v1".to_owned(),
                protocol: WireProtocol::OpenAiChat,
                default_model: String::new(),
                has_existing_saved_key: false,
                focus: FormField::BaseUrl,
                action_idx: 0,
                form_error: None,
                provider_id_cursor: 0,
                api_key_cursor: 0,
                base_url_cursor: 0,
                default_model_cursor: 0,
            }
        } else {
            let base_url = item.saved_base_url.clone().unwrap_or_default();
            let base_url_cursor = base_url.len();
            let provider_id_cursor = item.provider_id.len();
            Self {
                is_custom: item.saved_base_url.is_some()
                    && !matches!(
                        item.provider_id.as_str(),
                        "anthropic" | "openai" | "deepseek"
                    ),
                provider_id: item.provider_id.clone(),
                display_name: item.display_name.clone(),
                default_env_var: item.default_env_var.clone(),
                api_key: String::new(),
                reveal_key: false,
                base_url,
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
                provider_id_cursor,
                api_key_cursor: 0,
                base_url_cursor,
                default_model_cursor: 0,
            }
        }
    }

    fn fields_order(&self) -> &'static [FormField] {
        if self.is_custom {
            &[
                FormField::BaseUrl,
                FormField::ApiKey,
                FormField::ProviderId,
                FormField::Protocol,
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
        if self.has_existing_saved_key { 4 } else { 3 }
    }

    fn cycle_protocol(&mut self, forward: bool) {
        let list = [
            WireProtocol::OpenAiChat,
            WireProtocol::OpenAiResponses,
            WireProtocol::AnthropicMessages,
            WireProtocol::GoogleGemini,
            WireProtocol::AwsBedrock,
            WireProtocol::GoogleVertex,
            WireProtocol::AzureOpenAi,
            WireProtocol::OllamaNative,
        ];
        let pos = list.iter().position(|p| *p == self.protocol).unwrap_or(0);
        let next = if forward {
            (pos + 1) % list.len()
        } else {
            pos.checked_sub(1).unwrap_or(list.len() - 1)
        };
        self.protocol = list[next];
    }

    fn active_text_and_cursor_mut(&mut self) -> Option<(&mut String, &mut usize)> {
        match self.focus {
            FormField::ProviderId => Some((&mut self.provider_id, &mut self.provider_id_cursor)),
            FormField::ApiKey => Some((&mut self.api_key, &mut self.api_key_cursor)),
            FormField::BaseUrl => Some((&mut self.base_url, &mut self.base_url_cursor)),
            FormField::DefaultModel => {
                Some((&mut self.default_model, &mut self.default_model_cursor))
            }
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
    filter_cursor: usize,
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
            filter_cursor: 0,
            filtered: Vec::new(),
            selected: 0,
            scroll: 0,
            view: AuthViewMode::ProviderList,
            probe_status: AuthProbeStatus::Idle,
            status_notice: None,
        };
        st.refilter();
        if let Some(target) = focus_provider {
            let mut needle = target.trim().to_ascii_lowercase();
            if needle == "custom" && !st.items.iter().any(|p| p.provider_id == needle) {
                needle = "__custom__".into();
            }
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
        let selected_id = self.selected_item().map(|p| p.provider_id.clone());
        self.items = items;
        self.refilter();
        if let Some(id) = selected_id
            && let Some(pos) = self
                .filtered
                .iter()
                .position(|(idx, _)| self.items[*idx].provider_id == id)
        {
            self.selected = pos;
            self.sync_scroll();
        }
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
                let body_rows = u16::try_from(form.fields_order().len()).unwrap_or(6);
                let err_rows = u16::from(form.form_error.is_some());
                let probe_rows = u16::from(self.probe_status != AuthProbeStatus::Idle);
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
                SingleLineInput::paste_into(&mut self.filter, &mut self.filter_cursor, trimmed);
                self.refilter();
            }
            AuthViewMode::Configure(form) => {
                form.form_error = None;
                let editing_url = form.focus == FormField::BaseUrl;
                if let Some((buf, cursor)) = form.active_text_and_cursor_mut() {
                    if editing_url
                        && (trimmed.starts_with("https://") || trimmed.starts_with("http://"))
                    {
                        buf.clear();
                        *cursor = 0;
                    }
                    SingleLineInput::paste_into(buf, cursor, trimmed);
                }
            }
        }
    }

    /// 处理鼠标滚轮滚动（列表态切换选中提供商，表单态切换焦点字段）。
    pub fn handle_mouse_scroll(&mut self, up: bool) -> bool {
        match &mut self.view {
            AuthViewMode::ProviderList => {
                if self.filtered.is_empty() {
                    return false;
                }
                if up {
                    self.selected = self
                        .selected
                        .checked_sub(1)
                        .unwrap_or(self.filtered.len() - 1);
                } else {
                    self.selected = (self.selected + 1) % self.filtered.len();
                }
                self.sync_scroll();
                true
            }
            AuthViewMode::Configure(form) => {
                if up {
                    form.prev_field();
                } else {
                    form.next_field();
                }
                true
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
                    && (item.has_saved_key || item.saved_base_url.is_some())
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
            _ => {
                let prev = self.filter.clone();
                if SingleLineInput::edit_key(&mut self.filter, &mut self.filter_cursor, key)
                    && self.filter != prev
                {
                    self.refilter();
                }
            }
        }
        (true, Vec::new())
    }

    fn handle_form_key(&mut self, key: KeyEvent) -> (bool, Vec<TuiAction>) {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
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

        if ctrl && key.code == KeyCode::Char('s') {
            return self.submit_save();
        }
        if ctrl && key.code == KeyCode::Char('t') {
            return self.submit_probe();
        }

        if form.focus == FormField::Protocol {
            match key.code {
                KeyCode::Enter => form.next_field(),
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
            if form.focus == FormField::ApiKey
                || (!form.is_custom && form.focus == FormField::BaseUrl)
            {
                return self.submit_save();
            }
            form.next_field();
            return (true, Vec::new());
        }

        if let Some((buf, cursor)) = form.active_text_and_cursor_mut()
            && SingleLineInput::edit_key(buf, cursor, key)
        {
            form.form_error = None;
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

    fn suggested_id(&self) -> String {
        let mut id = "my-gateway".to_owned();
        let mut n = 1;
        while self.items.iter().any(|p| p.provider_id == id) {
            n += 1;
            id = format!("my-gateway-{n}");
        }
        id
    }

    fn submit_save(&mut self) -> (bool, Vec<TuiAction>) {
        let suggested = self.suggested_id();
        let AuthViewMode::Configure(ref mut form) = self.view else {
            return (true, Vec::new());
        };
        let mut pid = form.provider_id.trim().to_ascii_lowercase();
        if form.is_custom && pid.is_empty() {
            pid = suggested;
        }
        if pid.is_empty() || pid == "__custom__" || pid.contains(['/', ' ']) {
            form.form_error = Some("Choose a provider ID without spaces or /".to_owned());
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
        (true, vec![action])
    }

    fn submit_probe(&mut self) -> (bool, Vec<TuiAction>) {
        let suggested = self.suggested_id();
        let AuthViewMode::Configure(ref mut form) = self.view else {
            return (true, Vec::new());
        };
        let Some(url) = form.effective_probe_url() else {
            form.form_error = Some("Enter a Base URL to test connection".to_owned());
            return (true, Vec::new());
        };
        let key = (!form.api_key.trim().is_empty()).then(|| form.api_key.trim().to_owned());
        let action = TuiAction::TestProviderConnection {
            provider_id: if form.provider_id.trim().is_empty() {
                suggested
            } else {
                form.provider_id.clone()
            },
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
}
