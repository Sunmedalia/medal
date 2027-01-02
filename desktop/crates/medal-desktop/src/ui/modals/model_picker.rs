//! Fuzzy model switcher and segmented thinking effort selector modal.

use std::fmt;
use std::sync::Arc;

use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, ScrollStrategy,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    UniformListScrollHandle, Window, div, px, uniform_list,
};
use medal_protocol::{ModelPricing, ReasoningEffort, ThinkingConfig, WireProtocol};

use crate::runtime::protocol::{CatalogModelChoice, UiCommand};
use crate::state::{AppState, SessionViewModel};
use crate::theme::{MedalTheme, metrics};
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::{BadgeTone, ButtonVariant, TextEditor, TextEditorEvent, chrome};

/// Uniform outer row height (in logical pixels) for [`uniform_list`] virtualization.
const MODEL_ROW_HEIGHT_PX: f32 = 48.0;

/// Segmented thinking-effort option rendered inside [`ModelPickerModal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThinkingEffortChoice {
    /// Disable explicit extended thinking.
    Off,
    /// Low reasoning depth.
    Low,
    /// Balanced medium reasoning depth.
    Medium,
    /// Deep multi-step reasoning.
    High,
    /// Extra-high architectural reasoning depth.
    XHigh,
    /// Maximum unconstrained reasoning depth.
    Max,
}

impl ThinkingEffortChoice {
    /// All segmented choices in display order.
    pub const ALL: [Self; 6] = [
        Self::Off,
        Self::Low,
        Self::Medium,
        Self::High,
        Self::XHigh,
        Self::Max,
    ];

    /// Short display label shown inside the segmented selector.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::XHigh => "XHigh",
            Self::Max => "Max",
        }
    }

    /// Derive the active segmented choice from a protocol [`ThinkingConfig`].
    pub const fn from_config(config: &ThinkingConfig) -> Self {
        if !config.is_enabled() {
            return Self::Off;
        }
        match config.effort {
            Some(ReasoningEffort::Low) => Self::Low,
            Some(ReasoningEffort::Medium) | None => Self::Medium,
            Some(ReasoningEffort::High) => Self::High,
            Some(ReasoningEffort::XHigh) => Self::XHigh,
            Some(ReasoningEffort::Max) => Self::Max,
        }
    }

    /// Convert this choice into a [`ThinkingConfig`] suitable for [`UiCommand::SetThinking`].
    pub const fn to_config(self) -> ThinkingConfig {
        match self {
            Self::Off => ThinkingConfig::disabled(),
            Self::Low => ThinkingConfig::adaptive(ReasoningEffort::Low),
            Self::Medium => ThinkingConfig::adaptive(ReasoningEffort::Medium),
            Self::High => ThinkingConfig::adaptive(ReasoningEffort::High),
            Self::XHigh => ThinkingConfig::adaptive(ReasoningEffort::XHigh),
            Self::Max => ThinkingConfig::adaptive(ReasoningEffort::Max),
        }
    }
}

/// Events emitted by [`ModelPickerModal`] toward [`super::ModalHostView`].
#[derive(Debug, Clone)]
pub enum ModelPickerEvent {
    /// Forward a [`UiCommand`] (`SwitchModel`, `SetThinking`, or `RefreshCatalog`).
    SendCommand(UiCommand),
    /// Dismiss the model picker overlay.
    Close,
}

/// Filter and rank `models` by whitespace-separated fuzzy / substring query tokens.
///
/// Returns matching indices into `models` ordered from highest relevance score to lowest,
/// breaking ties by original catalog order.
pub fn filter_catalog_models(models: &[CatalogModelChoice], query: &str) -> Vec<usize> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(str::to_ascii_lowercase)
        .filter(|t| !t.is_empty())
        .collect();

    if tokens.is_empty() {
        return (0..models.len()).collect();
    }

    let mut scored: Vec<(i32, usize)> = models
        .iter()
        .enumerate()
        .filter_map(|(idx, model)| {
            let score = score_model_for_tokens(model, &tokens)?;
            Some((score, idx))
        })
        .collect();

    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, idx)| idx).collect()
}

fn score_model_for_tokens(model: &CatalogModelChoice, tokens: &[String]) -> Option<i32> {
    let provider = model.provider_id.to_ascii_lowercase();
    let model_id = model.model_id.to_ascii_lowercase();
    let display = model.display_name.to_ascii_lowercase();
    let qualified = format!("{provider}/{model_id}");

    let mut total = if model.auth_ready { 15 } else { 0 };
    for token in tokens {
        let best_field = [
            score_field(&model_id, token, 18),
            score_field(&display, token, 12),
            score_field(&provider, token, 10),
            score_field(&qualified, token, 8),
        ]
        .into_iter()
        .flatten()
        .max()?;
        total += best_field;
    }
    Some(total)
}

