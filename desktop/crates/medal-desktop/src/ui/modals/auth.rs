//! Provider authentication, custom gateway configuration, and live connection probe sub-panel.
//!
//! Embedded directly inside Settings -> Models & Providers so credentials and gateway setup
//! live in one unified configuration view.

use std::fmt;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px,
};
use medal_app::auth::{ProviderAuthUpdate, normalize_provider_id, validate_http_url};
use medal_protocol::WireProtocol;

use crate::runtime::protocol::{ProviderAuthSummary, UiCommand};
use crate::state::types::ConfirmAction;
use crate::state::{AppState, SessionViewModel};
use crate::theme::MedalTheme;
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, TextEditor, TextEditorEvent, chrome,
};

/// Static metadata describing a provider pill option in [`AuthModal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderPreset {
    /// Canonical provider identifier (or `"custom"` for arbitrary gateways).
    pub id: &'static str,
    /// Human-readable pill label.
    pub label: &'static str,
    /// Default API base URL pre-populated when selecting this provider.
    pub default_base_url: &'static str,
    /// Default underlying wire protocol.
    pub default_protocol: WireProtocol,
    /// Placeholder hint shown in the API key field.
    pub api_key_placeholder: &'static str,
    /// Environment variable name hint for convenience.
    pub env_var_hint: &'static str,
    /// Whether this preset supports keyless local connections.
    pub keyless_allowed: bool,
    /// Whether this preset is an official direct provider whose default URL maps to `base_url: None`.
    pub is_official_direct: bool,
}

/// Ordered provider pill presets offered in [`AuthModal`].
pub const PROVIDER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "anthropic",
        label: "Anthropic",
        default_base_url: "https://api.anthropic.com",
        default_protocol: WireProtocol::AnthropicMessages,
        api_key_placeholder: "sk-ant-...",
        env_var_hint: "ANTHROPIC_API_KEY",
        keyless_allowed: false,
        is_official_direct: true,
    },
    ProviderPreset {
        id: "openai",
        label: "OpenAI",
        default_base_url: "https://api.openai.com/v1",
        default_protocol: WireProtocol::OpenAiResponses,
        api_key_placeholder: "sk-...",
        env_var_hint: "OPENAI_API_KEY",
        keyless_allowed: false,
        is_official_direct: true,
    },
    ProviderPreset {
        id: "deepseek",
        label: "DeepSeek",
        default_base_url: "https://api.deepseek.com",
        default_protocol: WireProtocol::OpenAiChat,
        api_key_placeholder: "sk-...",
        env_var_hint: "DEEPSEEK_API_KEY",
        keyless_allowed: false,
        is_official_direct: true,
    },
    ProviderPreset {
        id: "gemini",
        label: "Gemini",
        default_base_url: "https://generativelanguage.googleapis.com",
        default_protocol: WireProtocol::GoogleGemini,
        api_key_placeholder: "AIza...",
        env_var_hint: "GEMINI_API_KEY",
        keyless_allowed: false,
        is_official_direct: true,
    },
    ProviderPreset {
        id: "openrouter",
        label: "OpenRouter",
        default_base_url: "https://openrouter.ai/api/v1",
        default_protocol: WireProtocol::OpenAiChat,
        api_key_placeholder: "sk-or-v1-...",
        env_var_hint: "OPENROUTER_API_KEY",
        keyless_allowed: false,
        is_official_direct: false,
    },
    ProviderPreset {
        id: "ollama",
        label: "Ollama",
        default_base_url: "http://127.0.0.1:11434",
        default_protocol: WireProtocol::OllamaNative,
        api_key_placeholder: "Optional (local Ollama)",
        env_var_hint: "OLLAMA_API_KEY",
        keyless_allowed: true,
        is_official_direct: false,
    },
    ProviderPreset {
        id: "custom",
        label: "Custom",
        default_base_url: "",
        default_protocol: WireProtocol::OpenAiChat,
        api_key_placeholder: "API key (optional for local gateways)",
        env_var_hint: "CUSTOM_API_KEY",
        keyless_allowed: true,
        is_official_direct: false,
    },
];

/// Wire protocol options selectable for custom or overridden gateway endpoints.
const CUSTOM_PROTOCOLS: &[(WireProtocol, &str)] = &[
    (WireProtocol::OpenAiChat, "OpenAI Chat"),
    (WireProtocol::OpenAiResponses, "OpenAI Responses"),
    (WireProtocol::AnthropicMessages, "Anthropic"),
    (WireProtocol::GoogleGemini, "Gemini"),
    (WireProtocol::OllamaNative, "Ollama"),
];

/// Live status of a provider connectivity probe inside [`AuthModal`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProbeUiState {
    /// No probe has run for the current draft.
    #[default]
    Idle,
    /// Probe request is currently in flight.
    Testing,
    /// Probe succeeded with a summary string.
    Ok(String),
    /// Probe failed with a diagnostic message.
    Error(String),
}

/// Pure form snapshot used to validate and build [`ProviderAuthUpdate`] and probe commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthFormDraft {
    /// Selected preset identifier (`"anthropic"`, `"openai"`, `"custom"`, etc.).
    pub preset_id: String,
    /// Optional custom provider ID when `preset_id == "custom"` (defaults to `"custom"`).
    pub custom_provider_id: String,
    /// Entered gateway base URL.
    pub base_url: String,
    /// Entered raw API key (may be empty if keeping existing key or keyless local gateway).
    pub api_key: String,
    /// Selected wire protocol for custom gateways.
    pub protocol: WireProtocol,
    /// Optional default model ID for custom gateways.
    pub default_model: String,
    /// Whether the target provider already has saved credentials in `auth.json`.
    pub has_existing_credential: bool,
}

/// Events emitted by [`AuthModal`] toward its hosting Settings view.
#[derive(Debug, Clone)]
pub enum AuthModalEvent {
    /// Forward a [`UiCommand`] (`ProbeProvider`, `SaveProviderAuth`, `RemoveProviderAuth`).
    SendCommand(UiCommand),
    /// Request explicit confirmation for a destructive credential action.
    RequestConfirm(ConfirmAction),
    /// Dismiss the containing Settings modal.
    Close,
}