fn score_field(haystack: &str, needle: &str, weight: i32) -> Option<i32> {
    if haystack == needle {
        return Some(120 + weight);
    }
    if haystack.starts_with(needle) {
        return Some(90 + weight);
    }
    if let Some(pos) = haystack.find(needle) {
        let boundary_bonus = if pos == 0
            || haystack
                .as_bytes()
                .get(pos.saturating_sub(1))
                .is_some_and(|b| matches!(b, b'-' | b'_' | b'/' | b' ' | b'.'))
        {
            18
        } else {
            0
        };
        let pos_penalty = i32::try_from(pos.min(20)).unwrap_or(20);
        return Some(60 + weight + boundary_bonus - pos_penalty);
    }
    fuzzy_subsequence_score(haystack, needle).map(|s| s + weight)
}

fn fuzzy_subsequence_score(haystack: &str, needle: &str) -> Option<i32> {
    let mut h_chars = haystack.char_indices();
    let mut score = 20i32;
    let mut prev_match_pos: Option<usize> = None;

    for target in needle.chars() {
        let mut found = None;
        for (pos, ch) in h_chars.by_ref() {
            if ch == target {
                found = Some(pos);
                break;
            }
        }
        let pos = found?;
        if let Some(prev) = prev_match_pos {
            if pos == prev + 1 {
                score += 6;
            } else {
                let gap = i32::try_from(pos.saturating_sub(prev + 1).min(8)).unwrap_or(8);
                score -= gap;
            }
        } else if pos == 0 {
            score += 8;
        }
        prev_match_pos = Some(pos);
    }
    Some(score.max(1))
}

/// Format a context window token count compactly (e.g. `1M`, `200K`, `128K`).
pub fn format_context_window(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        let millions = tokens / 1_000_000;
        let tenths = (tokens % 1_000_000) / 100_000;
        if tenths == 0 {
            format!("{millions}M")
        } else {
            format!("{millions}.{tenths}M")
        }
    } else if tokens >= 1_000 {
        let thousands = tokens / 1_000;
        let tenths = (tokens % 1_000) / 100;
        if tenths == 0 || thousands >= 100 {
            format!("{thousands}K")
        } else {
            format!("{thousands}.{tenths}K")
        }
    } else {
        tokens.to_string()
    }
}

/// Format per-million-token input/output pricing compactly (e.g. `$4/$20` or `$0.25/$1.25`).
pub fn format_model_pricing(pricing: Option<ModelPricing>) -> Option<String> {
    let p = pricing?;
    if p.input_per_mtok <= 0.0 && p.output_per_mtok <= 0.0 {
        return None;
    }
    Some(format!(
        "${}/${}",
        format_usd_rate(p.input_per_mtok),
        format_usd_rate(p.output_per_mtok)
    ))
}

fn format_usd_rate(rate: f64) -> String {
    let rounded = format!("{rate:.2}");
    let trimmed = rounded.trim_end_matches('0').trim_end_matches('.');
    trimmed.to_owned()
}

/// Whether the model exposes prompt-caching capabilities.
pub fn model_supports_prompt_cache(model: &CatalogModelChoice) -> bool {
    model
        .pricing
        .is_some_and(|p| p.cache_read_per_mtok.is_some() || p.cache_write_per_mtok.is_some())
        || matches!(
            model.protocol,
            WireProtocol::AnthropicMessages
                | WireProtocol::OpenAiResponses
                | WireProtocol::GoogleGemini
        )
}

/// Fuzzy model switcher and integrated thinking-effort modal GPUI view.
pub struct ModelPickerModal {
    app_state: Entity<AppState>,
    session: Entity<SessionViewModel>,
    filter_editor: Entity<TextEditor>,
    query: String,
    selected_index: usize,
    selected_effort: ThinkingEffortChoice,
    last_session_thinking: ThinkingConfig,
    last_session_revs: (u64, u64, u64),
    last_app_catalog: Arc<Vec<CatalogModelChoice>>,
    cached_catalog: Arc<Vec<CatalogModelChoice>>,
    cached_query: String,
    cached_active_model: (String, String),
    cached_filtered: Vec<usize>,
    filter_recompute_count: usize,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
    session_subscription: Subscription,
}

impl fmt::Debug for ModelPickerModal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ModelPickerModal")
            .field("query", &self.query)
            .field("selected_index", &self.selected_index)
            .field("selected_effort", &self.selected_effort)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<ModelPickerEvent> for ModelPickerModal {}

impl Focusable for ModelPickerModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ModelPickerModal {
    /// Construct a new [`ModelPickerModal`] synced to `app_state` and the active `session`.
    pub fn new(
        app_state: Entity<AppState>,
        session: Entity<SessionViewModel>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (selected_effort, last_session_thinking, last_session_revs) = {
            let model = &session.read(cx).model;
            (
                ThinkingEffortChoice::from_config(&model.thinking),
                model.thinking.clone(),
                (
                    model.revisions.config,
                    model.revisions.modals,
                    model.revisions.header,
                ),
            )
        };
        let last_app_catalog = Arc::clone(&app_state.read(cx).catalog_models);
        let filter_editor =
            cx.new(|cx| TextEditor::single_line("Search by model or provider…", cx));

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.observe(&app_state, |this, state, cx| {
            let next_catalog = &state.read(cx).catalog_models;
            if Arc::ptr_eq(&this.last_app_catalog, next_catalog) {
                return;
            }
            this.last_app_catalog = Arc::clone(next_catalog);
            cx.notify();
        }));
        subscriptions.push(cx.subscribe(
            &filter_editor,
            |this, _editor, event: &TextEditorEvent, cx| match event {
                TextEditorEvent::Change(text) if this.query != *text => {
                    this.query.clone_from(text);
                    this.selected_index = 0;
                    this.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
                TextEditorEvent::Submit => {
                    this.confirm_selected_model(cx);
                }
                TextEditorEvent::Cancel => {
                    cx.emit(ModelPickerEvent::Close);
                }
                _ => {}
            },
        ));

        let session_subscription = Self::observe_session(&session, cx);

        let mut modal = Self {
            app_state,
            session,
            filter_editor,
            query: String::new(),
            selected_index: 0,
            selected_effort,
            last_session_thinking,
            last_session_revs,
            last_app_catalog,
            cached_catalog: Arc::new(Vec::new()),
            cached_query: String::new(),
            cached_active_model: (String::new(), String::new()),
            cached_filtered: Vec::new(),
            filter_recompute_count: 0,
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
            session_subscription,
        };
        modal.ensure_filtered_cache(cx);
        modal
    }

    /// Rebind the modal to a newly active tab's [`SessionViewModel`].
    pub fn set_session(&mut self, session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        {
            let model = &session.read(cx).model;
            self.selected_effort = ThinkingEffortChoice::from_config(&model.thinking);
            self.last_session_thinking = model.thinking.clone();
            self.last_session_revs = (
                model.revisions.config,
                model.revisions.modals,
                model.revisions.header,
            );
        }
        self.session_subscription = Self::observe_session(&session, cx);
        self.session = session;
        self.ensure_filtered_cache(cx);
        cx.notify();
    }

    /// Move keyboard focus immediately into the filter [`TextEditor`].
    pub fn focus_filter(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_editor.update(cx, |ed, cx| ed.focus(window, cx));
    }

    /// Whether the filter editor currently has an active macOS CJK IME composition session.
    pub fn has_composing_editor(&self, cx: &App) -> bool {
        self.filter_editor.read(cx).is_composing()
    }

    fn observe_session(session: &Entity<SessionViewModel>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(session, |this, session, cx| {
            let (next_revs, next_thinking) = {
                let model = &session.read(cx).model;
                (
                    (
                        model.revisions.config,
                        model.revisions.modals,
                        model.revisions.header,
                    ),
                    model.thinking.clone(),
                )
            };
            if next_revs == this.last_session_revs {
                return;
            }
            this.last_session_revs = next_revs;

            // Only overwrite the user's selected effort when the backend's thinking config
            // actually transitioned (so unrelated catalog/header updates before `SetThinking`
            // round-trips never clobber the user's click).
            if next_thinking != this.last_session_thinking {
                this.last_session_thinking = next_thinking;
                this.selected_effort =
                    ThinkingEffortChoice::from_config(&this.last_session_thinking);
            }
            cx.notify();
        })
    }

    fn catalog_models_arc(&self, cx: &App) -> Arc<Vec<CatalogModelChoice>> {
        let from_app = Arc::clone(&self.app_state.read(cx).catalog_models);
        if from_app.is_empty() {
            Arc::clone(&self.session.read(cx).model.catalog_models)
        } else {
            from_app
        }
    }

    fn ensure_filtered_cache(&mut self, cx: &App) {
        let catalog = self.catalog_models_arc(cx);
        let active_key = {
            let model = &self.session.read(cx).model;
            (model.provider_id.clone(), model.model_id.clone())
        };
        let is_valid = self.filter_recompute_count > 0
            && Arc::ptr_eq(&self.cached_catalog, &catalog)
            && self.cached_query == self.query
            && self.cached_active_model == active_key;
        if is_valid {
            return;
        }

        let mut indices = filter_catalog_models(&catalog, &self.query);
        if self.query.trim().is_empty() {
            indices.sort_by_key(|&ix| {
                let choice = &catalog[ix];
                let is_active = active_key.1 == choice.model_id
                    && (active_key.0.is_empty() || active_key.0 == choice.provider_id);
                (!is_active, !choice.auth_ready)
            });
        }

        self.cached_catalog = catalog;
        self.cached_query.clone_from(&self.query);
        self.cached_active_model = active_key;
        self.cached_filtered = indices;
        self.filter_recompute_count = self.filter_recompute_count.saturating_add(1);
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.ensure_filtered_cache(cx);
        let count = self.cached_filtered.len();
        if count == 0 {
            self.selected_index = 0;
            return;
        }
        let current = self.selected_index.min(count - 1);
        let next = if delta < 0 {
            if current == 0 { count - 1 } else { current - 1 }
        } else {
            (current + 1) % count
        };
        self.selected_index = next;
        self.scroll_handle
            .scroll_to_item(next, ScrollStrategy::Center);
        cx.notify();
    }