/// Look up a [`ProviderPreset`] by ID (mapping `"google"` to `"gemini"`).
pub fn find_provider_preset(provider_id: &str) -> Option<&'static ProviderPreset> {
    let norm = normalize_provider_id(provider_id);
    let lookup = if norm == "google" {
        "gemini"
    } else {
        norm.as_str()
    };
    PROVIDER_PRESETS.iter().find(|p| p.id == lookup)
}

/// Validate an [`AuthFormDraft`] and build a [`ProviderAuthUpdate`] suitable for
/// [`UiCommand::SaveProviderAuth`].
pub fn build_provider_auth_update(draft: &AuthFormDraft) -> Result<ProviderAuthUpdate, String> {
    let preset_norm = normalize_provider_id(&draft.preset_id);
    let is_custom_preset = preset_norm == "custom" || find_provider_preset(&preset_norm).is_none();

    let provider_id =
        resolve_provider_id(is_custom_preset, &preset_norm, &draft.custom_provider_id)?;
    let cleaned_url = validate_http_url(Some(&draft.base_url)).map_err(|err| err.to_string())?;
    let api_key = trimmed_non_empty(&draft.api_key);
    let default_model = if is_custom_preset {
        trimmed_non_empty(&draft.default_model)
    } else {
        None
    };

    let preset = find_provider_preset(&provider_id);
    let keyless_allowed = is_custom_preset || preset.is_some_and(|p| p.keyless_allowed);

    if is_custom_preset && cleaned_url.is_none() {
        return Err(
            "Base URL is required for custom gateways (must start with http:// or https://)."
                .to_owned(),
        );
    }

    if api_key.is_none() && !keyless_allowed && !draft.has_existing_credential {
        return Err(format!("API key is required for provider '{provider_id}'."));
    }

    let (base_url, protocol) = if is_custom_preset {
        (cleaned_url, Some(draft.protocol))
    } else if let Some(preset) = preset {
        let matches_default = cleaned_url.as_deref().is_none_or(|url| {
            url.trim_end_matches('/') == preset.default_base_url.trim_end_matches('/')
        });
        if preset.is_official_direct && matches_default {
            (None, None)
        } else if matches_default {
            let fallback = trimmed_non_empty(preset.default_base_url);
            (cleaned_url.or(fallback), Some(preset.default_protocol))
        } else {
            (cleaned_url, Some(draft.protocol))
        }
    } else {
        (cleaned_url, Some(draft.protocol))
    };

    let is_custom = is_custom_preset || (keyless_allowed && api_key.is_none());

    Ok(ProviderAuthUpdate {
        provider_id,
        api_key,
        base_url,
        protocol,
        default_model,
        is_custom,
    })
}

/// Validate an [`AuthFormDraft`] and build a [`UiCommand::ProbeProvider`] command.
pub fn build_probe_provider_command(draft: &AuthFormDraft) -> Result<UiCommand, String> {
    let preset_norm = normalize_provider_id(&draft.preset_id);
    let is_custom_preset = preset_norm == "custom" || find_provider_preset(&preset_norm).is_none();
    let provider_id =
        resolve_provider_id(is_custom_preset, &preset_norm, &draft.custom_provider_id)?;
    let cleaned_url = validate_http_url(Some(&draft.base_url)).map_err(|err| err.to_string())?;
    let api_key = trimmed_non_empty(&draft.api_key);

    let preset = find_provider_preset(&provider_id);
    let effective_url = cleaned_url.or_else(|| {
        preset
            .map(|p| p.default_base_url)
            .and_then(trimmed_non_empty)
    });

    if effective_url.is_none() {
        return Err("Enter an http:// or https:// Base URL before testing.".to_owned());
    }

    let protocol = if is_custom_preset {
        Some(draft.protocol)
    } else if let Some(preset) = preset {
        let is_default_url = effective_url.as_deref().is_some_and(|url| {
            url.trim_end_matches('/') == preset.default_base_url.trim_end_matches('/')
        });
        if is_default_url {
            Some(preset.default_protocol)
        } else {
            Some(draft.protocol)
        }
    } else {
        Some(draft.protocol)
    };

    Ok(UiCommand::ProbeProvider {
        provider_id,
        base_url: effective_url,
        api_key,
        protocol,
    })
}

fn resolve_provider_id(
    is_custom_preset: bool,
    preset_norm: &str,
    custom_provider_id: &str,
) -> Result<String, String> {
    let raw = if is_custom_preset {
        let custom_norm = normalize_provider_id(custom_provider_id);
        if custom_norm.is_empty() {
            if preset_norm.is_empty() {
                "custom".to_owned()
            } else {
                preset_norm.to_owned()
            }
        } else {
            custom_norm
        }
    } else {
        preset_norm.to_owned()
    };

    if raw.is_empty() {
        return Err("Provider ID must not be empty.".to_owned());
    }
    if !raw
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
    {
        return Err(
            "Provider ID may only contain lowercase letters, digits, '-' and '_'.".to_owned(),
        );
    }
    Ok(raw)
}

fn trimmed_non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Alias emphasizing [`AuthModal`]'s role as the embedded Providers & Credentials Settings panel.
pub type ProviderAuthPanel = AuthModal;

/// Embeddable provider credential, custom gateway, and connectivity probe sub-panel.
pub struct AuthModal {
    app_state: Entity<AppState>,
    session: Entity<SessionViewModel>,
    required: bool,
    selected_preset: String,
    selected_protocol: WireProtocol,
    custom_id_editor: Entity<TextEditor>,
    base_url_editor: Entity<TextEditor>,
    api_key_editor: Entity<TextEditor>,
    default_model_editor: Entity<TextEditor>,
    probe_state: ProbeUiState,
    validation_error: Option<String>,
    save_feedback: Option<String>,
    waiting_for_save: bool,
    save_baseline_error: Option<String>,
    save_baseline_auth_msg: Option<String>,
    last_session_revs: (u64, u64),
    last_transcript_rev: u64,
    last_unrelated_revs: (u64, u64, u64, u64, u64),
    last_app_auth_summaries: Vec<ProviderAuthSummary>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
    session_subscription: Subscription,
}

impl fmt::Debug for AuthModal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthModal")
            .field("required", &self.required)
            .field("selected_preset", &self.selected_preset)
            .field("selected_protocol", &self.selected_protocol)
            .field("probe_state", &self.probe_state)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<AuthModalEvent> for AuthModal {}