    fn apply_thinking_effort(&mut self, choice: ThinkingEffortChoice, cx: &mut Context<Self>) {
        self.selected_effort = choice;
        cx.emit(ModelPickerEvent::SendCommand(UiCommand::SetThinking {
            thinking: choice.to_config(),
        }));
        cx.notify();
    }

    fn select_model_spec(&mut self, qualified_spec: String, cx: &mut Context<Self>) {
        let desired_thinking = self.selected_effort.to_config();
        let thinking_changed = self.session.read(cx).model.thinking != desired_thinking;
        cx.emit(ModelPickerEvent::SendCommand(UiCommand::SwitchModel {
            model: qualified_spec,
        }));
        if thinking_changed {
            cx.emit(ModelPickerEvent::SendCommand(UiCommand::SetThinking {
                thinking: desired_thinking,
            }));
        }
        cx.emit(ModelPickerEvent::Close);
    }

    fn confirm_selected_model(&mut self, cx: &mut Context<Self>) {
        self.ensure_filtered_cache(cx);
        if let Some(&model_idx) = self.cached_filtered.get(self.selected_index)
            && let Some(choice) = self.cached_catalog.get(model_idx)
        {
            let spec = choice.qualified_id();
            self.select_model_spec(spec, cx);
            return;
        }

        let trimmed = self.query.trim();
        if !trimmed.is_empty() {
            self.select_model_spec(trimmed.to_owned(), cx);
        }
    }

    fn on_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Never intercept navigation or dismiss keys while macOS IME composition is active.
        if self.filter_editor.read(cx).is_composing() {
            return;
        }
        let mods = event.keystroke.modifiers;
        if mods.platform || mods.control || mods.alt || mods.shift {
            return;
        }
        match event.keystroke.key.as_str() {
            "up" => {
                cx.stop_propagation();
                self.move_selection(-1, cx);
            }
            "down" => {
                cx.stop_propagation();
                self.move_selection(1, cx);
            }
            "enter" => {
                cx.stop_propagation();
                self.confirm_selected_model(cx);
            }
            "escape" => {
                cx.stop_propagation();
                cx.emit(ModelPickerEvent::Close);
            }
            _ => {}
        }
    }

    fn is_active_model(&self, choice: &CatalogModelChoice, cx: &App) -> bool {
        let model = &self.session.read(cx).model;
        if model.model_id != choice.model_id {
            return false;
        }
        model.provider_id.is_empty() || model.provider_id == choice.provider_id
    }

    fn render_effort_bar(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> impl IntoElement {
        let mut segments = div()
            .flex()
            .items_center()
            .gap(px(2.0))
            .p(px(2.0))
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_input)
            .border_1()
            .border_color(theme.border_subtle);

        for choice in ThinkingEffortChoice::ALL {
            let active = self.selected_effort == choice;
            let (bg, text_color, border_color, hover_bg, hover_text, weight) = if active {
                (
                    theme.accent,
                    theme.text_inverse,
                    theme.accent,
                    theme.accent_hover,
                    theme.text_inverse,
                    FontWeight::SEMIBOLD,
                )
            } else {
                (
                    theme.bg_canvas.opacity(0.0),
                    theme.text_secondary,
                    theme.bg_canvas.opacity(0.0),
                    theme.bg_surface_hover,
                    theme.text_primary,
                    FontWeight::MEDIUM,
                )
            };
            segments = segments.child(
                div()
                    .id(SharedString::from(format!(
                        "thinking-effort-{}",
                        choice.label()
                    )))
                    .flex()
                    .items_center()
                    .justify_center()
                    .px(px(9.0))
                    .py(px(3.0))
                    .rounded(MedalTheme::radius_sm())
                    .bg(bg)
                    .border_1()
                    .border_color(border_color)
                    .text_size(MedalTheme::text_xs())
                    .font_weight(weight)
                    .text_color(text_color)
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg).text_color(hover_text))
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.apply_thinking_effort(choice, cx);
                    }))
                    .child(choice.label()),
            );
        }

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(MedalTheme::space_3())
            .px(MedalTheme::space_4())
            .py(MedalTheme::space_2())
            .bg(theme.bg_sidebar)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(icons::icon_xs(IconName::Sparkles, theme.text_muted))
                    .child(
                        div()
                            .text_size(MedalTheme::text_xs())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_secondary)
                            .child("Thinking Effort"),
                    ),
            )
            .child(segments)
    }

    fn render_model_row(
        row_idx: usize,
        choice: &CatalogModelChoice,
        is_highlighted: bool,
        is_active: bool,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let (bg, border, hover_bg) = if is_highlighted {
            (
                theme.bg_surface_active,
                theme.accent_border,
                theme.bg_surface_active,
            )
        } else {
            (
                theme.bg_canvas.opacity(0.0),
                theme.bg_canvas.opacity(0.0),
                theme.bg_surface_hover,
            )
        };
        let spec = choice.qualified_id();
        let provider_tone = if choice.auth_ready {
            BadgeTone::Accent
        } else {
            BadgeTone::Neutral
        };
        let checkmark = if is_active {
            div()
                .w(px(16.0))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(icons::icon_sm(IconName::Check, theme.accent))
        } else {
            div().w(px(16.0)).flex_shrink_0()
        };

        let mut title_stack = div().flex().flex_col().min_w_0().flex_1().child(
            div()
                .text_size(MedalTheme::text_sm())
                .font_weight(if is_active {
                    FontWeight::SEMIBOLD
                } else {
                    FontWeight::MEDIUM
                })
                .text_color(theme.text_primary)
                .truncate()
                .child(choice.model_id.clone()),
        );

        if !choice.display_name.is_empty() && choice.display_name != choice.model_id {
            title_stack = title_stack.child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .truncate()
                    .child(choice.display_name.clone()),
            );
        }

        // Fixed outer height (48px = 46px row + 2px bottom gutter) guarantees accurate
        // `uniform_list` virtualization across single- and two-line model rows.
        div().w_full().h(px(MODEL_ROW_HEIGHT_PX)).pb(px(2.0)).child(
            div()
                .id(("model-picker-row", row_idx))
                .size_full()
                .flex()
                .items_center()
                .justify_between()
                .gap(MedalTheme::space_2())
                .px(MedalTheme::space_3())
                .rounded(MedalTheme::radius_md())
                .bg(bg)
                .border_1()
                .border_color(border)
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.selected_index = row_idx;
                    this.select_model_spec(spec.clone(), cx);
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(MedalTheme::space_2())
                        .min_w_0()
                        .flex_1()
                        .child(checkmark)
                        .child(chrome::badge(
                            choice.provider_id.clone(),
                            provider_tone,
                            theme,
                        ))
                        .child(title_stack),
                )
                .child(render_model_badges(choice, theme)),
        )
    }

    fn render_empty_or_fallback(
        &self,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let trimmed = self.query.trim().to_owned();
        if trimmed.is_empty() {
            return chrome::empty_state(
                "No models available",
                "Configure a provider or refresh the catalog.",
                theme,
            )
            .into_any_element();
        }

        let custom_spec = trimmed.clone();
        div()
            .id("model-picker-custom-fallback")
            .w_full()
            .flex()
            .items_center()
            .justify_between()
            .gap(MedalTheme::space_2())
            .px(MedalTheme::space_3())
            .py(MedalTheme::space_3())
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_surface_active)
            .border_1()
            .border_color(theme.accent_border)
            .cursor_pointer()
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                this.select_model_spec(custom_spec.clone(), cx);
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(MedalTheme::space_2())
                    .min_w_0()
                    .child(chrome::badge("Custom", BadgeTone::Accent, theme))
                    .child(
                        div()
                            .font_family(MedalTheme::mono_font())
                            .text_size(MedalTheme::text_sm())
                            .text_color(theme.text_primary)
                            .truncate()
                            .child(format!("Switch to '{trimmed}'")),
                    ),
            )
            .into_any_element()
    }
}

impl Render for ModelPickerModal {
    #[allow(clippy::too_many_lines)]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
        self.ensure_filtered_cache(cx);

        let total_models = self.cached_catalog.len();
        let filtered_len = self.cached_filtered.len();

        if filtered_len == 0 {
            self.selected_index = 0;
        } else if self.selected_index >= filtered_len {
            self.selected_index = filtered_len - 1;
        }