impl Focusable for AuthModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl AuthModal {
    /// Construct a provider credentials sub-panel bound to `app_state` and `session`.
    #[allow(clippy::too_many_lines)]
    pub fn new(
        app_state: Entity<AppState>,
        session: Entity<SessionViewModel>,
        initial_provider: Option<&str>,
        required: bool,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_id = initial_provider
            .map(normalize_provider_id)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let active = normalize_provider_id(&session.read(cx).model.provider_id);
                (!active.is_empty()).then_some(active)
            })
            .unwrap_or_else(|| "anthropic".to_owned());

        let (selected_preset, custom_id_init, preset_info) =
            if let Some(preset) = find_provider_preset(&initial_id) {
                (preset.id.to_owned(), String::new(), Some(preset))
            } else {
                ("custom".to_owned(), initial_id.clone(), None)
            };

        let existing_summary = Self::find_summary(&app_state, &session, &initial_id, cx);
        let initial_url = existing_summary
            .as_ref()
            .and_then(|s| s.base_url.clone())
            .or_else(|| preset_info.map(|p| p.default_base_url.to_owned()))
            .unwrap_or_default();
        let selected_protocol = existing_summary
            .as_ref()
            .and_then(|s| s.protocol)
            .or_else(|| preset_info.map(|p| p.default_protocol))
            .unwrap_or(WireProtocol::OpenAiChat);
        let api_key_placeholder = preset_info
            .map_or("API key (optional for local gateways)", |p| {
                p.api_key_placeholder
            });

        let custom_id_editor = cx.new(|cx| TextEditor::single_line("e.g. corporate-gateway", cx));
        if !custom_id_init.is_empty() {
            custom_id_editor.update(cx, |ed, cx| ed.set_text(custom_id_init, cx));
        }

        let base_url_editor =
            cx.new(|cx| TextEditor::single_line("https://api.example.com/v1", cx));
        if !initial_url.is_empty() {
            base_url_editor.update(cx, |ed, cx| ed.set_text(initial_url, cx));
        }

        let api_key_editor =
            cx.new(|cx| TextEditor::single_line(api_key_placeholder, cx).with_masked(true));
        let default_model_editor =
            cx.new(|cx| TextEditor::single_line("Optional model ID, e.g. qwen3-coder", cx));

        let last_app_auth_summaries = app_state.read(cx).auth_summaries.clone();
        let (last_session_revs, last_transcript_rev, last_unrelated_revs) = {
            let revs = session.read(cx).model.revisions;
            (
                (revs.config, revs.modals),
                revs.transcript,
                (
                    revs.streaming,
                    revs.git,
                    revs.changes,
                    revs.context,
                    revs.sidebar_meta,
                ),
            )
        };

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.observe(&app_state, |this, state, cx| {
            let next_summaries = &state.read(cx).auth_summaries;
            if *next_summaries == this.last_app_auth_summaries {
                return;
            }
            this.last_app_auth_summaries.clone_from(next_summaries);
            cx.notify();
        }));

        for editor in [
            &custom_id_editor,
            &base_url_editor,
            &api_key_editor,
            &default_model_editor,
        ] {
            subscriptions.push(
                cx.subscribe(
                    editor,
                    |this, _ed, event: &TextEditorEvent, cx| match event {
                        TextEditorEvent::Change(_) => {
                            this.validation_error = None;
                            cx.notify();
                        }
                        TextEditorEvent::Submit => {
                            this.save_and_connect(cx);
                        }
                        TextEditorEvent::Cancel => {
                            cx.emit(AuthModalEvent::Close);
                        }
                        _ => {}
                    },
                ),
            );
        }

        let session_subscription = Self::observe_session(&session, cx);

        Self {
            app_state,
            session,
            required,
            selected_preset,
            selected_protocol,
            custom_id_editor,
            base_url_editor,
            api_key_editor,
            default_model_editor,
            probe_state: ProbeUiState::Idle,
            validation_error: None,
            save_feedback: None,
            waiting_for_save: false,
            save_baseline_error: None,
            save_baseline_auth_msg: None,
            last_session_revs,
            last_transcript_rev,
            last_unrelated_revs,
            last_app_auth_summaries,
            focus_handle: cx.focus_handle(),
            _subscriptions: subscriptions,
            session_subscription,
        }
    }

    /// Rebind the panel to a newly active session's [`SessionViewModel`].
    pub fn set_session(&mut self, session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        self.session_subscription = Self::observe_session(&session, cx);
        {
            let revs = session.read(cx).model.revisions;
            self.last_session_revs = (revs.config, revs.modals);
            self.last_transcript_rev = revs.transcript;
            self.last_unrelated_revs = (
                revs.streaming,
                revs.git,
                revs.changes,
                revs.context,
                revs.sidebar_meta,
            );
        }
        self.waiting_for_save = false;
        self.save_baseline_error = None;
        self.save_baseline_auth_msg = None;
        self.session = session;
        cx.notify();
    }

    /// Focus the most relevant primary input field (API key or Base URL for custom/keyless).
    pub fn focus_primary_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        let is_keyless = self.selected_preset == "custom" || self.selected_preset == "ollama";
        if is_keyless {
            self.base_url_editor
                .update(cx, |ed, cx| ed.focus(window, cx));
        } else {
            self.api_key_editor
                .update(cx, |ed, cx| ed.focus(window, cx));
        }
    }

    /// Pre-select a provider by ID (maps aliases like `"google"` -> `"gemini"`, or `"custom"`).
    pub fn select_initial_provider(&mut self, provider_id: &str, cx: &mut Context<Self>) {
        let norm = normalize_provider_id(provider_id);
        if norm.is_empty() {
            return;
        }
        if let Some(preset) = find_provider_preset(&norm) {
            self.select_provider(preset.id, None, cx);
        } else {
            self.select_provider("custom", Some(&norm), cx);
        }
    }

    /// Currently selected provider preset identifier.
    pub fn selected_preset(&self) -> &str {
        &self.selected_preset
    }

    /// Whether any text editor inside this panel is actively composing IME preedit text.
    pub fn has_composing_editor(&self, cx: &App) -> bool {
        self.custom_id_editor.read(cx).is_composing()
            || self.base_url_editor.read(cx).is_composing()
            || self.api_key_editor.read(cx).is_composing()
            || self.default_model_editor.read(cx).is_composing()
    }

    /// Whether Escape / backdrop dismissal is currently allowed.
    pub fn is_dismissible(&self, cx: &App) -> bool {
        !self.required || self.session.read(cx).model.provider_ready
    }

    fn observe_session(session: &Entity<SessionViewModel>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(session, |this, session, cx| {
            let (
                next_revs,
                next_transcript_rev,
                next_unrelated_revs,
                probe_result,
                auth_msg,
                last_error,
            ) = {
                let model = &session.read(cx).model;
                let revs = model.revisions;
                let next_revs = (revs.config, revs.modals);
                let next_unrelated = (
                    revs.streaming,
                    revs.git,
                    revs.changes,
                    revs.context,
                    revs.sidebar_meta,
                );
                // Fast exit on streaming deltas & unrelated session updates when idle.
                if next_revs == this.last_session_revs
                    && (!this.waiting_for_save || revs.transcript == this.last_transcript_rev)
                {
                    this.last_unrelated_revs = next_unrelated;
                    return;
                }
                (
                    next_revs,
                    revs.transcript,
                    next_unrelated,
                    matches!(this.probe_state, ProbeUiState::Testing)
                        .then(|| model.last_probe_result.clone())
                        .flatten(),
                    this.waiting_for_save
                        .then(|| model.auth_status_message.clone())
                        .flatten(),
                    this.waiting_for_save
                        .then(|| model.last_error.clone())
                        .flatten(),
                )
            };

            let modals_changed = next_revs.1 != this.last_session_revs.1;
            let config_changed = next_revs.0 != this.last_session_revs.0;
            let unrelated_domain_changed = next_unrelated_revs != this.last_unrelated_revs;
            this.last_session_revs = next_revs;
            this.last_transcript_rev = next_transcript_rev;
            this.last_unrelated_revs = next_unrelated_revs;

            let mut changed = config_changed || modals_changed;

            if let Some(result) = probe_result {
                this.probe_state = match result {
                    Ok(msg) => ProbeUiState::Ok(msg),
                    Err(err) => ProbeUiState::Error(err),
                };
                changed = true;
            }

            if this.waiting_for_save {
                if modals_changed
                    && let Some(msg) = auth_msg
                    && this.save_baseline_auth_msg.as_deref() != Some(msg.as_str())
                {
                    this.save_feedback = Some(msg);
                    this.waiting_for_save = false;
                    this.save_baseline_error = None;
                    this.save_baseline_auth_msg = None;
                    this.api_key_editor.update(cx, |ed, cx| {
                        ed.clear(cx);
                        ed.set_masked(true, cx);
                    });
                    changed = true;
                } else if let Some(err) = last_error
                    && this.save_baseline_error.as_deref() != Some(err.as_str())
                {
                    if is_attributed_auth_error(&err, unrelated_domain_changed) {
                        this.validation_error = Some(err);
                        this.waiting_for_save = false;
                        this.save_baseline_error = None;
                        this.save_baseline_auth_msg = None;
                        changed = true;
                    } else {
                        // Ignore unrelated background errors (e.g. Git, Compaction, turn errors)
                        // and advance the baseline so the same error is not re-evaluated.
                        this.save_baseline_error = Some(err);
                    }
                }
            }

            if changed {
                cx.notify();
            }
        })
    }

    fn auth_summaries<'a>(&self, cx: &'a App) -> &'a [ProviderAuthSummary] {
        let from_app = &self.app_state.read(cx).auth_summaries;
        if from_app.is_empty() {
            &self.session.read(cx).model.configured_providers
        } else {
            from_app
        }
    }

    fn find_summary(
        app_state: &Entity<AppState>,
        session: &Entity<SessionViewModel>,
        provider_id: &str,
        cx: &App,
    ) -> Option<ProviderAuthSummary> {
        let norm = normalize_provider_id(provider_id);
        let summaries = if app_state.read(cx).auth_summaries.is_empty() {
            &session.read(cx).model.configured_providers
        } else {
            &app_state.read(cx).auth_summaries
        };
        summaries
            .iter()
            .find(|s| Self::provider_ids_match(&s.provider_id, &norm))
            .cloned()
    }

    fn provider_ids_match(a: &str, b: &str) -> bool {
        let left = normalize_provider_id(a);
        let right = normalize_provider_id(b);
        left == right
            || (left == "gemini" && right == "google")
            || (left == "google" && right == "gemini")
    }

    fn select_provider(
        &mut self,
        preset_id: &str,
        custom_id: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let preset_norm = normalize_provider_id(preset_id);
        self.selected_preset.clone_from(&preset_norm);
        self.probe_state = ProbeUiState::Idle;
        self.validation_error = None;
        self.save_feedback = None;
        self.session.update(cx, |session, _cx| {
            session.model.last_probe_result = None;
        });

        let lookup_id = custom_id
            .map(normalize_provider_id)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| preset_norm.clone());

        let existing = Self::find_summary(&self.app_state, &self.session, &lookup_id, cx);
        let preset = find_provider_preset(&preset_norm);

        let next_url = existing
            .as_ref()
            .and_then(|s| s.base_url.clone())
            .or_else(|| preset.map(|p| p.default_base_url.to_owned()))
            .unwrap_or_default();

        self.selected_protocol = existing
            .as_ref()
            .and_then(|s| s.protocol)
            .or_else(|| preset.map(|p| p.default_protocol))
            .unwrap_or(WireProtocol::OpenAiChat);

        let placeholder = preset.map_or("API key (optional for local gateways)", |p| {
            p.api_key_placeholder
        });

        self.base_url_editor
            .update(cx, |ed, cx| ed.set_text(next_url, cx));
        self.api_key_editor.update(cx, |ed, cx| {
            ed.set_placeholder(placeholder, cx);
            ed.clear(cx);
            ed.set_masked(true, cx);
        });
        if preset_norm == "custom" {
            let cid = custom_id.unwrap_or("");
            self.custom_id_editor
                .update(cx, |ed, cx| ed.set_text(cid, cx));
            self.default_model_editor.update(cx, TextEditor::clear);
        }

        cx.notify();
    }

    fn current_draft(&self, cx: &App) -> AuthFormDraft {
        let custom_provider_id = self.custom_id_editor.read(cx).text().to_owned();
        let target_id = if self.selected_preset == "custom" {
            let norm = normalize_provider_id(&custom_provider_id);
            if norm.is_empty() {
                "custom".to_owned()
            } else {
                norm
            }
        } else {
            self.selected_preset.clone()
        };
        let has_existing_credential = self
            .auth_summaries(cx)
            .iter()
            .any(|s| Self::provider_ids_match(&s.provider_id, &target_id));

        AuthFormDraft {
            preset_id: self.selected_preset.clone(),
            custom_provider_id,
            base_url: self.base_url_editor.read(cx).text().to_owned(),
            api_key: self.api_key_editor.read(cx).text().to_owned(),
            protocol: self.selected_protocol,
            default_model: self.default_model_editor.read(cx).text().to_owned(),
            has_existing_credential,
        }
    }

    fn test_connection(&mut self, cx: &mut Context<Self>) {
        let draft = self.current_draft(cx);
        match build_probe_provider_command(&draft) {
            Ok(cmd) => {
                self.validation_error = None;
                self.probe_state = ProbeUiState::Testing;
                self.session.update(cx, |session, _cx| {
                    session.model.last_probe_result = None;
                });
                cx.emit(AuthModalEvent::SendCommand(cmd));
                cx.notify();
            }
            Err(err) => {
                self.validation_error = Some(err);
                cx.notify();
            }
        }
    }

    fn save_and_connect(&mut self, cx: &mut Context<Self>) {
        let draft = self.current_draft(cx);
        match build_provider_auth_update(&draft) {
            Ok(update) => {
                self.validation_error = None;
                self.save_feedback = None;
                self.waiting_for_save = true;
                {
                    let model = &self.session.read(cx).model;
                    let revs = model.revisions;
                    self.save_baseline_error = model.last_error.clone();
                    self.save_baseline_auth_msg = model.auth_status_message.clone();
                    self.last_session_revs = (revs.config, revs.modals);
                    self.last_transcript_rev = revs.transcript;
                    self.last_unrelated_revs = (
                        revs.streaming,
                        revs.git,
                        revs.changes,
                        revs.context,
                        revs.sidebar_meta,
                    );
                }
                cx.emit(AuthModalEvent::SendCommand(UiCommand::SaveProviderAuth {
                    update,
                }));
                cx.notify();
            }
            Err(err) => {
                self.validation_error = Some(err);
                cx.notify();
            }
        }
    }

    fn request_remove_provider(&mut self, provider_id: String, cx: &mut Context<Self>) {
        self.validation_error = None;
        cx.emit(AuthModalEvent::RequestConfirm(
            ConfirmAction::RemoveProviderAuth { provider_id },
        ));
    }

    fn show_wire_protocol_selector(&self, cx: &App) -> bool {
        if self.selected_preset == "custom" {
            return true;
        }
        let Some(preset) = find_provider_preset(&self.selected_preset) else {
            return true;
        };
        let typed = self.base_url_editor.read(cx).text().trim();
        !typed.is_empty()
            && typed.trim_end_matches('/') != preset.default_base_url.trim_end_matches('/')
    }

    fn render_provider_pills(
        &self,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut row = div().flex().flex_wrap().gap(MedalTheme::space_1());
        for preset in PROVIDER_PRESETS {
            let is_active = self.selected_preset == preset.id;
            let preset_id = preset.id;
            row = row.child(
                chrome::interactive_pill(
                    SharedString::from(format!("auth-provider-pill-{preset_id}")),
                    preset.label,
                    BadgeTone::Accent,
                    is_active,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.select_provider(preset_id, None, cx);
                })),
            );
        }
        row
    }

    fn render_protocol_selector(
        &self,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mut pills = div().flex().flex_wrap().gap(MedalTheme::space_1());
        for &(protocol, label) in CUSTOM_PROTOCOLS {
            let is_active = self.selected_protocol == protocol;
            pills = pills.child(
                chrome::interactive_pill(
                    SharedString::from(format!("auth-protocol-{label}")),
                    label,
                    BadgeTone::Info,
                    is_active,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.selected_protocol = protocol;
                    this.probe_state = ProbeUiState::Idle;
                    cx.notify();
                })),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(MedalTheme::space_1())
            .child(field_label("Wire Protocol", theme))
            .child(pills)
    }

    fn render_probe_banner(&self, theme: &MedalTheme) -> Option<gpui::Div> {
        match &self.probe_state {
            ProbeUiState::Idle => None,
            ProbeUiState::Testing => Some(status_banner(
                "Testing",
                "Checking endpoint connectivity...",
                BadgeTone::Info,
                theme,
            )),
            ProbeUiState::Ok(summary) => Some(status_banner(
                "Connected",
                summary.clone(),
                BadgeTone::Success,
                theme,
            )),
            ProbeUiState::Error(err) => Some(status_banner(
                "Error",
                err.clone(),
                BadgeTone::Danger,
                theme,
            )),
        }
    }

    fn render_credentials_section(
        &self,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let summaries: Vec<ProviderAuthSummary> = self.auth_summaries(cx).to_vec();
        let mut section = div().flex().flex_col().gap(MedalTheme::space_2()).child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(field_label("Saved Credentials", theme))
                .child(chrome::badge(
                    format!("{}", summaries.len()),
                    BadgeTone::Neutral,
                    theme,
                )),
        );

        if summaries.is_empty() {
            return section.child(
                div()
                    .w_full()
                    .px(MedalTheme::space_3())
                    .py(MedalTheme::space_2())
                    .rounded(MedalTheme::radius_md())
                    .bg(theme.bg_canvas)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .child("No saved credentials yet."),
            );
        }

        let mut list = div().flex().flex_col().gap(MedalTheme::space_1());
        for summary in &summaries {
            list = list.child(Self::render_credential_row(summary, theme, cx));
        }
        section = section.child(list);
        section
    }

    fn render_credential_row(
        summary: &ProviderAuthSummary,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let pid_for_select = summary.provider_id.clone();
        let pid_for_remove = summary.provider_id.clone();
        let preset_match = find_provider_preset(&summary.provider_id).map(|p| p.id);

        let mut left = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .min_w_0()
            .flex_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(MedalTheme::space_2())
                    .child(chrome::badge(
                        summary.provider_id.clone(),
                        BadgeTone::Accent,
                        theme,
                    ))
                    .child(
                        div()
                            .font_family(MedalTheme::mono_font())
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_secondary)
                            .child(if summary.masked_secret.is_empty() {
                                "keyless".to_owned()
                            } else {
                                summary.masked_secret.clone()
                            }),
                    )
                    .when(summary.is_keychain, |el| {
                        el.child(chrome::badge("Keychain", BadgeTone::Info, theme))
                    }),
            );

        if let Some(url) = &summary.base_url {
            left = left.child(
                div()
                    .font_family(MedalTheme::mono_font())
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .truncate()
                    .child(url.clone()),
            );
        }

        div()
            .id(SharedString::from(format!(
                "auth-cred-row-{}",
                summary.provider_id
            )))
            .flex()
            .items_center()
            .justify_between()
            .gap(MedalTheme::space_2())
            .px(MedalTheme::space_3())
            .py(MedalTheme::space_2())
            .rounded(MedalTheme::radius_md())
            .bg(theme.bg_canvas)
            .border_1()
            .border_color(theme.border_subtle)
            .cursor_pointer()
            .hover(|s| s.bg(theme.bg_surface_hover))
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                if let Some(preset_id) = preset_match {
                    this.select_provider(preset_id, None, cx);
                } else {
                    this.select_provider("custom", Some(&pid_for_select), cx);
                }
            }))
            .child(left)
            .child(
                div()
                    .id(SharedString::from(format!(
                        "auth-remove-{}",
                        summary.provider_id
                    )))
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap(px(4.0))
                    .h(px(24.0))
                    .px(px(7.0))
                    .rounded(MedalTheme::radius_sm())
                    .text_size(MedalTheme::text_xs())
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.text_secondary)
                    .cursor_pointer()
                    .hover({
                        let hover_bg = theme.danger_subtle;
                        let hover_text = theme.danger;
                        move |s| s.bg(hover_bg).text_color(hover_text)
                    })
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        cx.stop_propagation();
                        this.request_remove_provider(pid_for_remove.clone(), cx);
                    }))
                    .child(icons::icon_xs(IconName::Trash2, theme.text_muted))
                    .child("Remove"),
            )
    }
}

impl Render for AuthModal {
    #[allow(clippy::too_many_lines)]
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
        let provider_ready = self.session.read(cx).model.provider_ready;
        let is_custom = self.selected_preset == "custom";
        let show_protocol = self.show_wire_protocol_selector(cx);
        let is_masked = self.api_key_editor.read(cx).is_masked();
        let preset_env_hint = find_provider_preset(&self.selected_preset)
            .map_or("CUSTOM_API_KEY", |p| p.env_var_hint);
        let is_testing = matches!(self.probe_state, ProbeUiState::Testing);

        let mut card = div()
            .id("auth-panel-card")
            .track_focus(&self.focus_handle)
            .flex()
            .flex_col()
            .gap(MedalTheme::space_3())
            .p(MedalTheme::space_3())
            .rounded(MedalTheme::radius_lg())
            .bg(theme.bg_input)
            .border_1()
            .border_color(theme.border_subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(MedalTheme::space_2())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_2())
                            .child(icons::icon_sm(IconName::Key, theme.accent))
                            .child(
                                div()
                                    .text_size(MedalTheme::text_sm())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.text_primary)
                                    .child("Providers & Credentials"),
                            )
                            .when(!provider_ready, |el| {
                                el.child(chrome::badge(
                                    "Setup Required",
                                    BadgeTone::Warning,
                                    &theme,
                                ))
                            }),
                    )
                    .child(
                        div()
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_muted)
                            .child("Stored in ~/.medal/auth.json"),
                    ),
            )
            .child(self.render_provider_pills(&theme, cx));

        if is_custom {
            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(MedalTheme::space_1())
                    .child(field_label("Provider ID", &theme))
                    .child(self.custom_id_editor.clone()),
            );
        }

        card = card.child(
            div()
                .flex()
                .flex_col()
                .gap(MedalTheme::space_1())
                .child(field_label("Base URL", &theme))
                .child(self.base_url_editor.clone()),
        );

        card = card.child(
            div()
                .flex()
                .flex_col()
                .gap(MedalTheme::space_1())
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(field_label("API Key", &theme))
                        .child(
                            div()
                                .font_family(MedalTheme::mono_font())
                                .text_size(MedalTheme::text_xs())
                                .text_color(theme.text_muted)
                                .child(preset_env_hint),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(MedalTheme::space_2())
                        .child(div().flex_1().min_w_0().child(self.api_key_editor.clone()))
                        .child(
                            div()
                                .id("auth-toggle-mask-btn")
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .justify_center()
                                .gap(px(5.0))
                                .h(px(30.0))
                                .px(px(10.0))
                                .rounded(MedalTheme::radius_md())
                                .bg(theme.bg_elevated)
                                .border_1()
                                .border_color(theme.border)
                                .text_size(MedalTheme::text_sm())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.text_primary)
                                .cursor_pointer()
                                .hover(move |s| {
                                    s.bg(theme.bg_surface_hover)
                                        .border_color(theme.border_strong)
                                })
                                .active(move |s| s.bg(theme.bg_surface_active))
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    this.api_key_editor.update(cx, |ed, cx| {
                                        ed.set_masked(!ed.is_masked(), cx);
                                    });
                                    cx.notify();
                                }))
                                .child(icons::icon_sm(
                                    if is_masked {
                                        IconName::Eye
                                    } else {
                                        IconName::EyeOff
                                    },
                                    theme.text_secondary,
                                ))
                                .child(if is_masked { "Show" } else { "Hide" }),
                        ),
                ),
        );

        if show_protocol {
            card = card.child(self.render_protocol_selector(&theme, cx));
        }

        if is_custom {
            card = card.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(MedalTheme::space_1())
                    .child(field_label("Default Model (Optional)", &theme))
                    .child(self.default_model_editor.clone()),
            );
        }

        card = card.child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(MedalTheme::space_2())
                .child(
                    chrome::button(
                        "auth-test-connection-btn",
                        if is_testing { "Testing..." } else { "Test" },
                        ButtonVariant::Secondary,
                        ButtonSize::Md,
                        &theme,
                    )
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        if !matches!(this.probe_state, ProbeUiState::Testing) {
                            this.test_connection(cx);
                        }
                    })),
                )
                .child(
                    chrome::button(
                        "auth-save-connect-btn",
                        "Save",
                        ButtonVariant::Primary,
                        ButtonSize::Md,
                        &theme,
                    )
                    .on_click(cx.listener(|this, _ev, _window, cx| this.save_and_connect(cx))),
                ),
        );

        if let Some(err) = &self.validation_error {
            card = card.child(status_banner(
                "Error",
                err.clone(),
                BadgeTone::Danger,
                &theme,
            ));
        }
        if let Some(banner) = self.render_probe_banner(&theme) {
            card = card.child(banner);
        }
        if let Some(msg) = &self.save_feedback {
            card = card.child(status_banner(
                "Saved",
                msg.clone(),
                BadgeTone::Success,
                &theme,
            ));
        }

        card = card
            .child(chrome::divider(&theme))
            .child(self.render_credentials_section(&theme, cx));

        card
    }
}