        let max_list_h = (340.0_f32).min(f32::from(window.viewport_size().height) * 0.52);
        let list_body: gpui::AnyElement = if filtered_len == 0 {
            div()
                .w_full()
                .p(MedalTheme::space_2())
                .child(self.render_empty_or_fallback(&theme, cx))
                .into_any_element()
        } else {
            let clamped_rows = f32::from(u16::try_from(filtered_len).unwrap_or(u16::MAX));
            let content_h = clamped_rows * MODEL_ROW_HEIGHT_PX + metrics::SPACE_2 * 2.0;
            let list_h = px(content_h.min(max_list_h).max(MODEL_ROW_HEIGHT_PX));
            let list_el = uniform_list(
                "model-picker-list",
                filtered_len,
                cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                    this.ensure_filtered_cache(cx);
                    let mut rows = Vec::with_capacity(range.len());
                    for row_idx in range {
                        if let Some(&model_idx) = this.cached_filtered.get(row_idx)
                            && let Some(choice) = this.cached_catalog.get(model_idx)
                        {
                            let is_highlighted = row_idx == this.selected_index;
                            let is_active = this.is_active_model(choice, cx);
                            rows.push(Self::render_model_row(
                                row_idx,
                                choice,
                                is_highlighted,
                                is_active,
                                &theme,
                                cx,
                            ));
                        }
                    }
                    rows
                }),
            )
            .track_scroll(self.scroll_handle.clone())
            .w_full()
            .h(list_h)
            .p(MedalTheme::space_2());
            list_el.into_any_element()
        };

        let footer_summary = if filtered_len == 0 && !self.query.trim().is_empty() {
            "Custom model ID".to_owned()
        } else if filtered_len == total_models {
            format!("{total_models} models")
        } else {
            format!("{filtered_len} of {total_models} models")
        };

        chrome::card_shell(&theme)
            .id("model-picker-sheet")
            .track_focus(&self.focus_handle)
            .capture_key_down(cx.listener(Self::on_capture_key_down))
            .w(px(570.).min(window.viewport_size().width * 0.94))
            .max_h(window.viewport_size().height * 0.88)
            .rounded(MedalTheme::radius_xl())
            .overflow_hidden()
            .font_family(MedalTheme::ui_font())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(MedalTheme::space_2())
                    .px(MedalTheme::space_4())
                    .py(MedalTheme::space_3())
                    .child(icons::icon_sm(IconName::Search, theme.text_muted))
                    .child(div().flex_1().min_w_0().child(self.filter_editor.clone()))
                    .child(
                        chrome::svg_icon_button(
                            "model-picker-close-btn",
                            IconName::X,
                            ButtonVariant::Ghost,
                            &theme,
                        )
                        .on_click(cx.listener(
                            |_this, _ev, _window, cx| {
                                cx.emit(ModelPickerEvent::Close);
                            },
                        )),
                    ),
            )
            .child(chrome::divider(&theme))
            .child(self.render_effort_bar(&theme, cx))
            .child(chrome::divider(&theme))
            .child(list_body)
            .child(chrome::divider(&theme))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(MedalTheme::space_4())
                    .py(px(metrics::SPACE_2))
                    .bg(theme.bg_sidebar)
                    .child(
                        div()
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_muted)
                            .child(footer_summary),
                    )
                    .child(
                        div()
                            .id("model-picker-refresh-btn")
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .h(px(24.0))
                            .px(px(8.0))
                            .rounded(MedalTheme::radius_sm())
                            .text_size(MedalTheme::text_xs())
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text_secondary)
                            .cursor_pointer()
                            .hover(move |s| {
                                s.bg(theme.bg_surface_hover).text_color(theme.text_primary)
                            })
                            .active(move |s| s.bg(theme.bg_surface_active))
                            .on_click(cx.listener(|_this, _ev, _window, cx| {
                                cx.emit(ModelPickerEvent::SendCommand(UiCommand::RefreshCatalog));
                            }))
                            .child(icons::icon_xs(IconName::RefreshCw, theme.text_secondary))
                            .child("Refresh Catalog"),
                    ),
            )
    }
}