fn is_attributed_auth_error(error: &str, unrelated_domain_changed: bool) -> bool {
    let lower = error.to_ascii_lowercase();
    if lower.contains("provider credentials")
        || lower.contains("auth.json")
        || lower.contains("api key")
        || lower.contains("api_key")
        || lower.contains("credential")
    {
        return true;
    }
    if unrelated_domain_changed {
        return false;
    }
    // Reject obvious non-auth session notices even if they arrive via `BridgeEvent::Notice`.
    !(lower.starts_with("compaction failed")
        || lower.starts_with("code review failed")
        || lower.starts_with("git ")
        || lower.starts_with("failed to save runtime")
        || lower.starts_with("failed to update sandbox")
        || lower.starts_with("failed to save approval")
        || lower.starts_with("failed to add permission")
        || lower.starts_with("failed to remove permission")
        || lower.starts_with("session "))
}

fn field_label(label: &'static str, theme: &MedalTheme) -> gpui::Div {
    div()
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.text_secondary)
        .child(label)
}

fn status_banner(
    tag: &'static str,
    message: impl Into<SharedString>,
    tone: BadgeTone,
    theme: &MedalTheme,
) -> gpui::Div {
    let (bg, border, text_color, icon_name) = match tone {
        BadgeTone::Success => (
            theme.success_subtle,
            theme.success.opacity(0.4),
            theme.success,
            IconName::CheckCircle,
        ),
        BadgeTone::Danger => (
            theme.danger_subtle,
            theme.danger.opacity(0.4),
            theme.danger,
            IconName::XCircle,
        ),
        BadgeTone::Warning => (
            theme.warning_subtle,
            theme.warning.opacity(0.4),
            theme.warning,
            IconName::AlertTriangle,
        ),
        BadgeTone::Info => (
            theme.info_subtle,
            theme.info.opacity(0.4),
            theme.info,
            IconName::Info,
        ),
        BadgeTone::Accent => (
            theme.accent_subtle,
            theme.accent_border,
            theme.accent,
            IconName::Sparkles,
        ),
        BadgeTone::Neutral => (
            theme.bg_surface_active,
            theme.border,
            theme.text_secondary,
            IconName::Info,
        ),
    };

    div()
        .w_full()
        .flex()
        .items_center()
        .gap(MedalTheme::space_2())
        .px(MedalTheme::space_3())
        .py(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(bg)
        .border_1()
        .border_color(border)
        .child(icons::icon_sm(icon_name, text_color))
        .child(chrome::badge(tag, tone, theme))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(MedalTheme::text_xs())
                .text_color(text_color)
                .child(message.into()),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_auth_update_construction_for_official_ollama_and_custom_gateways() {
        let anthropic = build_provider_auth_update(&AuthFormDraft {
            preset_id: "anthropic".to_owned(),
            custom_provider_id: String::new(),
            base_url: "https://api.anthropic.com/".to_owned(),
            api_key: "  sk-ant-test-key  ".to_owned(),
            protocol: WireProtocol::AnthropicMessages,
            default_model: String::new(),
            has_existing_credential: false,
        })
        .expect("anthropic update");
        assert_eq!(anthropic.provider_id, "anthropic");
        assert_eq!(anthropic.api_key.as_deref(), Some("sk-ant-test-key"));
        assert_eq!(anthropic.base_url, None);
        assert_eq!(anthropic.protocol, None);
        assert!(!anthropic.is_custom);

        let missing_key = build_provider_auth_update(&AuthFormDraft {
            preset_id: "openai".to_owned(),
            custom_provider_id: String::new(),
            base_url: "https://api.openai.com/v1".to_owned(),
            api_key: "   ".to_owned(),
            protocol: WireProtocol::OpenAiResponses,
            default_model: String::new(),
            has_existing_credential: false,
        });
        assert!(missing_key.is_err());

        let ollama = build_provider_auth_update(&AuthFormDraft {
            preset_id: "ollama".to_owned(),
            custom_provider_id: String::new(),
            base_url: "http://127.0.0.1:11434".to_owned(),
            api_key: String::new(),
            protocol: WireProtocol::OllamaNative,
            default_model: String::new(),
            has_existing_credential: false,
        })
        .expect("ollama keyless update");
        assert_eq!(ollama.provider_id, "ollama");
        assert_eq!(ollama.api_key, None);
        assert_eq!(ollama.base_url.as_deref(), Some("http://127.0.0.1:11434"));
        assert_eq!(ollama.protocol, Some(WireProtocol::OllamaNative));
        assert!(ollama.is_custom);

        let bad_url = build_provider_auth_update(&AuthFormDraft {
            preset_id: "custom".to_owned(),
            custom_provider_id: "my-proxy".to_owned(),
            base_url: "ftp://invalid.local".to_owned(),
            api_key: "tok".to_owned(),
            protocol: WireProtocol::OpenAiChat,
            default_model: "qwen3".to_owned(),
            has_existing_credential: false,
        });
        assert!(bad_url.is_err());

        let custom = build_provider_auth_update(&AuthFormDraft {
            preset_id: "custom".to_owned(),
            custom_provider_id: "My-Gateway".to_owned(),
            base_url: "https://gateway.internal/v1".to_owned(),
            api_key: "secret-123".to_owned(),
            protocol: WireProtocol::OpenAiResponses,
            default_model: "gpt-custom".to_owned(),
            has_existing_credential: false,
        })
        .expect("custom gateway update");
        assert_eq!(custom.provider_id, "my-gateway");
        assert_eq!(custom.api_key.as_deref(), Some("secret-123"));
        assert_eq!(
            custom.base_url.as_deref(),
            Some("https://gateway.internal/v1")
        );
        assert_eq!(custom.protocol, Some(WireProtocol::OpenAiResponses));
        assert_eq!(custom.default_model.as_deref(), Some("gpt-custom"));
        assert!(custom.is_custom);

        let probe = build_probe_provider_command(&AuthFormDraft {
            preset_id: "custom".to_owned(),
            custom_provider_id: "local-vllm".to_owned(),
            base_url: "http://127.0.0.1:8000/v1".to_owned(),
            api_key: String::new(),
            protocol: WireProtocol::OpenAiChat,
            default_model: String::new(),
            has_existing_credential: false,
        })
        .expect("probe command");
        assert!(matches!(
            probe,
            UiCommand::ProbeProvider {
                provider_id,
                base_url: Some(url),
                api_key: None,
                protocol: Some(WireProtocol::OpenAiChat),
            } if provider_id == "local-vllm" && url == "http://127.0.0.1:8000/v1"
        ));
    }

    #[test]
    fn google_alias_maps_to_gemini_preset() {
        let preset = find_provider_preset("google").expect("google alias");
        assert_eq!(preset.id, "gemini");
        assert_eq!(preset.default_protocol, WireProtocol::GoogleGemini);
    }

    #[gpui::test]
    fn auth_modal_probe_lifecycle_and_save_emit_expected_commands(cx: &mut gpui::TestAppContext) {
        use std::cell::RefCell;
        use std::path::PathBuf;
        use std::rc::Rc;

        use crate::runtime::protocol::BridgeEvent;
        use crate::state::types::{DesktopPreferences, TabId};

        let events: Rc<RefCell<Vec<AuthModalEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = Rc::clone(&events);

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-auth"), cx)
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (modal, vcx) = cx.add_window_view(|window, cx| {
            let auth = AuthModal::new(app_clone, session_clone, Some("anthropic"), false, cx);
            let entity = cx.entity();
            cx.subscribe(&entity, move |_this, _emitter, ev: &AuthModalEvent, _cx| {
                events_clone.borrow_mut().push(ev.clone());
            })
            .detach();
            window.activate_window();
            auth
        });
        vcx.run_until_parked();

        modal.read_with(vcx, |m, cx| {
            assert!(m.api_key_editor.read(cx).is_masked());
            assert_eq!(
                m.base_url_editor.read(cx).text(),
                "https://api.anthropic.com"
            );
            assert!(!m.has_composing_editor(cx));
        });

        modal.update(vcx, |m, cx| {
            m.api_key_editor
                .update(cx, |ed, cx| ed.set_text("sk-ant-valid-123456", cx));
            m.test_connection(cx);
            assert_eq!(m.probe_state, ProbeUiState::Testing);
        });
        vcx.run_until_parked();

        session.update(vcx, |s, cx| {
            let _ = s.apply_event(
                BridgeEvent::ProbeFinished(Ok("200 OK (42ms)".to_owned())),
                cx,
            );
        });
        vcx.run_until_parked();

        modal.read_with(vcx, |m, _| {
            assert_eq!(m.probe_state, ProbeUiState::Ok("200 OK (42ms)".to_owned()));
        });

        modal.update(vcx, AuthModal::save_and_connect);
        vcx.run_until_parked();

        modal.update(vcx, |m, cx| {
            m.request_remove_provider("anthropic".to_owned(), cx);
        });
        vcx.run_until_parked();

        let captured = events.borrow();
        assert!(captured.iter().any(|ev| matches!(
            ev,
            AuthModalEvent::SendCommand(UiCommand::ProbeProvider { provider_id, .. })
                if provider_id == "anthropic"
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            AuthModalEvent::SendCommand(UiCommand::SaveProviderAuth { update })
                if update.provider_id == "anthropic"
                    && update.api_key.as_deref() == Some("sk-ant-valid-123456")
                    && update.base_url.is_none()
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            AuthModalEvent::RequestConfirm(ConfirmAction::RemoveProviderAuth { provider_id })
                if provider_id == "anthropic"
        )));
    }

    #[gpui::test]
    fn auth_modal_ignores_unrelated_errors_while_waiting_for_save_and_attributes_auth_errors(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::path::PathBuf;

        use crate::runtime::protocol::BridgeEvent;
        use crate::state::types::{DesktopPreferences, TabId};

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-auth-err"), cx)
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (modal, vcx) = cx.add_window_view(|window, cx| {
            let auth = AuthModal::new(app_clone, session_clone, Some("anthropic"), false, cx);
            window.activate_window();
            auth
        });
        vcx.run_until_parked();

        // Trigger a credential save so `waiting_for_save == true`.
        modal.update(vcx, |m, cx| {
            m.api_key_editor
                .update(cx, |ed, cx| ed.set_text("sk-ant-valid-999", cx));
            m.save_and_connect(cx);
            assert!(m.waiting_for_save);
        });

        // Unrelated background errors (compaction, code review, git branch) MUST NOT be
        // misattributed as auth validation errors.
        session.update(vcx, |vm, cx| {
            let _ = vm.apply_event(
                BridgeEvent::CompactionFinished(Err("context too small".to_owned())),
                cx,
            );
            let _ = vm.apply_event(
                BridgeEvent::CodeReviewFailed {
                    request_seq: 1,
                    error: "diff empty".to_owned(),
                },
                cx,
            );
        });
        vcx.run_until_parked();

        modal.read_with(vcx, |m, _| {
            assert!(
                m.waiting_for_save,
                "unrelated errors must keep waiting_for_save active"
            );
            assert_eq!(m.validation_error, None);
        });

        // An actual provider credential save error notice IS attributed cleanly.
        session.update(vcx, |vm, cx| {
            let _ = vm.apply_event(
                BridgeEvent::Notice {
                    text: "Failed to save provider credentials: permission denied".to_owned(),
                    is_error: true,
                },
                cx,
            );
        });
        vcx.run_until_parked();

        modal.read_with(vcx, |m, _| {
            assert!(!m.waiting_for_save);
            assert_eq!(
                m.validation_error.as_deref(),
                Some("Failed to save provider credentials: permission denied")
            );
        });
    }
}