fn render_model_badges(choice: &CatalogModelChoice, theme: &MedalTheme) -> gpui::Div {
    let mut badges = div()
        .flex()
        .items_center()
        .gap(MedalTheme::space_1())
        .flex_shrink_0()
        .child(chrome::badge(
            format_context_window(choice.context_window),
            BadgeTone::Neutral,
            theme,
        ));

    if let Some(price) = format_model_pricing(choice.pricing) {
        badges = badges.child(chrome::badge(price, BadgeTone::Neutral, theme));
    }
    if choice.supports_thinking {
        badges = badges.child(chrome::badge("Thinking", BadgeTone::Info, theme));
    }
    if model_supports_prompt_cache(choice) {
        badges = badges.child(chrome::badge("Cache", BadgeTone::Success, theme));
    }
    if let Some(tag) = &choice.auth_tag {
        let tone = if choice.auth_ready {
            BadgeTone::Success
        } else {
            BadgeTone::Warning
        };
        badges = badges.child(chrome::badge(tag.clone(), tone, theme));
    }
    badges
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_models() -> Vec<CatalogModelChoice> {
        vec![
            CatalogModelChoice {
                provider_id: "anthropic".to_owned(),
                model_id: "claude-opus-5-6".to_owned(),
                display_name: "Claude Opus 5.6".to_owned(),
                protocol: WireProtocol::AnthropicMessages,
                context_window: 1_000_000,
                max_output_tokens: 32_000,
                supports_thinking: true,
                pricing: Some(ModelPricing {
                    input_per_mtok: 4.0,
                    output_per_mtok: 20.0,
                    cache_read_per_mtok: Some(0.20),
                    cache_write_per_mtok: Some(5.0),
                }),
                auth_ready: true,
                auth_tag: Some("auth.json".to_owned()),
            },
            CatalogModelChoice {
                provider_id: "openai".to_owned(),
                model_id: "gpt-6.3-astra".to_owned(),
                display_name: "GPT-6.3 Astra".to_owned(),
                protocol: WireProtocol::OpenAiResponses,
                context_window: 1_000_000,
                max_output_tokens: 32_000,
                supports_thinking: true,
                pricing: Some(ModelPricing {
                    input_per_mtok: 8.0,
                    output_per_mtok: 40.0,
                    cache_read_per_mtok: Some(0.40),
                    cache_write_per_mtok: None,
                }),
                auth_ready: true,
                auth_tag: Some("env".to_owned()),
            },
            CatalogModelChoice {
                provider_id: "deepseek".to_owned(),
                model_id: "deepseek-flash".to_owned(),
                display_name: "DeepSeek V4.1 Flash".to_owned(),
                protocol: WireProtocol::OpenAiChat,
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_thinking: true,
                pricing: None,
                auth_ready: false,
                auth_tag: Some("no key".to_owned()),
            },
        ]
    }

    #[test]
    fn model_filtering_handles_empty_substring_multi_token_and_fuzzy_queries() {
        let models = sample_models();

        assert_eq!(filter_catalog_models(&models, ""), vec![0, 1, 2]);
        assert_eq!(filter_catalog_models(&models, "anthropic"), vec![0]);
        assert_eq!(filter_catalog_models(&models, "openai astra"), vec![1]);
        assert_eq!(filter_catalog_models(&models, "dsfl"), vec![2]);
        assert_eq!(
            filter_catalog_models(&models, "nonexistent-xyz"),
            Vec::<usize>::new()
        );
    }

    #[test]
    fn format_helpers_and_thinking_effort_round_trip() {
        assert_eq!(format_context_window(1_000_000), "1M");
        assert_eq!(format_context_window(1_500_000), "1.5M");
        assert_eq!(format_context_window(200_000), "200K");
        assert_eq!(format_context_window(32_768), "32.7K");
        assert_eq!(format_context_window(512), "512");

        assert_eq!(
            format_model_pricing(Some(ModelPricing {
                input_per_mtok: 4.0,
                output_per_mtok: 20.0,
                cache_read_per_mtok: None,
                cache_write_per_mtok: None,
            }))
            .as_deref(),
            Some("$4/$20")
        );
        assert_eq!(
            format_model_pricing(Some(ModelPricing {
                input_per_mtok: 0.25,
                output_per_mtok: 1.50,
                cache_read_per_mtok: None,
                cache_write_per_mtok: None,
            }))
            .as_deref(),
            Some("$0.25/$1.5")
        );

        let models = sample_models();
        assert!(model_supports_prompt_cache(&models[0]));
        assert!(model_supports_prompt_cache(&models[1]));
        assert!(!model_supports_prompt_cache(&models[2]));

        for choice in ThinkingEffortChoice::ALL {
            let cfg = choice.to_config();
            assert_eq!(ThinkingEffortChoice::from_config(&cfg), choice);
        }
    }

    #[gpui::test]
    fn model_picker_keyboard_navigation_selects_second_model(cx: &mut gpui::TestAppContext) {
        use std::cell::RefCell;
        use std::path::PathBuf;
        use std::rc::Rc;

        use crate::state::types::{DesktopPreferences, TabId};

        let events: Rc<RefCell<Vec<ModelPickerEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = Rc::clone(&events);

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-picker"), cx)
        });

        app_state.update(cx, |state, cx| {
            state.set_catalog(sample_models(), Vec::new(), Vec::new(), cx);
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (picker, vcx) = cx.add_window_view(|window, cx| {
            let modal = ModelPickerModal::new(app_clone, session_clone, cx);
            let entity = cx.entity();
            cx.subscribe(
                &entity,
                move |_this, _emitter, ev: &ModelPickerEvent, _cx| {
                    events_clone.borrow_mut().push(ev.clone());
                },
            )
            .detach();
            window.activate_window();
            modal.focus_filter(window, cx);
            modal
        });
        vcx.run_until_parked();

        picker.read_with(vcx, |p, cx| {
            assert!(!p.has_composing_editor(cx));
        });

        // Down arrow moves from index 0 (claude-opus-5-6) to index 1 (gpt-6.3-astra), then Enter selects it.
        vcx.simulate_keystrokes("down enter");
        vcx.run_until_parked();

        picker.read_with(vcx, |p, _| {
            assert_eq!(p.selected_index, 1);
        });

        let captured = events.borrow();
        assert!(captured.iter().any(|ev| matches!(
            ev,
            ModelPickerEvent::SendCommand(UiCommand::SwitchModel { model })
                if model == "openai/gpt-6.3-astra"
        )));
        assert!(
            captured
                .iter()
                .any(|ev| matches!(ev, ModelPickerEvent::Close))
        );
    }

    #[gpui::test]
    fn model_picker_escape_dismisses_and_effort_change_emits_set_thinking(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::path::PathBuf;
        use std::rc::Rc;

        use crate::state::types::{DesktopPreferences, TabId};

        let events: Rc<RefCell<Vec<ModelPickerEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = Rc::clone(&events);

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::light());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-picker-esc"), cx)
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (picker, vcx) = cx.add_window_view(|window, cx| {
            let modal = ModelPickerModal::new(app_clone, session_clone, cx);
            let entity = cx.entity();
            cx.subscribe(
                &entity,
                move |_this, _emitter, ev: &ModelPickerEvent, _cx| {
                    events_clone.borrow_mut().push(ev.clone());
                },
            )
            .detach();
            window.activate_window();
            modal.focus_filter(window, cx);
            modal
        });
        vcx.run_until_parked();

        picker.update(vcx, |p, cx| {
            p.apply_thinking_effort(ThinkingEffortChoice::High, cx);
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();

        let captured = events.borrow();
        assert!(captured.iter().any(|ev| matches!(
            ev,
            ModelPickerEvent::SendCommand(UiCommand::SetThinking { thinking })
                if *thinking == ThinkingEffortChoice::High.to_config()
        )));
        assert!(
            captured
                .iter()
                .any(|ev| matches!(ev, ModelPickerEvent::Close))
        );
    }

    #[gpui::test]
    fn model_picker_caches_filtered_indices_and_preserves_effort_during_streaming(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::path::PathBuf;

        use medal_protocol::TurnId;

        use crate::runtime::protocol::BridgeEvent;
        use crate::state::types::{DesktopPreferences, TabId};

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-picker-cache"), cx)
        });
        app_state.update(cx, |state, cx| {
            state.set_catalog(sample_models(), Vec::new(), Vec::new(), cx);
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (picker, vcx) = cx.add_window_view(|window, cx| {
            let modal = ModelPickerModal::new(app_clone, session_clone, cx);
            window.activate_window();
            modal.focus_filter(window, cx);
            modal
        });
        vcx.run_until_parked();

        let initial_recomputes = picker.read_with(vcx, |p, _| p.filter_recompute_count);

        // Moving selection must reuse cached filtered indices without re-scoring.
        vcx.simulate_keystrokes("down down");
        vcx.run_until_parked();
        picker.read_with(vcx, |p, _| {
            assert_eq!(p.filter_recompute_count, initial_recomputes);
            assert_eq!(p.selected_index, 2);
        });

        // User selects High effort; streaming deltas & catalog refresh before `ThinkingChanged`
        // must NOT overwrite `selected_effort`.
        picker.update(vcx, |p, cx| {
            p.apply_thinking_effort(ThinkingEffortChoice::High, cx);
        });
        let turn_id = TurnId::new();
        for _ in 0..4 {
            session.update(vcx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::StreamBatch {
                        turn_id,
                        text_delta: "tok ".to_owned(),
                        thinking_delta: String::new(),
                    },
                    cx,
                );
            });
        }
        // Even a CatalogUpdated bump (config/modals rev) must keep pending user effort until
        // `ThinkingChanged` actually changes `model.thinking`.
        session.update(vcx, |vm, cx| {
            let _ = vm.apply_event(
                BridgeEvent::CatalogUpdated {
                    models: sample_models(),
                    configured_providers: Vec::new(),
                    permission_rules: Vec::new(),
                },
                cx,
            );
        });
        vcx.run_until_parked();

        picker.read_with(vcx, |p, _| {
            assert_eq!(p.selected_effort, ThinkingEffortChoice::High);
        });

        // Once the query changes, the filtered cache recomputes exactly once.
        picker.update(vcx, |p, cx| {
            p.filter_editor
                .update(cx, |ed, cx| ed.set_text("astra", cx));
        });
        vcx.run_until_parked();
        picker.read_with(vcx, |p, _| {
            assert_eq!(p.filter_recompute_count, initial_recomputes + 1);
            assert_eq!(p.cached_filtered.len(), 1);
        });
    }
}
