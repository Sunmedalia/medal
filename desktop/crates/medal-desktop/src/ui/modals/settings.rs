//! macOS split-sheet Settings modal: Appearance, Models & Providers, Approver, Sandbox,
//! Permissions, and Skills & Runtime.

use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, FontWeight,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render, ScrollHandle,
    ScrollStrategy, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    UniformListScrollHandle, Window, div, px, uniform_list,
};
use medal_app::auth::{normalize_provider_id, validate_http_url};
use medal_app::resume::{ResumeConfig, ResumeFileConfig};
use medal_app::sandbox::{SandboxPolicyConfig, SandboxPolicyUpdate, SandboxPreferences};
use medal_bootstrap::config::CustomModelConfig;
use medal_bootstrap::reviewer::{ApprovalConfig, Fallback, Reviewer, validate_profile_name};
use medal_core::{CacheTtl, PolicyAction, PolicyRule};
use medal_protocol::{CapabilityKind, PolicyMode, WireProtocol};

use crate::runtime::protocol::{
    ApproverProfileDraft, ApproverTestTarget, CatalogModelChoice, ConfigSnapshot,
    DefaultSettingsPatch, MemoryFileSummary, RuntimePreferencesPatch, SkillSummary, UiCommand,
};
use crate::state::types::{ConfirmAction, SettingsSection, ThemePreference};
use crate::state::{AppState, SessionViewModel};
use crate::theme::{MedalTheme, metrics};
use crate::ui::modals::auth::{AuthModal, AuthModalEvent};
use crate::ui::modals::model_picker::{filter_catalog_models, format_context_window};
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::{
    BadgeTone, ButtonSize, ButtonVariant, TextEditor, TextEditorEvent, chrome,
};

/// Backwards-compatible alias for [`SettingsSection`].
pub type SettingsTab = SettingsSection;

/// Selectable permission capability option in the Quick Add Rule form.
const CAPABILITY_OPTIONS: &[(Option<CapabilityKind>, &str, &str)] = &[
    (None, "Any (*)", "any"),
    (Some(CapabilityKind::Pure), "Pure", "pure"),
    (Some(CapabilityKind::FsRead), "FS Read", "fs-read"),
    (Some(CapabilityKind::FsWrite), "FS Write", "fs-write"),
    (
        Some(CapabilityKind::ProcessExec),
        "Process Exec",
        "process-exec",
    ),
    (Some(CapabilityKind::Network), "Network", "network"),
    (Some(CapabilityKind::McpExternal), "MCP", "mcp-external"),
    (Some(CapabilityKind::Subagent), "Subagent", "subagent"),
];

/// Default reasoning effort options in Models -> Defaults & Catalog.
const EFFORT_OPTIONS: &[(&str, &str)] = &[
    ("", "Auto"),
    ("off", "Off"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
    ("xhigh", "XHigh"),
    ("max", "Max"),
];

/// Selectable wire protocols for custom models (`[models.<id>]`).
const CUSTOM_MODEL_PROTOCOLS: &[(Option<WireProtocol>, &str, &str)] = &[
    (None, "Auto", "auto"),
    (Some(WireProtocol::OpenAiChat), "OpenAI Chat", "openai-chat"),
    (
        Some(WireProtocol::OpenAiResponses),
        "OpenAI Responses",
        "openai-responses",
    ),
    (
        Some(WireProtocol::AnthropicMessages),
        "Anthropic",
        "anthropic",
    ),
    (Some(WireProtocol::GoogleGemini), "Gemini", "gemini"),
    (Some(WireProtocol::OllamaNative), "Ollama", "ollama"),
];

/// Kind of delegated reviewer profile in Settings -> Approver.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ApproverKind {
    /// Universal CLI reviewer (`type = "cli"`).
    #[default]
    Cli,
    /// Medal model reviewer (`type = "agent"`).
    Agent,
    /// Raw JSON stdin/stdout hook (`type = "command"`).
    Command,
}

impl ApproverKind {
    /// All reviewer kinds in display order.
    pub const ALL: [Self; 3] = [Self::Cli, Self::Agent, Self::Command];

    /// Short pill label for the profile form.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Cli => "CLI",
            Self::Agent => "Agent",
            Self::Command => "Command",
        }
    }
}

/// Pure form input for creating or updating a `[models.<id>]` entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CustomModelDraft {
    /// Model identifier key under `[models.<id>]`.
    pub model_id: String,
    /// Optional provider ID override.
    pub provider: String,
    /// Optional wire protocol override.
    pub protocol: Option<WireProtocol>,
    /// Optional base URL override.
    pub base_url: String,
    /// Optional context window size in tokens.
    pub context_window: String,
    /// Optional max output tokens per step.
    pub max_output_tokens: String,
    /// Whether the model supports extended thinking.
    pub supports_thinking: bool,
    /// Whether multi-turn history should preserve `reasoning_content`.
    pub preserve_reasoning_content: bool,
}

/// Pure form input for creating a delegated reviewer profile.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApproverProfileForm {
    /// Reviewer adapter kind (`Cli`, `Agent`, or `Command`).
    pub kind: ApproverKind,
    /// Profile name under `[approval.providers.<name>]`.
    pub name: String,
    /// Executable name or path (`Cli` / `Command`).
    pub command: String,
    /// Space-separated / quoted argument string (`Cli` / `Command`).
    pub args: String,
    /// Comma- or whitespace-separated environment variable names (`Cli` / `Command`).
    pub pass_env: String,
    /// Optional path to extra instructions markdown (`Cli` / `Agent`).
    pub instructions_file: String,
    /// Provider ID (`Agent`).
    pub provider: String,
    /// Model ID (`Agent`).
    pub model: String,
}

/// Pure form input for top-level `[approval]` policy fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalPolicyDraft {
    /// Active approver name (`"human"` or saved profile name).
    pub active_provider: String,
    /// Timeout string in seconds (`1..=300`).
    pub timeout_secs: String,
    /// Fallback action on reviewer timeout.
    pub on_timeout: Fallback,
    /// Fallback action on reviewer error.
    pub on_error: Fallback,
    /// Fallback action when reviewer escalates.
    pub on_escalate: Fallback,
    /// Fallback action on restricted tool calls.
    pub on_restricted: Fallback,
}

/// Pure form input for Skills & Runtime preferences.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct RuntimePreferencesDraft {
    /// Enable Agent Skills discovery.
    pub load_skills: bool,
    /// Enable project memory discovery (`MEDAL.md` / `AGENTS.md` / `CLAUDE.md`).
    pub load_project_memory: bool,
    /// Require `read_file` before mutating existing files.
    pub strict_read_before_edit: bool,
    /// Run a synthesis step when hitting step/duration limits.
    pub synthesize_on_max_steps: bool,
    /// Max output tokens per step (empty clears override).
    pub max_tokens: String,
    /// Max steps per turn (empty or `0` = unlimited).
    pub max_turn_steps: String,
    /// Max steps per subagent (empty or `0` = unlimited).
    pub max_subagent_steps: String,
    /// Max provider retry attempts.
    pub max_provider_retries: String,
    /// Subagent timeout in seconds (empty or `0` = unlimited).
    pub subagent_timeout_secs: String,
    /// Session resume restoration flags.
    pub resume: ResumeConfig,
}

/// Pure form input for persisting `[sandbox_policy]` defaults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxDefaultsDraft {
    /// Allow writes inside `.git` (`.git/hooks` and `.git/config` stay locked).
    pub allow_git_write: bool,
    /// Include common developer build caches as writable.
    pub include_dev_caches: bool,
    /// Scrub sensitive secret env vars in sandboxed child processes.
    pub scrub_secrets: bool,
    /// Extra writable host directories.
    pub extra_writable_paths: Vec<String>,
    /// Host paths exempted from sensitive read denial.
    pub allow_read_paths: Vec<String>,
    /// Explicitly allowed Unix domain socket paths.
    pub allow_unix_sockets: Vec<String>,
}

/// Events emitted by [`SettingsModal`] toward [`super::ModalHostView`].
#[derive(Debug, Clone)]
pub enum SettingsModalEvent {
    /// Forward a [`UiCommand`] to the active tab's background `SessionBridge`.
    SendCommand(UiCommand),
    /// Persist and apply a new [`ThemePreference`].
    SetThemePreference(ThemePreference),
    /// Open a confirmation dialog for a destructive action (e.g. removing credentials).
    RequestConfirm(ConfirmAction),
    /// Dismiss the settings modal.
    Close,
}

/// Pure helper validating form fields and constructing a [`PolicyRule`].
pub fn build_permission_rule(
    action: PolicyAction,
    hard_deny: bool,
    capability: Option<CapabilityKind>,
    raw_tool_pattern: &str,
) -> Result<PolicyRule, String> {
    let tool_pattern = raw_tool_pattern.trim().to_owned();
    let tool_pattern = (!tool_pattern.is_empty() && tool_pattern != "*").then_some(tool_pattern);

    if capability.is_none() && tool_pattern.is_none() {
        return Err(
            "Wildcard capability '*' requires an explicit tool pattern (e.g. 'shell_*')."
                .to_owned(),
        );
    }

    let effective_hard_deny = action == PolicyAction::Deny && hard_deny;
    let action_slug = match action {
        PolicyAction::Allow => "allow",
        PolicyAction::Ask => "ask",
        PolicyAction::Deny if effective_hard_deny => "hard-deny",
        PolicyAction::Deny => "deny",
    };
    let cap_slug = capability_slug(capability);
    let id = match &tool_pattern {
        Some(pat) => {
            let safe_pat: String = pat
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect();
            format!("user-{action_slug}-{cap_slug}-{safe_pat}")
        }
        None => format!("user-{action_slug}-{cap_slug}"),
    };

    Ok(PolicyRule {
        id,
        tool_pattern,
        capability,
        action,
        hard_deny: effective_hard_deny,
        reason: Some("configured via Desktop Settings".to_owned()),
    })
}

/// Validate a [`CustomModelDraft`] and construct `(model_id, CustomModelConfig)`.
///
/// When `existing` is provided, preserves untouched advanced TOML fields (headers, proxy, timeouts).
pub fn build_custom_model_config(
    draft: &CustomModelDraft,
    existing: Option<&CustomModelConfig>,
) -> Result<(String, CustomModelConfig), String> {
    let model_id = draft.model_id.trim().to_owned();
    if model_id.is_empty() {
        return Err("Model ID is required.".to_owned());
    }

    let provider = {
        let norm = normalize_provider_id(&draft.provider);
        (!norm.is_empty()).then_some(norm)
    };
    let base_url = validate_http_url(Some(&draft.base_url)).map_err(|err| err.to_string())?;
    let context_window = parse_optional_positive_u64(&draft.context_window, "Context Window")?;
    let max_output_tokens =
        parse_optional_positive_u64(&draft.max_output_tokens, "Max Output Tokens")?;

    let mut cfg = existing.cloned().unwrap_or_default();
    cfg.provider = provider;
    cfg.protocol = draft.protocol;
    cfg.base_url = base_url;
    cfg.context_window = context_window;
    cfg.max_output_tokens = max_output_tokens;
    cfg.supports_thinking = if draft.supports_thinking {
        Some(true)
    } else if existing.is_some_and(|e| e.supports_thinking.is_some()) {
        Some(false)
    } else {
        None
    };
    cfg.preserve_reasoning_content = if draft.preserve_reasoning_content {
        Some(true)
    } else if existing.is_some_and(|e| e.preserve_reasoning_content.is_some()) {
        Some(false)
    } else {
        None
    };

    Ok((model_id, cfg))
}

/// Parse a CLI argument string supporting single quotes, double quotes, and backslash escapes.
pub fn parse_cli_args(raw: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some(q) => {
                if ch == q {
                    quote = None;
                } else if q == '"' && ch == '\\' {
                    if let Some(escaped) = chars.next() {
                        current.push(escaped);
                    } else {
                        return Err("Trailing backslash inside double-quoted argument.".to_owned());
                    }
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                '\\' => {
                    if let Some(escaped) = chars.next() {
                        current.push(escaped);
                        in_token = true;
                    } else {
                        return Err("Trailing backslash in arguments.".to_owned());
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                c => {
                    current.push(c);
                    in_token = true;
                }
            },
        }
    }

    if quote.is_some() {
        return Err("Unclosed quote in CLI arguments.".to_owned());
    }
    if in_token {
        args.push(current);
    }
    Ok(args)
}

/// Parse a comma- or whitespace-separated list of environment variable names.
pub fn parse_env_list(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for part in raw.split(|c: char| c == ',' || c.is_whitespace()) {
        let trimmed = part.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_owned());
        }
    }
    out
}

/// Validate an [`ApproverProfileForm`] and build an [`ApproverProfileDraft`].
pub fn build_approver_profile_draft(
    form: &ApproverProfileForm,
) -> Result<ApproverProfileDraft, String> {
    let name = form.name.trim().to_owned();
    validate_profile_name(&name).map_err(|err| err.to_string())?;

    let instructions_file = trimmed_non_empty(&form.instructions_file).map(PathBuf::from);
    match form.kind {
        ApproverKind::Cli => {
            let command = trimmed_non_empty(&form.command)
                .ok_or_else(|| "Command is required for a CLI reviewer.".to_owned())?;
            let args = parse_cli_args(&form.args)?;
            let pass_env = parse_env_list(&form.pass_env);
            Ok(ApproverProfileDraft::Cli {
                name,
                command: PathBuf::from(command),
                args,
                pass_env,
                instructions_file,
            })
        }
        ApproverKind::Agent => {
            let provider = normalize_provider_id(&form.provider);
            if provider.is_empty() {
                return Err("Provider is required for an Agent reviewer.".to_owned());
            }
            let model = trimmed_non_empty(&form.model)
                .ok_or_else(|| "Model ID is required for an Agent reviewer.".to_owned())?;
            Ok(ApproverProfileDraft::Agent {
                name,
                provider,
                model,
                instructions_file,
            })
        }
        ApproverKind::Command => {
            let command = trimmed_non_empty(&form.command)
                .ok_or_else(|| "Command path is required for a Command reviewer.".to_owned())?;
            let args = parse_cli_args(&form.args)?;
            let pass_env = parse_env_list(&form.pass_env);
            Ok(ApproverProfileDraft::Command {
                name,
                command: PathBuf::from(command),
                args,
                pass_env,
            })
        }
    }
}

/// Validate top-level [`ApprovalPolicyDraft`] fields against `base` and construct an [`ApprovalConfig`].
pub fn build_approval_config_update(
    base: &ApprovalConfig,
    draft: &ApprovalPolicyDraft,
) -> Result<ApprovalConfig, String> {
    let timeout_secs: u64 = draft
        .timeout_secs
        .trim()
        .parse()
        .map_err(|_| "Timeout must be an integer between 1 and 300 seconds.".to_owned())?;
    if !(1..=300).contains(&timeout_secs) {
        return Err("Timeout must be between 1 and 300 seconds.".to_owned());
    }

    let active = draft.active_provider.trim().to_owned();
    let provider = if active.is_empty() {
        "human".to_owned()
    } else {
        active
    };
    if provider != "human" && !base.providers.contains_key(&provider) {
        return Err(format!("Unknown approver profile '{provider}'."));
    }

    let mut next = base.clone();
    next.provider = provider;
    next.timeout_secs = timeout_secs;
    next.on_timeout = draft.on_timeout;
    next.on_error = draft.on_error;
    next.on_escalate = draft.on_escalate;
    next.on_restricted = draft.on_restricted;
    Ok(next)
}

/// Build a [`DefaultSettingsPatch`] from Models -> Defaults form values.
pub fn build_default_settings_patch(
    raw_provider: &str,
    raw_model: &str,
    effort: &str,
    cache_ttl: CacheTtl,
) -> DefaultSettingsPatch {
    DefaultSettingsPatch {
        provider: Some(normalize_provider_id(raw_provider)),
        model: Some(raw_model.trim().to_owned()),
        effort: Some(effort.trim().to_owned()),
        policy_mode: None,
        cache_ttl: Some(cache_ttl),
    }
}

/// Validate and build a [`RuntimePreferencesPatch`] from Skills & Runtime form values.
pub fn build_runtime_preferences_patch(
    draft: &RuntimePreferencesDraft,
) -> Result<RuntimePreferencesPatch, String> {
    let max_tokens = parse_optional_positive_u32(&draft.max_tokens, "Max Tokens")?;
    let max_turn_steps = parse_optional_limit_usize(&draft.max_turn_steps, "Max Turn Steps")?;
    let max_subagent_steps =
        parse_optional_limit_usize(&draft.max_subagent_steps, "Max Subagent Steps")?;
    let max_provider_retries = parse_u32_in_range(
        &draft.max_provider_retries,
        "Max Provider Retries",
        0,
        20,
        5,
    )?;
    let subagent_timeout_secs =
        parse_optional_subagent_timeout(&draft.subagent_timeout_secs, "Subagent Timeout")?;

    Ok(RuntimePreferencesPatch {
        load_skills: Some(draft.load_skills),
        load_project_memory: Some(draft.load_project_memory),
        strict_read_before_edit: Some(draft.strict_read_before_edit),
        synthesize_on_max_steps: Some(draft.synthesize_on_max_steps),
        max_tokens: Some(max_tokens),
        max_turn_steps: Some(max_turn_steps),
        max_subagent_steps: Some(max_subagent_steps),
        max_provider_retries: Some(max_provider_retries),
        subagent_timeout_secs: Some(subagent_timeout_secs),
        resume: Some(ResumeFileConfig {
            restore_model: Some(draft.resume.restore_model),
            restore_effort: Some(draft.resume.restore_effort),
            restore_mode: Some(draft.resume.restore_mode),
            restore_bypass_modes: Some(draft.resume.restore_bypass_modes),
        }),
        sandbox_policy: None,
    })
}

/// Build a persistent [`SandboxPolicyConfig`] preserving untouched TOML-only lists from `base`.
pub fn build_sandbox_policy_config(
    base: Option<&SandboxPreferences>,
    draft: &SandboxDefaultsDraft,
) -> SandboxPolicyConfig {
    let to_paths = |items: &[String]| -> Vec<PathBuf> {
        let mut out = Vec::new();
        for item in items {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                let pb = PathBuf::from(trimmed);
                if !out.contains(&pb) {
                    out.push(pb);
                }
            }
        }
        out
    };

    SandboxPolicyConfig {
        allow_git_write: Some(draft.allow_git_write),
        allow_loopback: Some(base.is_none_or(|b| b.allow_loopback)),
        include_dev_caches: Some(draft.include_dev_caches),
        scrub_secrets: Some(draft.scrub_secrets),
        extra_writable_paths: to_paths(&draft.extra_writable_paths),
        allow_read_paths: to_paths(&draft.allow_read_paths),
        allow_unix_sockets: to_paths(&draft.allow_unix_sockets),
        pass_env: base.map_or_else(Vec::new, |b| b.pass_env.clone()),
        extra_scrub_env: base.map_or_else(Vec::new, |b| b.extra_scrub_env.clone()),
        allowed_domains: base.map_or_else(Vec::new, |b| b.allowed_domains.clone()),
    }
}

fn trimmed_non_empty(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn parse_optional_positive_u64(raw: &str, label: &str) -> Result<Option<u64>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let val: u64 = trimmed
        .parse()
        .map_err(|_| format!("{label} must be a positive integer."))?;
    if val == 0 {
        return Err(format!("{label} must be greater than 0."));
    }
    Ok(Some(val))
}

fn parse_optional_positive_u32(raw: &str, label: &str) -> Result<Option<u32>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let val: u32 = trimmed
        .parse()
        .map_err(|_| format!("{label} must be a positive integer."))?;
    if val == 0 {
        return Err(format!("{label} must be greater than 0."));
    }
    Ok(Some(val))
}

fn parse_optional_limit_usize(raw: &str, label: &str) -> Result<Option<usize>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let val: usize = trimmed
        .parse()
        .map_err(|_| format!("{label} must be a non-negative integer (0 = unlimited)."))?;
    Ok((val > 0).then_some(val))
}

fn parse_optional_subagent_timeout(raw: &str, label: &str) -> Result<Option<u64>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let val: u64 = trimmed
        .parse()
        .map_err(|_| format!("{label} must be a non-negative integer (0 = unlimited)."))?;
    Ok(Some(val))
}

fn parse_u32_in_range(
    raw: &str,
    label: &str,
    min: u32,
    max: u32,
    default: u32,
) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(default);
    }
    let val: u32 = trimmed
        .parse()
        .map_err(|_| format!("{label} must be an integer between {min} and {max}."))?;
    if !(min..=max).contains(&val) {
        return Err(format!("{label} must be between {min} and {max}."));
    }
    Ok(val)
}

const fn capability_slug(capability: Option<CapabilityKind>) -> &'static str {
    match capability {
        None => "any",
        Some(CapabilityKind::Pure) => "pure",
        Some(CapabilityKind::FsRead) => "fs-read",
        Some(CapabilityKind::FsWrite) => "fs-write",
        Some(CapabilityKind::ProcessExec) => "process-exec",
        Some(CapabilityKind::Network) => "network",
        Some(CapabilityKind::McpExternal) => "mcp-external",
        Some(CapabilityKind::Subagent) => "subagent",
        Some(_) => "other",
    }
}

const fn capability_display_label(capability: Option<CapabilityKind>) -> &'static str {
    match capability {
        None => "*",
        Some(CapabilityKind::Pure) => "pure",
        Some(CapabilityKind::FsRead) => "fs_read",
        Some(CapabilityKind::FsWrite) => "fs_write",
        Some(CapabilityKind::ProcessExec) => "process_exec",
        Some(CapabilityKind::Network) => "network",
        Some(CapabilityKind::McpExternal) => "mcp_external",
        Some(CapabilityKind::Subagent) => "subagent",
        Some(_) => "other",
    }
}

const fn wire_protocol_label(protocol: WireProtocol) -> &'static str {
    match protocol {
        WireProtocol::AnthropicMessages => "Anthropic",
        WireProtocol::OpenAiResponses => "OpenAI Responses",
        WireProtocol::OpenAiChat => "OpenAI Chat",
        WireProtocol::GoogleGemini => "Gemini",
        WireProtocol::OllamaNative => "Ollama",
        _ => "Custom",
    }
}

const fn section_heading(section: SettingsSection) -> &'static str {
    match section {
        SettingsSection::Appearance => "Appearance",
        SettingsSection::Models => "Models & Providers",
        SettingsSection::Approver => "Approver",
        SettingsSection::Sandbox => "Sandbox",
        SettingsSection::Permissions => "Permissions",
        SettingsSection::Runtime => "Skills & Runtime",
    }
}

const fn section_rail_label(section: SettingsSection) -> &'static str {
    match section {
        SettingsSection::Appearance => "Appearance",
        SettingsSection::Models => "Models",
        SettingsSection::Approver => "Approver",
        SettingsSection::Sandbox => "Sandbox",
        SettingsSection::Permissions => "Permissions",
        SettingsSection::Runtime => "Skills & Runtime",
    }
}

const fn section_rail_icon(section: SettingsSection) -> IconName {
    match section {
        SettingsSection::Appearance => IconName::Palette,
        SettingsSection::Models => IconName::Cpu,
        SettingsSection::Approver => IconName::ShieldCheck,
        SettingsSection::Sandbox => IconName::Shield,
        SettingsSection::Permissions => IconName::Lock,
        SettingsSection::Runtime => IconName::SlidersHorizontal,
    }
}

const fn theme_preference_icon(pref: ThemePreference) -> IconName {
    match pref {
        ThemePreference::System => IconName::Monitor,
        ThemePreference::Dark => IconName::Moon,
        ThemePreference::Light => IconName::Sun,
    }
}

/// Per-section snapshot fingerprints used to detect external [`ConfigSnapshot`] changes without
/// clobbering unsaved in-progress edits in unrelated sections.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DefaultsSyncKey {
    default_provider: Option<String>,
    default_model: Option<String>,
    default_effort: Option<String>,
    cache_ttl: CacheTtl,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
struct RuntimeSyncKey {
    load_skills: bool,
    load_project_memory: bool,
    strict_read_before_edit: bool,
    synthesize_on_max_steps: bool,
    saved_max_tokens: Option<u32>,
    max_turn_steps: Option<usize>,
    max_subagent_steps: Option<usize>,
    max_provider_retries: u32,
    saved_subagent_timeout_secs: Option<u64>,
    resume: ResumeConfig,
}

struct RuntimeEditorTexts {
    max_tokens: String,
    max_turn_steps: String,
    max_subagent_steps: String,
    max_provider_retries: String,
    subagent_timeout: String,
}

/// Fixed outer row height (logical px) for the virtualized Enabled Models list in Settings.
const SETTINGS_MODEL_ROW_HEIGHT_PX: f32 = 46.0;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum EnabledModelFilter {
    #[default]
    All,
    Ready,
    Enabled,
}

impl EnabledModelFilter {
    const ALL: [Self; 3] = [Self::All, Self::Ready, Self::Enabled];

    const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Ready => "Configured",
            Self::Enabled => "Enabled",
        }
    }

    const fn slug(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Ready => "ready",
            Self::Enabled => "enabled",
        }
    }
}

fn infer_custom_model_provider(model_id: &str) -> &'static str {
    let lower = model_id.to_ascii_lowercase();
    if lower.starts_with("claude") || lower.starts_with("opus") || lower.starts_with("sonnet") {
        "anthropic"
    } else if lower.starts_with("gpt-") || lower.starts_with("o3") || lower.starts_with("o4") {
        "openai"
    } else if lower.contains("deepseek") {
        "deepseek"
    } else if lower.starts_with("gemini") {
        "google"
    } else {
        "openai-compatible"
    }
}

/// Resolve `(qualified_id, provider_id, model_id)` for a custom `[models.<id>]` entry using the
/// same precedence and provider-inference rules as `medal_bootstrap::config::build_effective_catalog_entry`.
fn canonical_custom_model_id(
    id: &str,
    provider: Option<&str>,
    catalog: &[CatalogModelChoice],
) -> (String, String, String) {
    let trimmed_id = id.trim();
    if let Some(explicit_provider) = provider
        .map(normalize_provider_id)
        .filter(|p| !p.is_empty())
    {
        return (
            format!("{explicit_provider}/{trimmed_id}"),
            explicit_provider,
            trimmed_id.to_owned(),
        );
    }
    if let Some(choice) = catalog
        .iter()
        .find(|c| c.qualified_id() == trimmed_id)
        .or_else(|| catalog.iter().find(|c| c.model_id == trimmed_id))
    {
        return (
            choice.qualified_id(),
            choice.provider_id.clone(),
            choice.model_id.clone(),
        );
    }
    let inferred = infer_custom_model_provider(trimmed_id).to_owned();
    (
        format!("{inferred}/{trimmed_id}"),
        inferred,
        trimmed_id.to_owned(),
    )
}

#[derive(Debug, Clone)]
enum EnabledModelEntry {
    Catalog(usize),
    Extra {
        qualified_id: String,
        provider_id: String,
        model_id: String,
        context_window: Option<u64>,
        supports_thinking: bool,
        auth_ready: bool,
    },
}

/// Lazily created subviews and text editors for the Models & Providers section.
struct ModelsSectionEditors {
    auth_panel: Entity<AuthModal>,
    enabled_model_search_editor: Entity<TextEditor>,
    default_provider_editor: Entity<TextEditor>,
    default_model_editor: Entity<TextEditor>,
    custom_model_id_editor: Entity<TextEditor>,
    custom_model_provider_editor: Entity<TextEditor>,
    custom_model_base_url_editor: Entity<TextEditor>,
    custom_model_context_editor: Entity<TextEditor>,
    custom_model_max_out_editor: Entity<TextEditor>,
    _subscriptions: Vec<Subscription>,
}

/// Lazily created text editors for the Approver section.
struct ApproverSectionEditors {
    timeout_editor: Entity<TextEditor>,
    name_editor: Entity<TextEditor>,
    command_editor: Entity<TextEditor>,
    args_editor: Entity<TextEditor>,
    pass_env_editor: Entity<TextEditor>,
    instructions_editor: Entity<TextEditor>,
    agent_provider_editor: Entity<TextEditor>,
    agent_model_editor: Entity<TextEditor>,
    _subscriptions: Vec<Subscription>,
}

/// Lazily created text editors for the Sandbox section.
struct SandboxSectionEditors {
    writable_path_editor: Entity<TextEditor>,
    read_path_editor: Entity<TextEditor>,
    socket_path_editor: Entity<TextEditor>,
    _subscriptions: Vec<Subscription>,
}

/// Lazily created text editors for the Permissions section.
struct PermissionsSectionEditors {
    rule_pattern_editor: Entity<TextEditor>,
    remove_selector_editor: Entity<TextEditor>,
    _subscriptions: Vec<Subscription>,
}

/// Lazily created text editors for the Skills & Runtime section.
struct RuntimeSectionEditors {
    max_tokens_editor: Entity<TextEditor>,
    max_turn_steps_editor: Entity<TextEditor>,
    max_subagent_steps_editor: Entity<TextEditor>,
    max_provider_retries_editor: Entity<TextEditor>,
    subagent_timeout_editor: Entity<TextEditor>,
    _subscriptions: Vec<Subscription>,
}

/// Native macOS split-sheet Settings configuration center.
#[allow(clippy::struct_excessive_bools)]
pub struct SettingsModal {
    app_state: Entity<AppState>,
    session: Entity<SessionViewModel>,
    active_section: SettingsSection,
    last_app_section: SettingsSection,
    last_prefs_rev: u64,
    last_app_catalog: Arc<Vec<CatalogModelChoice>>,
    last_session_revs: (u64, u64),
    last_policy_mode: PolicyMode,
    last_sandbox_enabled: bool,
    last_transcript_rev: u64,
    pending_initial_provider: Option<String>,
    hydrated_defaults_key: Option<DefaultsSyncKey>,
    hydrated_approval_key: Option<ApprovalConfig>,
    hydrated_sandbox_key: Option<SandboxPreferences>,
    hydrated_runtime_key: Option<RuntimeSyncKey>,
    last_seen_error_seq: u64,
    awaiting_command_result: bool,

    // Lazily allocated per-section editor containers
    models_editors: Option<ModelsSectionEditors>,
    approver_editors: Option<ApproverSectionEditors>,
    sandbox_editors: Option<SandboxSectionEditors>,
    permissions_editors: Option<PermissionsSectionEditors>,
    runtime_editors: Option<RuntimeSectionEditors>,

    // Models -> Enabled Models list
    enabled_models_query: String,
    enabled_models_filter: EnabledModelFilter,
    enabled_models_scroll: UniformListScrollHandle,
    cached_enabled_catalog: Arc<Vec<CatalogModelChoice>>,
    cached_enabled_query: String,
    cached_enabled_filter: EnabledModelFilter,
    cached_enabled_config_rev: u64,
    cached_enabled_prefs_rev: u64,
    cached_enabled_entries: Vec<EnabledModelEntry>,
    enabled_models_cache_ready: bool,

    // Models -> Defaults & Catalog
    default_effort: String,
    default_cache_ttl: CacheTtl,
    models_syncing: bool,

    // Models -> Custom Models ([models.<id>])
    editing_custom_model_id: Option<String>,
    custom_model_protocol: Option<WireProtocol>,
    custom_model_thinking: bool,
    custom_model_preserve_reasoning: bool,

    // Approver -> Top-level policy & Add Profile form
    approver_active: String,
    approver_on_timeout: Fallback,
    approver_on_error: Fallback,
    approver_on_escalate: Fallback,
    approver_on_restricted: Fallback,
    approver_form_kind: ApproverKind,
    approver_testing: bool,

    // Sandbox Policy controls (hydrated from ConfigSnapshot::sandbox_prefs)
    git_write_enabled: bool,
    include_dev_caches: bool,
    scrub_secrets: bool,
    sandbox_dirty: bool,
    session_writable_paths: Vec<String>,
    session_read_paths: Vec<String>,
    session_sockets: Vec<String>,

    // Permissions form controls
    rule_action: PolicyAction,
    rule_hard_deny: bool,
    rule_capability: Option<CapabilityKind>,

    // Skills & Runtime controls (hydrated from ConfigSnapshot::runtime)
    runtime_load_skills: bool,
    runtime_load_project_memory: bool,
    runtime_strict_read_before_edit: bool,
    runtime_synthesize_on_max_steps: bool,
    runtime_resume: ResumeConfig,

    feedback: Option<(String, bool)>,
    scroll_handle: ScrollHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
    session_subscription: Subscription,
}

impl fmt::Debug for SettingsModal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SettingsModal")
            .field("active_section", &self.active_section)
            .field("git_write_enabled", &self.git_write_enabled)
            .field("rule_action", &self.rule_action)
            .field("rule_capability", &self.rule_capability)
            .field("approver_active", &self.approver_active)
            .field("approver_form_kind", &self.approver_form_kind)
            .finish_non_exhaustive()
    }
}

impl EventEmitter<SettingsModalEvent> for SettingsModal {}

impl Focusable for SettingsModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsModal {
    /// Construct a new [`SettingsModal`] opened on `app_state.settings_section`.
    pub fn new(
        app_state: Entity<AppState>,
        session: Entity<SessionViewModel>,
        cx: &mut Context<Self>,
    ) -> Self {
        let initial_section = app_state.read(cx).settings_section;
        Self::new_for_section(app_state, session, initial_section, None, cx)
    }

    /// Construct a new [`SettingsModal`] opened on `initial_section` with an optional pre-selected
    /// provider inside the embedded Providers & Credentials sub-panel.
    #[allow(clippy::too_many_lines)]
    pub fn new_for_section(
        app_state: Entity<AppState>,
        session: Entity<SessionViewModel>,
        initial_section: SettingsSection,
        initial_provider: Option<&str>,
        cx: &mut Context<Self>,
    ) -> Self {
        let (last_app_section, last_prefs_rev, last_app_catalog) = {
            let st = app_state.read(cx);
            (
                st.settings_section,
                st.prefs_rev,
                Arc::clone(&st.catalog_models),
            )
        };
        let (
            last_session_revs,
            last_policy_mode,
            last_sandbox_enabled,
            last_transcript_rev,
            last_seen_error_seq,
        ) = {
            let vm = session.read(cx);
            let revs = vm.revisions();
            (
                (revs.config, revs.modals),
                vm.model.policy_mode,
                vm.model.sandbox_enabled,
                revs.transcript,
                vm.model.error_seq,
            )
        };

        let app_subscription = cx.observe(&app_state, |this, state, cx| {
            let (desired, prefs_rev, catalog_changed, needs_fallback_sync) = {
                let st = state.read(cx);
                let cat_changed = !Arc::ptr_eq(&this.last_app_catalog, &st.catalog_models);
                let fallback_sync = st.config_snapshot.is_some()
                    && this.session.read(cx).model.config_snapshot.is_none();
                (
                    st.settings_section,
                    st.prefs_rev,
                    cat_changed,
                    fallback_sync,
                )
            };

            let mut should_notify = false;
            if desired != this.last_app_section {
                this.last_app_section = desired;
                if this.active_section != desired {
                    this.active_section = desired;
                    this.scroll_handle.set_offset(gpui::Point::default());
                    this.feedback = None;
                    this.ensure_section_editors(desired, cx);
                }
                should_notify = true;
            }
            if prefs_rev != this.last_prefs_rev {
                this.last_prefs_rev = prefs_rev;
                should_notify = true;
            }
            if catalog_changed {
                this.last_app_catalog = Arc::clone(&state.read(cx).catalog_models);
                should_notify = true;
            }
            if (catalog_changed || needs_fallback_sync) && this.sync_from_snapshot(cx) {
                should_notify = true;
            }
            if should_notify {
                cx.notify();
            }
        });

        let session_subscription = Self::observe_session(&session, cx);

        let mut modal = Self {
            app_state,
            session,
            active_section: initial_section,
            last_app_section,
            last_prefs_rev,
            last_app_catalog,
            last_session_revs,
            last_policy_mode,
            last_sandbox_enabled,
            last_transcript_rev,
            pending_initial_provider: initial_provider.map(str::to_owned),
            hydrated_defaults_key: None,
            hydrated_approval_key: None,
            hydrated_sandbox_key: None,
            hydrated_runtime_key: None,
            last_seen_error_seq,
            awaiting_command_result: false,
            models_editors: None,
            approver_editors: None,
            sandbox_editors: None,
            permissions_editors: None,
            runtime_editors: None,
            enabled_models_query: String::new(),
            enabled_models_filter: EnabledModelFilter::All,
            enabled_models_scroll: UniformListScrollHandle::new(),
            cached_enabled_catalog: Arc::new(Vec::new()),
            cached_enabled_query: String::new(),
            cached_enabled_filter: EnabledModelFilter::All,
            cached_enabled_config_rev: 0,
            cached_enabled_prefs_rev: 0,
            cached_enabled_entries: Vec::new(),
            enabled_models_cache_ready: false,
            default_effort: String::new(),
            default_cache_ttl: CacheTtl::Standard,
            models_syncing: false,
            editing_custom_model_id: None,
            custom_model_protocol: None,
            custom_model_thinking: false,
            custom_model_preserve_reasoning: false,
            approver_active: "human".to_owned(),
            approver_on_timeout: Fallback::Deny,
            approver_on_error: Fallback::Deny,
            approver_on_escalate: Fallback::Deny,
            approver_on_restricted: Fallback::Deny,
            approver_form_kind: ApproverKind::Cli,
            approver_testing: false,
            git_write_enabled: false,
            include_dev_caches: true,
            scrub_secrets: true,
            sandbox_dirty: false,
            session_writable_paths: Vec::new(),
            session_read_paths: Vec::new(),
            session_sockets: Vec::new(),
            rule_action: PolicyAction::Allow,
            rule_hard_deny: false,
            rule_capability: Some(CapabilityKind::FsWrite),
            runtime_load_skills: true,
            runtime_load_project_memory: true,
            runtime_strict_read_before_edit: true,
            runtime_synthesize_on_max_steps: true,
            runtime_resume: ResumeConfig::default(),
            feedback: None,
            scroll_handle: ScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![app_subscription],
            session_subscription,
        };
        modal.sync_from_snapshot(cx);
        modal.ensure_section_editors(initial_section, cx);
        modal
    }

    /// Rebind the modal and embedded panels to a newly active session's [`SessionViewModel`].
    pub fn set_session(&mut self, session: Entity<SessionViewModel>, cx: &mut Context<Self>) {
        self.session_subscription = Self::observe_session(&session, cx);
        let (revs_tuple, policy_mode, sandbox_enabled, transcript_rev, error_seq) = {
            let vm = session.read(cx);
            let revs = vm.revisions();
            (
                (revs.config, revs.modals),
                vm.model.policy_mode,
                vm.model.sandbox_enabled,
                revs.transcript,
                vm.model.error_seq,
            )
        };
        self.last_session_revs = revs_tuple;
        self.last_policy_mode = policy_mode;
        self.last_sandbox_enabled = sandbox_enabled;
        self.last_transcript_rev = transcript_rev;
        self.last_seen_error_seq = error_seq;
        self.session = session.clone();
        if let Some(models) = &self.models_editors {
            models
                .auth_panel
                .update(cx, |panel, cx| panel.set_session(session, cx));
        }
        self.models_syncing = false;
        self.approver_testing = false;
        self.awaiting_command_result = false;
        self.sandbox_dirty = false;
        self.hydrated_defaults_key = None;
        self.hydrated_approval_key = None;
        self.hydrated_sandbox_key = None;
        self.hydrated_runtime_key = None;
        self.sync_from_snapshot(cx);
        cx.notify();
    }

    /// Move keyboard focus to this modal (or into provider input when opened on Models).
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle);
        cx.notify();
    }

    /// Active [`SettingsSection`] currently displayed in the split sheet.
    pub const fn active_section(&self) -> SettingsSection {
        self.active_section
    }

    /// Switch the active [`SettingsSection`] and synchronize [`AppState::settings_section`].
    pub fn select_section(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        self.ensure_section_editors(section, cx);
        if self.active_section != section {
            self.active_section = section;
            self.last_app_section = section;
            self.feedback = None;
            self.scroll_handle.set_offset(gpui::Point::default());
            self.app_state.update(cx, |state, cx| {
                state.set_settings_section(section, cx);
            });
            cx.notify();
        }
    }

    /// Backwards-compatible alias for [`Self::select_section`].
    pub fn select_tab(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        self.select_section(tab, cx);
    }

    /// Pre-select a provider inside the embedded Providers & Credentials sub-panel.
    pub fn select_provider(&mut self, provider_id: &str, cx: &mut Context<Self>) {
        self.pending_initial_provider = Some(provider_id.to_owned());
        if let Some(models) = &self.models_editors {
            models.auth_panel.update(cx, |panel, cx| {
                panel.select_initial_provider(provider_id, cx);
            });
        }
    }

    /// Borrow the embedded [`AuthModal`] panel entity when the Models section has been initialized.
    pub fn auth_panel(&self) -> Option<&Entity<AuthModal>> {
        self.models_editors.as_ref().map(|m| &m.auth_panel)
    }

    /// Number of lazily allocated [`TextEditor`] entities currently instantiated across sections.
    pub const fn initialized_editor_count(&self) -> usize {
        let mut count = 0;
        if self.models_editors.is_some() {
            count += 8;
        }
        if self.approver_editors.is_some() {
            count += 8;
        }
        if self.sandbox_editors.is_some() {
            count += 3;
        }
        if self.permissions_editors.is_some() {
            count += 2;
        }
        if self.runtime_editors.is_some() {
            count += 5;
        }
        count
    }

    /// Whether any initialized text editor inside Settings (including embedded Providers) is
    /// actively composing macOS CJK IME preedit text.
    pub fn has_composing_editor(&self, cx: &App) -> bool {
        if let Some(m) = &self.models_editors
            && (m.auth_panel.read(cx).has_composing_editor(cx)
                || [
                    &m.enabled_model_search_editor,
                    &m.default_provider_editor,
                    &m.default_model_editor,
                    &m.custom_model_id_editor,
                    &m.custom_model_provider_editor,
                    &m.custom_model_base_url_editor,
                    &m.custom_model_context_editor,
                    &m.custom_model_max_out_editor,
                ]
                .into_iter()
                .any(|ed| ed.read(cx).is_composing()))
        {
            return true;
        }
        if let Some(a) = &self.approver_editors
            && [
                &a.timeout_editor,
                &a.name_editor,
                &a.command_editor,
                &a.args_editor,
                &a.pass_env_editor,
                &a.instructions_editor,
                &a.agent_provider_editor,
                &a.agent_model_editor,
            ]
            .into_iter()
            .any(|ed| ed.read(cx).is_composing())
        {
            return true;
        }
        if let Some(s) = &self.sandbox_editors
            && [
                &s.writable_path_editor,
                &s.read_path_editor,
                &s.socket_path_editor,
            ]
            .into_iter()
            .any(|ed| ed.read(cx).is_composing())
        {
            return true;
        }
        if let Some(p) = &self.permissions_editors
            && [&p.rule_pattern_editor, &p.remove_selector_editor]
                .into_iter()
                .any(|ed| ed.read(cx).is_composing())
        {
            return true;
        }
        if let Some(r) = &self.runtime_editors
            && [
                &r.max_tokens_editor,
                &r.max_turn_steps_editor,
                &r.max_subagent_steps_editor,
                &r.max_provider_retries_editor,
                &r.subagent_timeout_editor,
            ]
            .into_iter()
            .any(|ed| ed.read(cx).is_composing())
        {
            return true;
        }
        false
    }

    fn ensure_section_editors(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        match section {
            SettingsSection::Appearance => {}
            SettingsSection::Models => self.ensure_models_editors(cx),
            SettingsSection::Approver => self.ensure_approver_editors(cx),
            SettingsSection::Sandbox => self.ensure_sandbox_editors(cx),
            SettingsSection::Permissions => self.ensure_permissions_editors(cx),
            SettingsSection::Runtime => self.ensure_runtime_editors(cx),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn ensure_models_editors(&mut self, cx: &mut Context<Self>) {
        if self.models_editors.is_some() {
            return;
        }
        let (def_provider, def_model) = self.config_snapshot(cx).map_or_else(
            || (String::new(), String::new()),
            |snap| {
                (
                    snap.runtime.default_provider.clone().unwrap_or_default(),
                    snap.runtime.default_model.clone().unwrap_or_default(),
                )
            },
        );
        let app_for_auth = self.app_state.clone();
        let session_for_auth = self.session.clone();
        let initial_provider = self.pending_initial_provider.clone();
        let auth_panel = cx.new(|cx| {
            AuthModal::new(
                app_for_auth,
                session_for_auth,
                initial_provider.as_deref(),
                false,
                cx,
            )
        });
        let enabled_model_search_editor =
            cx.new(|cx| TextEditor::single_line("Search models or providers…", cx));
        let default_provider_editor = cx.new(|cx| {
            let mut ed = TextEditor::single_line("Auto (e.g. anthropic)", cx);
            if !def_provider.is_empty() {
                ed.set_text(def_provider, cx);
            }
            ed
        });
        let default_model_editor = cx.new(|cx| {
            let mut ed = TextEditor::single_line("Auto (e.g. claude-sonnet-5-6)", cx);
            if !def_model.is_empty() {
                ed.set_text(def_model, cx);
            }
            ed
        });
        let custom_model_id_editor =
            cx.new(|cx| TextEditor::single_line("e.g. qwen3-coder-local", cx));
        let custom_model_provider_editor =
            cx.new(|cx| TextEditor::single_line("Optional (e.g. ollama)", cx));
        let custom_model_base_url_editor =
            cx.new(|cx| TextEditor::single_line("Optional (https://...)", cx));
        let custom_model_context_editor = cx.new(|cx| TextEditor::single_line("e.g. 128000", cx));
        let custom_model_max_out_editor = cx.new(|cx| TextEditor::single_line("e.g. 8192", cx));

        let mut subs = Vec::with_capacity(9);
        subs.push(cx.subscribe(
            &auth_panel,
            |_this, _panel, event: &AuthModalEvent, cx| match event {
                AuthModalEvent::SendCommand(cmd) => {
                    cx.emit(SettingsModalEvent::SendCommand(cmd.clone()));
                }
                AuthModalEvent::RequestConfirm(action) => {
                    cx.emit(SettingsModalEvent::RequestConfirm(action.clone()));
                }
                AuthModalEvent::Close => cx.emit(SettingsModalEvent::Close),
            },
        ));
        subs.push(cx.subscribe(
            &enabled_model_search_editor,
            |this, _ed, event: &TextEditorEvent, cx| match event {
                TextEditorEvent::Change(text) if this.enabled_models_query != *text => {
                    this.enabled_models_query.clone_from(text);
                    this.enabled_models_scroll
                        .scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
                TextEditorEvent::Cancel => {
                    if this.enabled_models_query.is_empty() {
                        cx.emit(SettingsModalEvent::Close);
                    } else {
                        this.enabled_models_query.clear();
                        if let Some(m) = &this.models_editors {
                            m.enabled_model_search_editor.update(cx, TextEditor::clear);
                        }
                        cx.notify();
                    }
                }
                _ => {}
            },
        ));
        for editor in [
            &default_provider_editor,
            &default_model_editor,
            &custom_model_id_editor,
            &custom_model_provider_editor,
            &custom_model_base_url_editor,
            &custom_model_context_editor,
            &custom_model_max_out_editor,
        ] {
            subs.push(
                cx.subscribe(editor, |_this, _ed, event: &TextEditorEvent, cx| {
                    if matches!(event, TextEditorEvent::Cancel) {
                        cx.emit(SettingsModalEvent::Close);
                    }
                }),
            );
        }

        self.models_editors = Some(ModelsSectionEditors {
            auth_panel,
            enabled_model_search_editor,
            default_provider_editor,
            default_model_editor,
            custom_model_id_editor,
            custom_model_provider_editor,
            custom_model_base_url_editor,
            custom_model_context_editor,
            custom_model_max_out_editor,
            _subscriptions: subs,
        });
    }

    fn ensure_approver_editors(&mut self, cx: &mut Context<Self>) {
        if self.approver_editors.is_some() {
            return;
        }
        let initial_timeout = self
            .config_snapshot(cx)
            .map_or_else(|| "15".to_owned(), |s| s.approval.timeout_secs.to_string());

        let timeout_editor = cx.new(|cx| {
            let mut ed = TextEditor::single_line("1..300", cx);
            ed.set_text(initial_timeout, cx);
            ed
        });
        let name_editor = cx.new(|cx| TextEditor::single_line("e.g. claude-review", cx));
        let command_editor =
            cx.new(|cx| TextEditor::single_line("e.g. claude or /usr/local/bin/reviewer", cx));
        let args_editor =
            cx.new(|cx| TextEditor::single_line("--print --system-prompt {system_prompt}", cx));
        let pass_env_editor =
            cx.new(|cx| TextEditor::single_line("Optional env vars (comma/space)", cx));
        let instructions_editor =
            cx.new(|cx| TextEditor::single_line("Optional path (e.g. ~/.medal/rules.md)", cx));
        let agent_provider_editor = cx.new(|cx| TextEditor::single_line("e.g. anthropic", cx));
        let agent_model_editor = cx.new(|cx| TextEditor::single_line("e.g. claude-sonnet-5-6", cx));

        let mut subs = Vec::with_capacity(8);
        for editor in [
            &timeout_editor,
            &name_editor,
            &command_editor,
            &args_editor,
            &pass_env_editor,
            &instructions_editor,
            &agent_provider_editor,
            &agent_model_editor,
        ] {
            subs.push(
                cx.subscribe(editor, |_this, _ed, event: &TextEditorEvent, cx| {
                    if matches!(event, TextEditorEvent::Cancel) {
                        cx.emit(SettingsModalEvent::Close);
                    }
                }),
            );
        }

        self.approver_editors = Some(ApproverSectionEditors {
            timeout_editor,
            name_editor,
            command_editor,
            args_editor,
            pass_env_editor,
            instructions_editor,
            agent_provider_editor,
            agent_model_editor,
            _subscriptions: subs,
        });
    }

    fn ensure_sandbox_editors(&mut self, cx: &mut Context<Self>) {
        if self.sandbox_editors.is_some() {
            return;
        }
        let writable_path_editor = cx.new(|cx| TextEditor::single_line("/path/to/directory", cx));
        let read_path_editor =
            cx.new(|cx| TextEditor::single_line("~/.kube or ~/.docker/config.json", cx));
        let socket_path_editor = cx.new(|cx| TextEditor::single_line("/var/run/docker.sock", cx));

        let subs = vec![
            cx.subscribe(
                &writable_path_editor,
                |this, _ed, event: &TextEditorEvent, cx| match event {
                    TextEditorEvent::Submit => this.add_writable_path(cx),
                    TextEditorEvent::Cancel => cx.emit(SettingsModalEvent::Close),
                    _ => {}
                },
            ),
            cx.subscribe(
                &read_path_editor,
                |this, _ed, event: &TextEditorEvent, cx| match event {
                    TextEditorEvent::Submit => this.add_read_path(cx),
                    TextEditorEvent::Cancel => cx.emit(SettingsModalEvent::Close),
                    _ => {}
                },
            ),
            cx.subscribe(
                &socket_path_editor,
                |this, _ed, event: &TextEditorEvent, cx| match event {
                    TextEditorEvent::Submit => this.add_unix_socket(cx),
                    TextEditorEvent::Cancel => cx.emit(SettingsModalEvent::Close),
                    _ => {}
                },
            ),
        ];

        self.sandbox_editors = Some(SandboxSectionEditors {
            writable_path_editor,
            read_path_editor,
            socket_path_editor,
            _subscriptions: subs,
        });
    }

    fn ensure_permissions_editors(&mut self, cx: &mut Context<Self>) {
        if self.permissions_editors.is_some() {
            return;
        }
        let rule_pattern_editor =
            cx.new(|cx| TextEditor::single_line("Optional tool glob, e.g. shell_*", cx));
        let remove_selector_editor =
            cx.new(|cx| TextEditor::single_line("Rule ID or 1-based #index", cx));

        let subs = vec![
            cx.subscribe(
                &rule_pattern_editor,
                |this, _ed, event: &TextEditorEvent, cx| match event {
                    TextEditorEvent::Submit => this.add_permission_rule(cx),
                    TextEditorEvent::Cancel => cx.emit(SettingsModalEvent::Close),
                    _ => {}
                },
            ),
            cx.subscribe(
                &remove_selector_editor,
                |this, _ed, event: &TextEditorEvent, cx| match event {
                    TextEditorEvent::Submit => this.remove_permission_rule_from_input(cx),
                    TextEditorEvent::Cancel => cx.emit(SettingsModalEvent::Close),
                    _ => {}
                },
            ),
        ];

        self.permissions_editors = Some(PermissionsSectionEditors {
            rule_pattern_editor,
            remove_selector_editor,
            _subscriptions: subs,
        });
    }

    fn ensure_runtime_editors(&mut self, cx: &mut Context<Self>) {
        if self.runtime_editors.is_some() {
            return;
        }
        let texts = self.config_snapshot(cx).map_or_else(
            || RuntimeEditorTexts {
                max_tokens: String::new(),
                max_turn_steps: String::new(),
                max_subagent_steps: String::new(),
                max_provider_retries: "5".to_owned(),
                subagent_timeout: String::new(),
            },
            |snap| RuntimeEditorTexts {
                max_tokens: snap
                    .runtime
                    .saved_max_tokens
                    .map_or_else(String::new, |v| v.to_string()),
                max_turn_steps: snap
                    .runtime
                    .max_turn_steps
                    .map_or_else(String::new, |v| v.to_string()),
                max_subagent_steps: snap
                    .runtime
                    .max_subagent_steps
                    .map_or_else(String::new, |v| v.to_string()),
                max_provider_retries: snap.runtime.max_provider_retries.to_string(),
                subagent_timeout: snap
                    .runtime
                    .saved_subagent_timeout_secs
                    .map_or_else(String::new, |v| v.to_string()),
            },
        );

        let max_tokens_editor = cx.new(|cx| {
            let mut ed = TextEditor::single_line("Auto (default)", cx);
            if !texts.max_tokens.is_empty() {
                ed.set_text(texts.max_tokens, cx);
            }
            ed
        });
        let max_turn_steps_editor = cx.new(|cx| {
            let mut ed = TextEditor::single_line("Unlimited (0)", cx);
            if !texts.max_turn_steps.is_empty() {
                ed.set_text(texts.max_turn_steps, cx);
            }
            ed
        });
        let max_subagent_steps_editor = cx.new(|cx| {
            let mut ed = TextEditor::single_line("Unlimited (0)", cx);
            if !texts.max_subagent_steps.is_empty() {
                ed.set_text(texts.max_subagent_steps, cx);
            }
            ed
        });
        let max_provider_retries_editor = cx.new(|cx| {
            let mut ed = TextEditor::single_line("5", cx);
            ed.set_text(texts.max_provider_retries, cx);
            ed
        });
        let subagent_timeout_editor = cx.new(|cx| {
            let mut ed = TextEditor::single_line("Default 600 (0 = unlimited)", cx);
            if !texts.subagent_timeout.is_empty() {
                ed.set_text(texts.subagent_timeout, cx);
            }
            ed
        });

        let mut subs = Vec::with_capacity(5);
        for editor in [
            &max_tokens_editor,
            &max_turn_steps_editor,
            &max_subagent_steps_editor,
            &max_provider_retries_editor,
            &subagent_timeout_editor,
        ] {
            subs.push(
                cx.subscribe(editor, |_this, _ed, event: &TextEditorEvent, cx| {
                    if matches!(event, TextEditorEvent::Cancel) {
                        cx.emit(SettingsModalEvent::Close);
                    }
                }),
            );
        }

        self.runtime_editors = Some(RuntimeSectionEditors {
            max_tokens_editor,
            max_turn_steps_editor,
            max_subagent_steps_editor,
            max_provider_retries_editor,
            subagent_timeout_editor,
            _subscriptions: subs,
        });
    }

    fn observe_session(session: &Entity<SessionViewModel>, cx: &mut Context<Self>) -> Subscription {
        cx.observe(session, |this, session, cx| {
            let (
                revs_tuple,
                policy_mode,
                sandbox_enabled,
                transcript_rev,
                bridge_closed,
                error_seq,
                sync_done,
                test_done,
                current_error,
            ) = {
                let vm = session.read(cx);
                let revs = vm.revisions();
                let tuple = (revs.config, revs.modals);
                let policy_changed = vm.model.policy_mode != this.last_policy_mode
                    || vm.model.sandbox_enabled != this.last_sandbox_enabled;
                let relevant_changed = tuple != this.last_session_revs || policy_changed;
                let new_error = vm.model.error_seq != this.last_seen_error_seq;
                let closed_pending = vm.model.bridge_closed
                    && (this.models_syncing
                        || this.approver_testing
                        || this.awaiting_command_result);
                if !relevant_changed && !new_error && !closed_pending {
                    return;
                }
                let err = if new_error && this.awaiting_command_result {
                    vm.model.last_error.clone()
                } else {
                    None
                };
                (
                    tuple,
                    vm.model.policy_mode,
                    vm.model.sandbox_enabled,
                    revs.transcript,
                    vm.model.bridge_closed,
                    vm.model.error_seq,
                    vm.model.last_models_sync.is_some(),
                    vm.model.last_approver_test.is_some(),
                    err,
                )
            };

            let relevant_changed = revs_tuple != this.last_session_revs
                || policy_mode != this.last_policy_mode
                || sandbox_enabled != this.last_sandbox_enabled;
            let config_changed = revs_tuple.0 != this.last_session_revs.0;
            this.last_session_revs = revs_tuple;
            this.last_policy_mode = policy_mode;
            this.last_sandbox_enabled = sandbox_enabled;
            this.last_transcript_rev = transcript_rev;

            let new_error = error_seq != this.last_seen_error_seq;
            if new_error {
                this.last_seen_error_seq = error_seq;
            }

            let mut state_reset = false;
            if this.models_syncing && (sync_done || bridge_closed || new_error) {
                this.models_syncing = false;
                state_reset = true;
            }
            if this.approver_testing && (test_done || bridge_closed || new_error) {
                this.approver_testing = false;
                state_reset = true;
            }
            if new_error
                && let Some(err) = current_error
                && this.awaiting_command_result
            {
                this.feedback = Some((err, true));
                this.awaiting_command_result = false;
                // Re-hydrate optimistic Sandbox & Approver controls from the authoritative
                // snapshot so rejected paths or failed removals never stick in local form state.
                this.sandbox_dirty = false;
                this.hydrated_sandbox_key = None;
                this.hydrated_approval_key = None;
                state_reset = true;
            } else if bridge_closed && this.awaiting_command_result {
                this.awaiting_command_result = false;
                this.sandbox_dirty = false;
                this.hydrated_sandbox_key = None;
                this.hydrated_approval_key = None;
                state_reset = true;
            }

            if !relevant_changed && !state_reset {
                return;
            }

            if (config_changed || state_reset) && this.sync_from_snapshot(cx) {
                this.awaiting_command_result = false;
            }
            cx.notify();
        })
    }

    fn config_snapshot<'a>(&self, cx: &'a App) -> Option<&'a ConfigSnapshot> {
        self.session
            .read(cx)
            .model
            .config_snapshot
            .as_ref()
            .or_else(|| self.app_state.read(cx).config_snapshot.as_ref())
    }

    fn send_settings_command(&mut self, cmd: UiCommand, cx: &mut Context<Self>) {
        let vm = self.session.read(cx);
        self.last_seen_error_seq = vm.model.error_seq;
        self.last_transcript_rev = vm.revisions().transcript;
        self.awaiting_command_result = true;
        cx.emit(SettingsModalEvent::SendCommand(cmd));
    }

    #[allow(clippy::too_many_lines)]
    fn sync_from_snapshot(&mut self, cx: &mut Context<Self>) -> bool {
        let mut defaults_update: Option<(DefaultsSyncKey, String, String, String, CacheTtl)> = None;
        let mut approval_update: Option<ApprovalConfig> = None;
        let mut sandbox_update: Option<SandboxPreferences> = None;
        let mut runtime_update: Option<(RuntimeSyncKey, RuntimeEditorTexts)> = None;

        {
            let Some(snapshot) = self.config_snapshot(cx) else {
                return false;
            };

            // Defaults & Catalog: compare by ref first to avoid allocating when unchanged.
            let defaults_changed = self.hydrated_defaults_key.as_ref().is_none_or(|k| {
                k.default_provider != snapshot.runtime.default_provider
                    || k.default_model != snapshot.runtime.default_model
                    || k.default_effort != snapshot.runtime.default_effort
                    || k.cache_ttl != snapshot.runtime.cache_ttl
            });
            if defaults_changed {
                let key = DefaultsSyncKey {
                    default_provider: snapshot.runtime.default_provider.clone(),
                    default_model: snapshot.runtime.default_model.clone(),
                    default_effort: snapshot.runtime.default_effort.clone(),
                    cache_ttl: snapshot.runtime.cache_ttl,
                };
                let def_provider = snapshot
                    .runtime
                    .default_provider
                    .clone()
                    .unwrap_or_default();
                let def_model = snapshot.runtime.default_model.clone().unwrap_or_default();
                let def_effort = snapshot
                    .runtime
                    .default_effort
                    .as_deref()
                    .map_or_else(String::new, |s| s.trim().to_ascii_lowercase());
                defaults_update = Some((
                    key,
                    def_provider,
                    def_model,
                    def_effort,
                    snapshot.runtime.cache_ttl,
                ));
            }

            // Approver
            if self.hydrated_approval_key.as_ref() != Some(&snapshot.approval) {
                approval_update = Some(snapshot.approval.clone());
            }

            // Sandbox: protect unsaved local defaults/removals from live ConfigSnapshot echoes.
            let skip_sandbox = self.sandbox_dirty && self.hydrated_sandbox_key.is_some();
            if !skip_sandbox && self.hydrated_sandbox_key.as_ref() != Some(&snapshot.sandbox_prefs)
            {
                sandbox_update = Some(snapshot.sandbox_prefs.clone());
            }

            // Skills & Runtime
            let runtime_key = RuntimeSyncKey {
                load_skills: snapshot.runtime.load_skills,
                load_project_memory: snapshot.runtime.load_project_memory,
                strict_read_before_edit: snapshot.runtime.strict_read_before_edit,
                synthesize_on_max_steps: snapshot.runtime.synthesize_on_max_steps,
                saved_max_tokens: snapshot.runtime.saved_max_tokens,
                max_turn_steps: snapshot.runtime.max_turn_steps,
                max_subagent_steps: snapshot.runtime.max_subagent_steps,
                max_provider_retries: snapshot.runtime.max_provider_retries,
                saved_subagent_timeout_secs: snapshot.runtime.saved_subagent_timeout_secs,
                resume: snapshot.runtime.resume,
            };
            if self.hydrated_runtime_key.as_ref() != Some(&runtime_key) {
                let texts = RuntimeEditorTexts {
                    max_tokens: snapshot
                        .runtime
                        .saved_max_tokens
                        .map_or_else(String::new, |v| v.to_string()),
                    max_turn_steps: snapshot
                        .runtime
                        .max_turn_steps
                        .map_or_else(String::new, |v| v.to_string()),
                    max_subagent_steps: snapshot
                        .runtime
                        .max_subagent_steps
                        .map_or_else(String::new, |v| v.to_string()),
                    max_provider_retries: snapshot.runtime.max_provider_retries.to_string(),
                    subagent_timeout: snapshot
                        .runtime
                        .saved_subagent_timeout_secs
                        .map_or_else(String::new, |v| v.to_string()),
                };
                runtime_update = Some((runtime_key, texts));
            }
        }

        let mut hydrated_any = false;

        if let Some((key, def_provider, def_model, def_effort, cache_ttl)) = defaults_update {
            self.hydrated_defaults_key = Some(key);
            hydrated_any = true;
            if let Some(models) = &self.models_editors {
                models
                    .default_provider_editor
                    .update(cx, |ed, cx| ed.set_text(def_provider, cx));
                models
                    .default_model_editor
                    .update(cx, |ed, cx| ed.set_text(def_model, cx));
            }
            self.default_effort = def_effort;
            self.default_cache_ttl = cache_ttl;
        }

        if let Some(approval) = approval_update {
            let timeout_str = approval.timeout_secs.to_string();
            self.approver_active.clone_from(&approval.provider);
            self.approver_on_timeout = approval.on_timeout;
            self.approver_on_error = approval.on_error;
            self.approver_on_escalate = approval.on_escalate;
            self.approver_on_restricted = approval.on_restricted;
            self.hydrated_approval_key = Some(approval);
            hydrated_any = true;
            if let Some(approver) = &self.approver_editors {
                approver
                    .timeout_editor
                    .update(cx, |ed, cx| ed.set_text(timeout_str, cx));
            }
        }

        if let Some(sandbox_prefs) = sandbox_update {
            self.git_write_enabled = sandbox_prefs.allow_git_write;
            self.include_dev_caches = sandbox_prefs.include_dev_caches;
            self.scrub_secrets = sandbox_prefs.scrub_secrets;
            self.session_writable_paths = sandbox_prefs
                .extra_writable_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            self.session_read_paths = sandbox_prefs
                .allow_read_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            self.session_sockets = sandbox_prefs
                .allow_unix_sockets
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            self.hydrated_sandbox_key = Some(sandbox_prefs);
            hydrated_any = true;
        }

        if let Some((runtime_key, texts)) = runtime_update {
            self.runtime_load_skills = runtime_key.load_skills;
            self.runtime_load_project_memory = runtime_key.load_project_memory;
            self.runtime_strict_read_before_edit = runtime_key.strict_read_before_edit;
            self.runtime_synthesize_on_max_steps = runtime_key.synthesize_on_max_steps;
            self.runtime_resume = runtime_key.resume;
            self.hydrated_runtime_key = Some(runtime_key);
            hydrated_any = true;
            if let Some(runtime) = &self.runtime_editors {
                runtime
                    .max_tokens_editor
                    .update(cx, |ed, cx| ed.set_text(texts.max_tokens, cx));
                runtime
                    .max_turn_steps_editor
                    .update(cx, |ed, cx| ed.set_text(texts.max_turn_steps, cx));
                runtime
                    .max_subagent_steps_editor
                    .update(cx, |ed, cx| ed.set_text(texts.max_subagent_steps, cx));
                runtime
                    .max_provider_retries_editor
                    .update(cx, |ed, cx| ed.set_text(texts.max_provider_retries, cx));
                runtime
                    .subagent_timeout_editor
                    .update(cx, |ed, cx| ed.set_text(texts.subagent_timeout, cx));
            }
        }

        hydrated_any
    }

    fn permission_rules<'a>(&self, cx: &'a App) -> &'a [PolicyRule] {
        let from_app = &self.app_state.read(cx).permission_rules;
        if from_app.is_empty() {
            &self.session.read(cx).model.permission_rules
        } else {
            from_app
        }
    }

    // --- Section 2: Models & Providers actions ---

    fn catalog_models_arc(&self, cx: &App) -> Arc<Vec<CatalogModelChoice>> {
        let from_app = Arc::clone(&self.app_state.read(cx).catalog_models);
        if from_app.is_empty() {
            Arc::clone(&self.session.read(cx).model.catalog_models)
        } else {
            from_app
        }
    }

    #[allow(clippy::too_many_lines)]
    fn ensure_enabled_models_cache(&mut self, cx: &App) {
        let catalog = self.catalog_models_arc(cx);
        let (enabled_models, prefs_rev) = {
            let state = self.app_state.read(cx);
            (state.preferences.enabled_models.clone(), state.prefs_rev)
        };
        let config_rev = self.session.read(cx).revisions().config;
        let custom_models: Vec<(String, CustomModelConfig)> =
            self.config_snapshot(cx).map_or_else(Vec::new, |snap| {
                snap.custom_models
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            });

        let filter_depends_on_prefs = self.enabled_models_filter == EnabledModelFilter::Enabled;
        let is_valid = self.enabled_models_cache_ready
            && Arc::ptr_eq(&self.cached_enabled_catalog, &catalog)
            && self.cached_enabled_query == self.enabled_models_query
            && self.cached_enabled_filter == self.enabled_models_filter
            && self.cached_enabled_config_rev == config_rev
            && (!filter_depends_on_prefs || self.cached_enabled_prefs_rev == prefs_rev);
        if is_valid {
            return;
        }

        let enabled_set: HashSet<&str> = enabled_models.iter().map(String::as_str).collect();
        let active_key = {
            let model = &self.session.read(cx).model;
            (model.provider_id.clone(), model.model_id.clone())
        };
        let query_lower = self.enabled_models_query.trim().to_ascii_lowercase();
        let query_tokens: Vec<&str> = query_lower.split_whitespace().collect();

        let mut indices = filter_catalog_models(&catalog, &self.enabled_models_query);
        indices.retain(|&ix| {
            let choice = &catalog[ix];
            match self.enabled_models_filter {
                EnabledModelFilter::All => true,
                EnabledModelFilter::Ready => choice.auth_ready,
                EnabledModelFilter::Enabled => enabled_set.contains(choice.qualified_id().as_str()),
            }
        });

        if query_tokens.is_empty() {
            indices.sort_by_key(|&ix| {
                let choice = &catalog[ix];
                let is_enabled = enabled_set.contains(choice.qualified_id().as_str());
                let is_active = active_key.1 == choice.model_id
                    && (active_key.0.is_empty() || active_key.0 == choice.provider_id);
                (!is_enabled, !is_active, !choice.auth_ready)
            });
        }

        let mut seen_qualified: HashSet<String> = HashSet::with_capacity(catalog.len());
        for choice in catalog.iter() {
            seen_qualified.insert(choice.qualified_id());
        }

        let mut extras: Vec<EnabledModelEntry> = Vec::new();
        let matches_tokens = |haystack: &str| -> bool {
            if query_tokens.is_empty() {
                return true;
            }
            let lower = haystack.to_ascii_lowercase();
            query_tokens.iter().all(|tok| lower.contains(tok))
        };

        for (id, cfg) in &custom_models {
            let (qualified_id, provider_id, model_id) =
                canonical_custom_model_id(id, cfg.provider.as_deref(), &catalog);
            if !seen_qualified.insert(qualified_id.clone()) {
                continue;
            }
            let is_enabled = enabled_set.contains(qualified_id.as_str());
            let include_by_filter = match self.enabled_models_filter {
                EnabledModelFilter::All | EnabledModelFilter::Ready => true,
                EnabledModelFilter::Enabled => is_enabled,
            };
            if include_by_filter && matches_tokens(&qualified_id) {
                extras.push(EnabledModelEntry::Extra {
                    qualified_id,
                    provider_id,
                    model_id,
                    context_window: cfg.context_window,
                    supports_thinking: cfg.supports_thinking.unwrap_or(false),
                    auth_ready: true,
                });
            }
        }

        for enabled_id in &enabled_models {
            if !seen_qualified.insert(enabled_id.clone()) {
                continue;
            }
            if matches_tokens(enabled_id) {
                let (provider_id, model_id) = enabled_id
                    .split_once('/')
                    .unwrap_or(("custom", enabled_id.as_str()));
                extras.push(EnabledModelEntry::Extra {
                    qualified_id: enabled_id.clone(),
                    provider_id: provider_id.to_owned(),
                    model_id: model_id.to_owned(),
                    context_window: None,
                    supports_thinking: false,
                    auth_ready: true,
                });
            }
        }

        let mut entries = Vec::with_capacity(extras.len() + indices.len());
        entries.extend(extras);
        entries.extend(indices.into_iter().map(EnabledModelEntry::Catalog));

        self.cached_enabled_catalog = catalog;
        self.cached_enabled_query
            .clone_from(&self.enabled_models_query);
        self.cached_enabled_filter = self.enabled_models_filter;
        self.cached_enabled_config_rev = config_rev;
        self.cached_enabled_prefs_rev = prefs_rev;
        self.cached_enabled_entries = entries;
        self.enabled_models_cache_ready = true;
    }

    fn toggle_enabled_model(&mut self, qualified_id: &str, cx: &mut Context<Self>) {
        let now_enabled = self
            .app_state
            .update(cx, |state, cx| state.toggle_model_enabled(qualified_id, cx));
        let short_name = qualified_id
            .rsplit('/')
            .next()
            .unwrap_or(qualified_id)
            .to_owned();
        self.feedback = Some((
            if now_enabled {
                format!("Enabled model '{short_name}' for composer selection.")
            } else {
                format!("Disabled model '{short_name}'.")
            },
            false,
        ));
        cx.notify();
    }

    fn save_default_settings(&mut self, cx: &mut Context<Self>) {
        self.ensure_models_editors(cx);
        let Some(models) = &self.models_editors else {
            return;
        };
        let patch = build_default_settings_patch(
            models.default_provider_editor.read(cx).text(),
            models.default_model_editor.read(cx).text(),
            &self.default_effort,
            self.default_cache_ttl,
        );
        self.feedback = Some(("Saved default model settings.".to_owned(), false));
        self.send_settings_command(
            UiCommand::SaveDefaultSettings {
                patch: Box::new(patch),
            },
            cx,
        );
        cx.notify();
    }

    fn sync_models_dev(&mut self, cx: &mut Context<Self>) {
        if self.models_syncing {
            return;
        }
        self.models_syncing = true;
        self.feedback = None;
        self.session.update(cx, |session, _cx| {
            session.model.last_models_sync = None;
        });
        cx.emit(SettingsModalEvent::SendCommand(UiCommand::SyncModelsDev));
        cx.notify();
    }

    fn load_custom_model_for_edit(
        &mut self,
        id: String,
        cfg: &CustomModelConfig,
        cx: &mut Context<Self>,
    ) {
        self.ensure_models_editors(cx);
        let Some(models) = &self.models_editors else {
            return;
        };
        self.editing_custom_model_id = Some(id.clone());
        models
            .custom_model_id_editor
            .update(cx, |ed, cx| ed.set_text(id, cx));
        models.custom_model_provider_editor.update(cx, |ed, cx| {
            ed.set_text(cfg.provider.clone().unwrap_or_default(), cx);
        });
        self.custom_model_protocol = cfg.protocol;
        models.custom_model_base_url_editor.update(cx, |ed, cx| {
            ed.set_text(cfg.base_url.clone().unwrap_or_default(), cx);
        });
        models.custom_model_context_editor.update(cx, |ed, cx| {
            ed.set_text(
                cfg.context_window
                    .map_or_else(String::new, |n| n.to_string()),
                cx,
            );
        });
        models.custom_model_max_out_editor.update(cx, |ed, cx| {
            ed.set_text(
                cfg.max_output_tokens
                    .map_or_else(String::new, |n| n.to_string()),
                cx,
            );
        });
        self.custom_model_thinking = cfg.supports_thinking.unwrap_or(false);
        self.custom_model_preserve_reasoning = cfg.preserve_reasoning_content.unwrap_or(false);
        self.feedback = None;
        cx.notify();
    }

    fn clear_custom_model_form(&mut self, cx: &mut Context<Self>) {
        self.editing_custom_model_id = None;
        if let Some(models) = &self.models_editors {
            models.custom_model_id_editor.update(cx, TextEditor::clear);
            models
                .custom_model_provider_editor
                .update(cx, TextEditor::clear);
            models
                .custom_model_base_url_editor
                .update(cx, TextEditor::clear);
            models
                .custom_model_context_editor
                .update(cx, TextEditor::clear);
            models
                .custom_model_max_out_editor
                .update(cx, TextEditor::clear);
        }
        self.custom_model_protocol = None;
        self.custom_model_thinking = false;
        self.custom_model_preserve_reasoning = false;
        cx.notify();
    }

    fn save_custom_model(&mut self, cx: &mut Context<Self>) {
        self.ensure_models_editors(cx);
        let Some(models) = &self.models_editors else {
            return;
        };
        let draft = CustomModelDraft {
            model_id: models.custom_model_id_editor.read(cx).text().to_owned(),
            provider: models
                .custom_model_provider_editor
                .read(cx)
                .text()
                .to_owned(),
            protocol: self.custom_model_protocol,
            base_url: models
                .custom_model_base_url_editor
                .read(cx)
                .text()
                .to_owned(),
            context_window: models
                .custom_model_context_editor
                .read(cx)
                .text()
                .to_owned(),
            max_output_tokens: models
                .custom_model_max_out_editor
                .read(cx)
                .text()
                .to_owned(),
            supports_thinking: self.custom_model_thinking,
            preserve_reasoning_content: self.custom_model_preserve_reasoning,
        };
        let lookup_key = self
            .editing_custom_model_id
            .as_deref()
            .unwrap_or_else(|| draft.model_id.trim());
        let existing = self
            .config_snapshot(cx)
            .and_then(|snap| {
                snap.custom_models
                    .get(lookup_key)
                    .or_else(|| snap.custom_models.get(draft.model_id.trim()))
            })
            .cloned();

        match build_custom_model_config(&draft, existing.as_ref()) {
            Ok((id, config)) => {
                let previous_id = self.editing_custom_model_id.take();
                let renamed_from = previous_id.clone().filter(|old_id| old_id != &id);
                let catalog = self.catalog_models_arc(cx);
                let (enabled_spec, _, _) =
                    canonical_custom_model_id(&id, config.provider.as_deref(), &catalog);
                let old_id_for_cleanup = previous_id.as_deref().unwrap_or(id.as_str());
                let old_enabled_spec = existing.as_ref().map(|prev| {
                    canonical_custom_model_id(
                        old_id_for_cleanup,
                        prev.provider.as_deref(),
                        &catalog,
                    )
                    .0
                });
                self.app_state.update(cx, |state, cx| {
                    if let Some(old_spec) = old_enabled_spec.as_deref()
                        && old_spec != enabled_spec
                    {
                        state.set_model_enabled(old_spec, false, cx);
                    }
                    if old_id_for_cleanup != enabled_spec {
                        state.set_model_enabled(old_id_for_cleanup, false, cx);
                    }
                    state.set_model_enabled(&enabled_spec, true, cx);
                });
                self.clear_custom_model_form(cx);
                self.feedback = Some((format!("Saved custom model '{id}'."), false));
                self.send_settings_command(
                    UiCommand::UpsertCustomModel {
                        id,
                        previous_id: renamed_from,
                        config: Box::new(config),
                    },
                    cx,
                );
                cx.notify();
            }
            Err(err) => {
                self.feedback = Some((err, true));
                cx.notify();
            }
        }
    }

    fn remove_custom_model(&mut self, id: String, cx: &mut Context<Self>) {
        if self.editing_custom_model_id.as_deref() == Some(id.as_str()) {
            self.clear_custom_model_form(cx);
        }
        let catalog = self.catalog_models_arc(cx);
        let existing_provider = self
            .config_snapshot(cx)
            .and_then(|snap| snap.custom_models.get(&id))
            .and_then(|cfg| cfg.provider.clone());
        let (canonical_spec, _, _) =
            canonical_custom_model_id(&id, existing_provider.as_deref(), &catalog);
        self.app_state.update(cx, |state, cx| {
            state.set_model_enabled(&canonical_spec, false, cx);
            if id != canonical_spec {
                state.set_model_enabled(&id, false, cx);
            }
        });
        self.feedback = Some((format!("Removed custom model '{id}'."), false));
        self.send_settings_command(UiCommand::RemoveCustomModel { id }, cx);
        cx.notify();
    }

    // --- Section 3: Approver actions ---

    fn current_approval_config(&self, cx: &App) -> ApprovalConfig {
        self.config_snapshot(cx)
            .map_or_else(ApprovalConfig::default, |snap| snap.approval.clone())
    }

    fn current_approval_policy_draft(&self, cx: &App) -> ApprovalPolicyDraft {
        let timeout_secs = self.approver_editors.as_ref().map_or_else(
            || {
                self.config_snapshot(cx)
                    .map_or_else(|| "15".to_owned(), |s| s.approval.timeout_secs.to_string())
            },
            |ed| ed.timeout_editor.read(cx).text().to_owned(),
        );
        ApprovalPolicyDraft {
            active_provider: self.approver_active.clone(),
            timeout_secs,
            on_timeout: self.approver_on_timeout,
            on_error: self.approver_on_error,
            on_escalate: self.approver_on_escalate,
            on_restricted: self.approver_on_restricted,
        }
    }

    fn save_approval_policy(&mut self, cx: &mut Context<Self>) {
        let base = self.current_approval_config(cx);
        let draft = self.current_approval_policy_draft(cx);
        match build_approval_config_update(&base, &draft) {
            Ok(config) => {
                let active = config.provider.clone();
                self.feedback = Some((format!("Saved approval policy (active: {active})."), false));
                self.send_settings_command(
                    UiCommand::SaveApprovalConfig {
                        config: Box::new(config),
                    },
                    cx,
                );
                cx.notify();
            }
            Err(err) => {
                self.feedback = Some((err, true));
                cx.notify();
            }
        }
    }

    fn set_active_approver(&mut self, name: String, cx: &mut Context<Self>) {
        self.approver_active = name;
        self.save_approval_policy(cx);
    }

    fn test_saved_approver(&mut self, name: String, cx: &mut Context<Self>) {
        if self.approver_testing {
            return;
        }
        self.approver_testing = true;
        self.feedback = None;
        self.session.update(cx, |session, _cx| {
            session.model.last_approver_test = None;
        });
        cx.emit(SettingsModalEvent::SendCommand(UiCommand::TestApprover {
            target: Box::new(ApproverTestTarget::Saved(name)),
        }));
        cx.notify();
    }

    fn remove_approver_profile(&mut self, name: String, cx: &mut Context<Self>) {
        if self.approver_active == name {
            "human".clone_into(&mut self.approver_active);
        }
        self.feedback = Some((format!("Removing approver profile '{name}'..."), false));
        self.send_settings_command(UiCommand::RemoveApproverProfile { name }, cx);
        cx.notify();
    }

    fn current_approver_profile_form(&self, cx: &App) -> ApproverProfileForm {
        let Some(ed) = &self.approver_editors else {
            return ApproverProfileForm {
                kind: self.approver_form_kind,
                ..ApproverProfileForm::default()
            };
        };
        ApproverProfileForm {
            kind: self.approver_form_kind,
            name: ed.name_editor.read(cx).text().to_owned(),
            command: ed.command_editor.read(cx).text().to_owned(),
            args: ed.args_editor.read(cx).text().to_owned(),
            pass_env: ed.pass_env_editor.read(cx).text().to_owned(),
            instructions_file: ed.instructions_editor.read(cx).text().to_owned(),
            provider: ed.agent_provider_editor.read(cx).text().to_owned(),
            model: ed.agent_model_editor.read(cx).text().to_owned(),
        }
    }

    fn test_cli_approver_draft(&mut self, cx: &mut Context<Self>) {
        if self.approver_testing {
            return;
        }
        self.ensure_approver_editors(cx);
        let form = self.current_approver_profile_form(cx);
        match build_approver_profile_draft(&form) {
            Ok(ApproverProfileDraft::Cli {
                name,
                command,
                args,
                pass_env,
                instructions_file,
            }) => {
                self.approver_testing = true;
                self.feedback = None;
                self.session.update(cx, |session, _cx| {
                    session.model.last_approver_test = None;
                });
                cx.emit(SettingsModalEvent::SendCommand(UiCommand::TestApprover {
                    target: Box::new(ApproverTestTarget::CliDraft {
                        name,
                        command,
                        args,
                        pass_env,
                        instructions_file,
                    }),
                }));
                cx.notify();
            }
            Ok(_) => {
                self.feedback =
                    Some(("Draft test is available for CLI profiles.".to_owned(), true));
                cx.notify();
            }
            Err(err) => {
                self.feedback = Some((err, true));
                cx.notify();
            }
        }
    }

    fn save_approver_profile(&mut self, cx: &mut Context<Self>) {
        self.ensure_approver_editors(cx);
        let form = self.current_approver_profile_form(cx);
        let draft = match build_approver_profile_draft(&form) {
            Ok(d) => d,
            Err(err) => {
                self.feedback = Some((err, true));
                cx.notify();
                return;
            }
        };

        let mut base = self.current_approval_config(cx);
        let (name, reviewer) = draft.into_reviewer();
        base.providers.insert(name.clone(), reviewer);

        let policy_draft = self.current_approval_policy_draft(cx);
        match build_approval_config_update(&base, &policy_draft) {
            Ok(config) => {
                self.clear_approver_profile_form(cx);
                self.feedback = Some((format!("Saved approver profile '{name}'."), false));
                self.send_settings_command(
                    UiCommand::SaveApprovalConfig {
                        config: Box::new(config),
                    },
                    cx,
                );
                cx.notify();
            }
            Err(err) => {
                self.feedback = Some((err, true));
                cx.notify();
            }
        }
    }

    fn clear_approver_profile_form(&mut self, cx: &mut Context<Self>) {
        if let Some(ed) = &self.approver_editors {
            ed.name_editor.update(cx, TextEditor::clear);
            ed.command_editor.update(cx, TextEditor::clear);
            ed.args_editor.update(cx, TextEditor::clear);
            ed.pass_env_editor.update(cx, TextEditor::clear);
            ed.instructions_editor.update(cx, TextEditor::clear);
            ed.agent_provider_editor.update(cx, TextEditor::clear);
            ed.agent_model_editor.update(cx, TextEditor::clear);
        }
    }

    // --- Section 4: Sandbox actions ---

    fn toggle_git_write(&mut self, allow: bool, cx: &mut Context<Self>) {
        self.git_write_enabled = allow;
        self.sandbox_dirty = true;
        self.feedback = Some((
            if allow {
                "Enabled session .git write access (Save Sandbox Defaults to persist).".to_owned()
            } else {
                "Set .git directory back to read-only (Save Sandbox Defaults to persist)."
                    .to_owned()
            },
            false,
        ));
        self.send_settings_command(
            UiCommand::UpdateSandboxPolicy {
                update: SandboxPolicyUpdate::SetGitWrite(allow),
            },
            cx,
        );
        cx.notify();
    }

    fn add_writable_path(&mut self, cx: &mut Context<Self>) {
        self.ensure_sandbox_editors(cx);
        let Some(sb) = &self.sandbox_editors else {
            return;
        };
        let raw = sb.writable_path_editor.read(cx).text().trim().to_owned();
        if raw.is_empty() {
            self.feedback = Some(("Enter a directory path to allow writes.".to_owned(), true));
            cx.notify();
            return;
        }
        if !self.session_writable_paths.contains(&raw) {
            self.session_writable_paths.push(raw.clone());
        }
        sb.writable_path_editor.update(cx, TextEditor::clear);
        self.sandbox_dirty = true;
        self.feedback = Some((
            format!("Added writable path '{raw}' for this session (Save Defaults to persist)."),
            false,
        ));
        self.send_settings_command(
            UiCommand::UpdateSandboxPolicy {
                update: SandboxPolicyUpdate::AllowWrite(PathBuf::from(raw)),
            },
            cx,
        );
        cx.notify();
    }

    fn remove_writable_path(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx < self.session_writable_paths.len() {
            self.session_writable_paths.remove(idx);
            self.sandbox_dirty = true;
            self.feedback = Some((
                "Removed path from defaults (Save Sandbox Defaults to persist).".to_owned(),
                false,
            ));
            cx.notify();
        }
    }

    fn add_read_path(&mut self, cx: &mut Context<Self>) {
        self.ensure_sandbox_editors(cx);
        let Some(sb) = &self.sandbox_editors else {
            return;
        };
        let raw = sb.read_path_editor.read(cx).text().trim().to_owned();
        if raw.is_empty() {
            self.feedback = Some(("Enter a path to allow read access.".to_owned(), true));
            cx.notify();
            return;
        }
        if !self.session_read_paths.contains(&raw) {
            self.session_read_paths.push(raw.clone());
        }
        sb.read_path_editor.update(cx, TextEditor::clear);
        self.sandbox_dirty = true;
        self.feedback = Some((
            format!("Added read-exempt path '{raw}' for this session (Save Defaults to persist)."),
            false,
        ));
        self.send_settings_command(
            UiCommand::UpdateSandboxPolicy {
                update: SandboxPolicyUpdate::AllowRead(PathBuf::from(raw)),
            },
            cx,
        );
        cx.notify();
    }

    fn remove_read_path(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx < self.session_read_paths.len() {
            self.session_read_paths.remove(idx);
            self.sandbox_dirty = true;
            self.feedback = Some((
                "Removed path from defaults (Save Sandbox Defaults to persist).".to_owned(),
                false,
            ));
            cx.notify();
        }
    }

    fn add_unix_socket(&mut self, cx: &mut Context<Self>) {
        self.ensure_sandbox_editors(cx);
        let Some(sb) = &self.sandbox_editors else {
            return;
        };
        let raw = sb.socket_path_editor.read(cx).text().trim().to_owned();
        if raw.is_empty() {
            self.feedback = Some(("Enter a Unix socket path to allow.".to_owned(), true));
            cx.notify();
            return;
        }
        if !self.session_sockets.contains(&raw) {
            self.session_sockets.push(raw.clone());
        }
        sb.socket_path_editor.update(cx, TextEditor::clear);
        self.sandbox_dirty = true;
        self.feedback = Some((
            format!("Allowed Unix socket '{raw}' for this session (Save Defaults to persist)."),
            false,
        ));
        self.send_settings_command(
            UiCommand::UpdateSandboxPolicy {
                update: SandboxPolicyUpdate::AllowSocket(PathBuf::from(raw)),
            },
            cx,
        );
        cx.notify();
    }

    fn remove_unix_socket(&mut self, idx: usize, cx: &mut Context<Self>) {
        if idx < self.session_sockets.len() {
            self.session_sockets.remove(idx);
            self.sandbox_dirty = true;
            self.feedback = Some((
                "Removed socket from defaults (Save Sandbox Defaults to persist).".to_owned(),
                false,
            ));
            cx.notify();
        }
    }

    fn reset_sandbox_policy(&mut self, cx: &mut Context<Self>) {
        self.git_write_enabled = false;
        self.session_writable_paths.clear();
        self.session_read_paths.clear();
        self.session_sockets.clear();
        self.sandbox_dirty = false;
        self.hydrated_sandbox_key = None;
        self.feedback = Some(("Reset session sandbox overrides.".to_owned(), false));
        self.send_settings_command(
            UiCommand::UpdateSandboxPolicy {
                update: SandboxPolicyUpdate::Reset,
            },
            cx,
        );
        cx.notify();
    }

    fn save_sandbox_defaults(&mut self, cx: &mut Context<Self>) {
        let base = self.config_snapshot(cx).map(|snap| &snap.sandbox_prefs);
        let policy = build_sandbox_policy_config(
            base,
            &SandboxDefaultsDraft {
                allow_git_write: self.git_write_enabled,
                include_dev_caches: self.include_dev_caches,
                scrub_secrets: self.scrub_secrets,
                extra_writable_paths: self.session_writable_paths.clone(),
                allow_read_paths: self.session_read_paths.clone(),
                allow_unix_sockets: self.session_sockets.clone(),
            },
        );
        self.sandbox_dirty = false;
        self.hydrated_sandbox_key = None;
        self.feedback = Some(("Saved sandbox defaults to config.toml.".to_owned(), false));
        self.send_settings_command(
            UiCommand::SaveRuntimePreferences {
                patch: Box::new(RuntimePreferencesPatch {
                    sandbox_policy: Some(policy),
                    ..RuntimePreferencesPatch::default()
                }),
            },
            cx,
        );
        cx.notify();
    }

    // --- Section 5: Permissions actions ---

    fn add_permission_rule(&mut self, cx: &mut Context<Self>) {
        self.ensure_permissions_editors(cx);
        let Some(perms) = &self.permissions_editors else {
            return;
        };
        let pattern = perms.rule_pattern_editor.read(cx).text().to_owned();
        match build_permission_rule(
            self.rule_action,
            self.rule_hard_deny,
            self.rule_capability,
            &pattern,
        ) {
            Ok(rule) => {
                let id = rule.id.clone();
                perms.rule_pattern_editor.update(cx, TextEditor::clear);
                self.feedback = Some((format!("Added rule '{id}'."), false));
                self.send_settings_command(UiCommand::AddPermissionRule { rule }, cx);
                cx.notify();
            }
            Err(err) => {
                self.feedback = Some((err, true));
                cx.notify();
            }
        }
    }

    fn remove_permission_rule(&mut self, selector: &str, cx: &mut Context<Self>) {
        let cleaned = selector.trim().to_owned();
        if cleaned.is_empty() {
            self.feedback = Some(("Enter a rule ID or 1-based #index.".to_owned(), true));
            cx.notify();
            return;
        }
        self.feedback = Some((format!("Removed rule '{cleaned}'."), false));
        self.send_settings_command(UiCommand::RemovePermissionRule { selector: cleaned }, cx);
        cx.notify();
    }

    fn remove_permission_rule_from_input(&mut self, cx: &mut Context<Self>) {
        self.ensure_permissions_editors(cx);
        let Some(perms) = &self.permissions_editors else {
            return;
        };
        let selector = perms.remove_selector_editor.read(cx).text().to_owned();
        if !selector.trim().is_empty() {
            perms.remove_selector_editor.update(cx, TextEditor::clear);
        }
        self.remove_permission_rule(&selector, cx);
    }

    fn toggle_project_trust(&mut self, trust: bool, cx: &mut Context<Self>) {
        if trust
            && !self
                .config_snapshot(cx)
                .is_some_and(|s| s.has_project_config)
        {
            self.feedback = Some((
                "No project .medal.toml found in this workspace.".to_owned(),
                true,
            ));
            cx.notify();
            return;
        }
        self.feedback = Some((
            if trust {
                "Trusted project .medal.toml and reloading config.".to_owned()
            } else {
                "Revoked project .medal.toml trust and reloading config.".to_owned()
            },
            false,
        ));
        self.send_settings_command(
            UiCommand::ReloadConfig {
                trust_project: Some(trust),
            },
            cx,
        );
        cx.notify();
    }

    // --- Section 6: Skills & Runtime actions ---

    fn save_runtime_preferences(&mut self, cx: &mut Context<Self>) {
        self.ensure_runtime_editors(cx);
        let Some(runtime) = &self.runtime_editors else {
            return;
        };
        let draft = RuntimePreferencesDraft {
            load_skills: self.runtime_load_skills,
            load_project_memory: self.runtime_load_project_memory,
            strict_read_before_edit: self.runtime_strict_read_before_edit,
            synthesize_on_max_steps: self.runtime_synthesize_on_max_steps,
            max_tokens: runtime.max_tokens_editor.read(cx).text().to_owned(),
            max_turn_steps: runtime.max_turn_steps_editor.read(cx).text().to_owned(),
            max_subagent_steps: runtime.max_subagent_steps_editor.read(cx).text().to_owned(),
            max_provider_retries: runtime
                .max_provider_retries_editor
                .read(cx)
                .text()
                .to_owned(),
            subagent_timeout_secs: runtime.subagent_timeout_editor.read(cx).text().to_owned(),
            resume: self.runtime_resume,
        };
        match build_runtime_preferences_patch(&draft) {
            Ok(patch) => {
                self.feedback = Some(("Saved runtime preferences.".to_owned(), false));
                self.send_settings_command(
                    UiCommand::SaveRuntimePreferences {
                        patch: Box::new(patch),
                    },
                    cx,
                );
                cx.notify();
            }
            Err(err) => {
                self.feedback = Some((err, true));
                cx.notify();
            }
        }
    }

    fn save_label(&self) -> Option<&'static str> {
        match self.active_section {
            SettingsSection::Models => Some("Save Model Defaults"),
            SettingsSection::Approver => Some("Save Policy"),
            SettingsSection::Sandbox => Some("Save Sandbox Defaults"),
            SettingsSection::Runtime => Some("Save Runtime"),
            SettingsSection::Appearance | SettingsSection::Permissions => None,
        }
    }

    fn save_section(&mut self, cx: &mut Context<Self>) {
        match self.active_section {
            SettingsSection::Models => self.save_default_settings(cx),
            SettingsSection::Approver => self.save_approval_policy(cx),
            SettingsSection::Sandbox => self.save_sandbox_defaults(cx),
            SettingsSection::Runtime => self.save_runtime_preferences(cx),
            SettingsSection::Appearance | SettingsSection::Permissions => {}
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.has_composing_editor(cx) {
            return;
        }
        let mods = event.keystroke.modifiers;
        if event.keystroke.key == "s"
            && mods.platform
            && !mods.control
            && !mods.alt
            && !mods.shift
            && self.save_label().is_some()
        {
            cx.stop_propagation();
            self.save_section(cx);
            return;
        }
        if event.keystroke.key == "escape"
            && !mods.platform
            && !mods.control
            && !mods.alt
            && !mods.shift
        {
            cx.stop_propagation();
            cx.emit(SettingsModalEvent::Close);
        }
    }

    // --- Left Category Rail ---

    fn render_category_rail(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> impl IntoElement {
        let provider_ready = self.session.read(cx).model.provider_ready;
        let mut rail = div()
            .id("settings-navigation")
            .overflow_y_scroll()
            .occlude()
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .w(px(176.0))
            .flex_shrink_0()
            .h_full()
            .bg(theme.bg_sidebar)
            .flex()
            .flex_col()
            .gap(px(2.0))
            .p(MedalTheme::space_3())
            .child(
                div()
                    .px(MedalTheme::space_2())
                    .pt(px(2.0))
                    .pb(MedalTheme::space_3())
                    .text_size(MedalTheme::text_md())
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.text_primary)
                    .child("Settings"),
            );

        for section in SettingsSection::ALL {
            if section != SettingsSection::Appearance
                && self
                    .session
                    .read(cx)
                    .model
                    .workspace_root
                    .as_os_str()
                    .is_empty()
            {
                continue;
            }
            let active = self.active_section == section;
            let show_attention = section == SettingsSection::Models && !provider_ready;
            let (bg, text_color, icon_color, weight) = if active {
                (
                    theme.accent_subtle,
                    theme.accent,
                    theme.accent,
                    FontWeight::SEMIBOLD,
                )
            } else {
                (
                    theme.bg_canvas.opacity(0.0),
                    theme.text_secondary,
                    theme.text_muted,
                    FontWeight::MEDIUM,
                )
            };

            rail = rail.child(
                div()
                    .id(SharedString::from(format!(
                        "settings-rail-{}",
                        section.label()
                    )))
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(MedalTheme::space_2())
                    .px(MedalTheme::space_2())
                    .py(px(9.0))
                    .flex_shrink_0()
                    .rounded(MedalTheme::radius_md())
                    .bg(bg)
                    .text_size(MedalTheme::text_sm())
                    .font_weight(weight)
                    .text_color(text_color)
                    .cursor_pointer()
                    .hover(|s| {
                        if active {
                            s.bg(theme.accent_subtle).text_color(theme.accent)
                        } else {
                            s.bg(theme.bg_surface_hover).text_color(theme.text_primary)
                        }
                    })
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.select_section(section, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_2())
                            .min_w_0()
                            .child(icons::icon_sm(section_rail_icon(section), icon_color))
                            .child(div().truncate().child(section_rail_label(section))),
                    )
                    .when(show_attention, |el| {
                        el.child(chrome::status_dot(BadgeTone::Warning, theme))
                    }),
            );
        }

        rail
    }

    // --- Section 1: Appearance ---

    #[allow(clippy::too_many_lines)]
    fn render_appearance_section(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> gpui::Div {
        let prefs = &self.app_state.read(cx).preferences;
        let current_pref = prefs.theme;
        let notifications_enabled = prefs.notifications_enabled;

        let mut theme_cards = div().flex().items_center().gap(MedalTheme::space_2());
        for (pref, desc) in [
            (ThemePreference::System, "Match macOS"),
            (ThemePreference::Dark, "Obsidian"),
            (ThemePreference::Light, "Porcelain"),
        ] {
            let selected = current_pref == pref;
            let icon_color = if selected {
                theme.accent
            } else {
                theme.text_secondary
            };
            theme_cards = theme_cards.child(
                div()
                    .id(SharedString::from(format!(
                        "settings-theme-{}",
                        pref.label()
                    )))
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .p(MedalTheme::space_3())
                    .rounded(MedalTheme::radius_md())
                    .bg(if selected {
                        theme.accent_subtle
                    } else {
                        theme.bg_canvas
                    })
                    .border_1()
                    .border_color(if selected {
                        theme.accent_border
                    } else {
                        theme.border_subtle
                    })
                    .cursor_pointer()
                    .hover(|s| {
                        if selected {
                            s.bg(theme.accent_subtle).border_color(theme.accent)
                        } else {
                            s.bg(theme.bg_surface_hover)
                                .border_color(theme.border_strong)
                        }
                    })
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.feedback = Some((format!("Theme set to {}.", pref.label()), false));
                        cx.emit(SettingsModalEvent::SetThemePreference(pref));
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(MedalTheme::space_1())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(icons::icon_sm(theme_preference_icon(pref), icon_color))
                                    .child(
                                        div()
                                            .text_size(MedalTheme::text_sm())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if selected {
                                                theme.accent
                                            } else {
                                                theme.text_primary
                                            })
                                            .child(pref.label()),
                                    ),
                            )
                            .when(selected, |el| {
                                el.child(chrome::badge("Active", BadgeTone::Accent, theme))
                            }),
                    )
                    .child(
                        div()
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_muted)
                            .child(desc),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .gap(MedalTheme::space_3())
            .child(
                group_card(theme)
                    .child(card_heading("Theme", theme))
                    .child(theme_cards),
            )
            .child(group_card(theme).child(toggle_row_with_icon(
                "settings-notifications-toggle",
                if notifications_enabled {
                    IconName::Bell
                } else {
                    IconName::BellOff
                },
                if notifications_enabled {
                    theme.accent
                } else {
                    theme.text_muted
                },
                "Desktop Notifications",
                "Alert when approvals, questions, or turns finish in background.",
                notifications_enabled,
                theme,
                cx.listener(move |this, _ev, _window, cx| {
                    let next = !notifications_enabled;
                    this.app_state.update(cx, |state, cx| {
                        state.set_notifications_enabled(next, cx);
                    });
                    this.feedback = Some((
                        if next {
                            "Desktop notifications enabled.".to_owned()
                        } else {
                            "Desktop notifications muted.".to_owned()
                        },
                        false,
                    ));
                    cx.notify();
                }),
            )))
    }

    #[allow(clippy::too_many_lines)]
    fn render_enabled_models_card(
        &self,
        models_ed: &ModelsSectionEditors,
        theme: &MedalTheme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let enabled_count = self.app_state.read(cx).preferences.enabled_models.len();
        let entry_count = self.cached_enabled_entries.len();
        let has_query = !self.enabled_models_query.is_empty();

        let mut filter_pills = div().flex().items_center().gap(MedalTheme::space_1());
        for filter in EnabledModelFilter::ALL {
            let active = self.enabled_models_filter == filter;
            let pill_label = if filter == EnabledModelFilter::Enabled {
                format!("{} ({enabled_count})", filter.label())
            } else {
                filter.label().to_owned()
            };
            filter_pills = filter_pills.child(
                chrome::interactive_pill(
                    SharedString::from(format!("settings-enabled-filter-{}", filter.slug())),
                    pill_label,
                    BadgeTone::Accent,
                    active,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    if this.enabled_models_filter != filter {
                        this.enabled_models_filter = filter;
                        this.enabled_models_scroll
                            .scroll_to_item(0, ScrollStrategy::Top);
                        cx.notify();
                    }
                })),
            );
        }

        let clear_search_btn = has_query.then(|| {
            chrome::svg_icon_button_sized(
                "settings-enabled-models-clear-search",
                IconName::X,
                px(12.0),
                ButtonVariant::Ghost,
                theme,
            )
            .size(px(24.0))
            .on_click(cx.listener(|this, _ev, _window, cx| {
                this.enabled_models_query.clear();
                if let Some(m) = &this.models_editors {
                    m.enabled_model_search_editor.update(cx, TextEditor::clear);
                }
                cx.notify();
            }))
        });

        let list_body: gpui::AnyElement = if entry_count == 0 {
            let empty_msg = match self.enabled_models_filter {
                EnabledModelFilter::Enabled if !has_query => {
                    "No models enabled yet. Switch to All or Configured to enable models."
                }
                EnabledModelFilter::Ready if !has_query => {
                    "No configured providers yet. Add credentials above or switch to All."
                }
                _ => "No models match your search.",
            };
            div()
                .w_full()
                .px(MedalTheme::space_3())
                .py(MedalTheme::space_3())
                .rounded(MedalTheme::radius_md())
                .bg(theme.bg_canvas)
                .border_1()
                .border_color(theme.border_subtle)
                .text_size(MedalTheme::text_xs())
                .text_color(theme.text_muted)
                .child(empty_msg)
                .into_any_element()
        } else {
            let theme_copy = *theme;
            let clamped_rows = f32::from(u16::try_from(entry_count).unwrap_or(u16::MAX));
            let content_h = clamped_rows * SETTINGS_MODEL_ROW_HEIGHT_PX + 8.0;
            let is_scrollable = content_h > 264.0;
            let list_h = px(content_h.clamp(SETTINGS_MODEL_ROW_HEIGHT_PX, 264.0));
            div()
                .id("settings-enabled-models-list-box")
                .debug_selector(|| "settings-enabled-models-list-box".into())
                .w_full()
                .rounded(MedalTheme::radius_md())
                .bg(theme.bg_canvas)
                .border_1()
                .border_color(theme.border_subtle)
                .overflow_hidden()
                .when(is_scrollable, |el| {
                    el.occlude()
                        .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                })
                .child(
                    uniform_list(
                        "settings-enabled-models-list",
                        entry_count,
                        cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                            let mut rows = Vec::with_capacity(range.len());
                            for row_idx in range {
                                if let Some(entry) = this.cached_enabled_entries.get(row_idx) {
                                    rows.push(this.render_enabled_model_row(
                                        row_idx,
                                        entry,
                                        &theme_copy,
                                        cx,
                                    ));
                                }
                            }
                            rows
                        }),
                    )
                    .track_scroll(self.enabled_models_scroll.clone())
                    .w_full()
                    .h(list_h)
                    .p(px(4.0)),
                )
                .into_any_element()
        };

        group_card(theme)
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
                            .child(card_heading("Enabled Models", theme))
                            .child(chrome::badge(
                                format!("{enabled_count} enabled"),
                                if enabled_count > 0 {
                                    BadgeTone::Accent
                                } else {
                                    BadgeTone::Neutral
                                },
                                theme,
                            )),
                    )
                    .child(
                        chrome::svg_icon_button_sized(
                            "settings-enabled-models-refresh",
                            IconName::RefreshCw,
                            px(13.0),
                            ButtonVariant::Ghost,
                            theme,
                        )
                        .on_click(cx.listener(
                            |_this, _ev, _window, cx| {
                                cx.emit(SettingsModalEvent::SendCommand(UiCommand::RefreshCatalog));
                            },
                        )),
                    ),
            )
            .child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .child("Enable models here to make them available in the composer model menu."),
            )
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap(MedalTheme::space_2())
                    .child(icons::icon_xs(IconName::Search, theme.text_muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(models_ed.enabled_model_search_editor.clone()),
                    )
                    .children(clear_search_btn),
            )
            .child(filter_pills)
            .child(list_body)
    }

    #[allow(clippy::too_many_lines)]
    fn render_enabled_model_row(
        &self,
        row_idx: usize,
        entry: &EnabledModelEntry,
        theme: &MedalTheme,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let (
            qualified_id,
            provider_id,
            model_id,
            display_name,
            context_window,
            supports_thinking,
            auth_ready,
        ) = match entry {
            EnabledModelEntry::Catalog(idx) => {
                let Some(choice) = self.cached_enabled_catalog.get(*idx) else {
                    return div().w_full().h(px(SETTINGS_MODEL_ROW_HEIGHT_PX));
                };
                (
                    choice.qualified_id(),
                    choice.provider_id.clone(),
                    choice.model_id.clone(),
                    choice.display_name.clone(),
                    (choice.context_window > 0).then_some(choice.context_window),
                    choice.supports_thinking,
                    choice.auth_ready,
                )
            }
            EnabledModelEntry::Extra {
                qualified_id,
                provider_id,
                model_id,
                context_window,
                supports_thinking,
                auth_ready,
            } => (
                qualified_id.clone(),
                provider_id.clone(),
                model_id.clone(),
                String::new(),
                *context_window,
                *supports_thinking,
                *auth_ready,
            ),
        };

        let is_enabled = self.app_state.read(cx).is_model_enabled(&qualified_id);
        let toggle_spec = qualified_id.clone();
        let selector_spec = qualified_id;
        let provider_tone = if auth_ready {
            BadgeTone::Accent
        } else {
            BadgeTone::Neutral
        };
        let hover_bg = theme.bg_surface_hover;

        let mut title_stack = div()
            .flex()
            .flex_col()
            .min_w_0()
            .flex_1()
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(MedalTheme::text_sm())
                    .font_weight(if is_enabled {
                        FontWeight::SEMIBOLD
                    } else {
                        FontWeight::MEDIUM
                    })
                    .text_color(theme.text_primary)
                    .child(model_id.clone()),
            );

        if !display_name.is_empty() && display_name != model_id {
            title_stack = title_stack.child(
                div()
                    .w_full()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .child(display_name),
            );
        }

        let mut right = div().flex().flex_shrink_0().items_center().gap(px(6.0));
        if let Some(ctx) = context_window {
            right = right.child(chrome::badge(
                format_context_window(ctx),
                BadgeTone::Neutral,
                theme,
            ));
        }
        if supports_thinking {
            right = right.child(chrome::badge("Thinking", BadgeTone::Info, theme));
        }
        right = right.child(chrome::toggle_switch_track(is_enabled, theme));

        div()
            .w_full()
            .h(px(SETTINGS_MODEL_ROW_HEIGHT_PX))
            .pb(px(2.0))
            .child(
                div()
                    .id(("settings-enabled-model-row", row_idx))
                    .debug_selector(move || format!("settings-model-toggle-{selector_spec}"))
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(MedalTheme::space_2())
                    .px(MedalTheme::space_2())
                    .rounded(MedalTheme::radius_md())
                    .when(is_enabled, |el| el.bg(theme.accent_subtle.opacity(0.45)))
                    .cursor_pointer()
                    .hover(move |s| s.bg(hover_bg))
                    .on_click(cx.listener(move |this, _ev, _window, cx| {
                        this.toggle_enabled_model(&toggle_spec, cx);
                    }))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_2())
                            .min_w_0()
                            .flex_1()
                            .child(chrome::badge(provider_id, provider_tone, theme))
                            .child(title_stack),
                    )
                    .child(right),
            )
    }

    // --- Section 2: Models & Providers ---

    #[allow(clippy::too_many_lines)]
    fn render_models_section(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> gpui::Div {
        let Some(models_ed) = &self.models_editors else {
            return div();
        };
        let enabled_models_card = self.render_enabled_models_card(models_ed, theme, cx);
        let catalog_count = self
            .config_snapshot(cx)
            .map(|snap| snap.catalog_model_count)
            .filter(|&n| n > 0)
            .unwrap_or_else(|| {
                let app_len = self.app_state.read(cx).catalog_models.len();
                if app_len > 0 {
                    app_len
                } else {
                    self.session.read(cx).model.catalog_models.len()
                }
            });
        let last_sync = self.session.read(cx).model.last_models_sync.clone();
        let custom_models: Vec<(String, CustomModelConfig)> =
            self.config_snapshot(cx).map_or_else(Vec::new, |snap| {
                snap.custom_models
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            });

        // Defaults & Catalog card
        let mut effort_row = div().flex().flex_wrap().gap(MedalTheme::space_1());
        for &(val, label) in EFFORT_OPTIONS {
            let active = self.default_effort == val;
            effort_row = effort_row.child(
                chrome::interactive_pill(
                    SharedString::from(format!("settings-def-effort-{label}")),
                    label,
                    BadgeTone::Accent,
                    active,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    val.clone_into(&mut this.default_effort);
                    cx.notify();
                })),
            );
        }

        let cache_row = div()
            .flex()
            .items_center()
            .gap(MedalTheme::space_1())
            .child(
                chrome::interactive_pill(
                    "settings-cache-standard",
                    "Standard",
                    BadgeTone::Accent,
                    self.default_cache_ttl == CacheTtl::Standard,
                    theme,
                )
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.default_cache_ttl = CacheTtl::Standard;
                    cx.notify();
                })),
            )
            .child(
                chrome::interactive_pill(
                    "settings-cache-extended",
                    "Extended",
                    BadgeTone::Accent,
                    self.default_cache_ttl == CacheTtl::Extended,
                    theme,
                )
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.default_cache_ttl = CacheTtl::Extended;
                    cx.notify();
                })),
            );

        let sync_badge: Option<(SharedString, BadgeTone)> = if self.models_syncing {
            Some((SharedString::from("Syncing..."), BadgeTone::Info))
        } else {
            match &last_sync {
                Some(Ok(count)) => Some((
                    SharedString::from(format!("Synced {count}")),
                    BadgeTone::Success,
                )),
                Some(Err(_)) => Some((SharedString::from("Sync failed"), BadgeTone::Danger)),
                None => None,
            }
        };

        let mut defaults_card = group_card(theme)
            .child(card_heading("Defaults & Catalog", theme))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(MedalTheme::space_2())
                    .child(div().flex_1().min_w_0().child(labeled_field(
                        "Default Provider",
                        models_ed.default_provider_editor.clone(),
                        theme,
                    )))
                    .child(div().flex_1().min_w_0().child(labeled_field(
                        "Default Model",
                        models_ed.default_model_editor.clone(),
                        theme,
                    ))),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(MedalTheme::space_1())
                    .child(field_label("Default Reasoning Effort", theme))
                    .child(effort_row),
            )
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
                            .child(field_label("Prompt Cache TTL", theme))
                            .child(cache_row),
                    ),
            )
            .child(chrome::divider(theme))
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
                            .min_w_0()
                            .child(
                                div()
                                    .text_size(MedalTheme::text_sm())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text_primary)
                                    .child("models.dev Catalog"),
                            )
                            .child(chrome::badge(
                                format!("{catalog_count} models"),
                                BadgeTone::Neutral,
                                theme,
                            ))
                            .when_some(sync_badge, |el, (label, tone)| {
                                el.child(chrome::badge(label, tone, theme))
                            }),
                    )
                    .child(
                        chrome::button(
                            "settings-sync-models-dev-btn",
                            if self.models_syncing {
                                "Syncing..."
                            } else {
                                "Sync models.dev"
                            },
                            ButtonVariant::Secondary,
                            ButtonSize::Sm,
                            theme,
                        )
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.sync_models_dev(cx);
                        })),
                    ),
            );

        if let Some(Err(err)) = &last_sync {
            defaults_card = defaults_card.child(
                div()
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.danger)
                    .child(err.clone()),
            );
        }

        // Custom Models card
        let mut custom_list = div().flex().flex_col().gap(MedalTheme::space_1());
        if custom_models.is_empty() {
            custom_list = custom_list.child(
                div()
                    .px(MedalTheme::space_3())
                    .py(MedalTheme::space_2())
                    .rounded(MedalTheme::radius_md())
                    .bg(theme.bg_canvas)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .child("No custom models configured."),
            );
        } else {
            for (idx, (id, cfg)) in custom_models.iter().enumerate() {
                let id_edit = id.clone();
                let cfg_edit = cfg.clone();
                let id_remove = id.clone();

                let mut meta = div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(MedalTheme::space_1())
                    .min_w_0()
                    .child(
                        div()
                            .font_family(MedalTheme::mono_font())
                            .text_size(MedalTheme::text_xs())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary)
                            .child(id.clone()),
                    );
                if let Some(provider) = &cfg.provider {
                    meta = meta.child(chrome::badge(provider.clone(), BadgeTone::Accent, theme));
                }
                if let Some(proto) = cfg.protocol {
                    meta = meta.child(chrome::badge(
                        wire_protocol_label(proto),
                        BadgeTone::Info,
                        theme,
                    ));
                }
                if let Some(ctx) = cfg.context_window {
                    meta = meta.child(chrome::badge(
                        format_context_window(ctx),
                        BadgeTone::Neutral,
                        theme,
                    ));
                }
                if cfg.supports_thinking == Some(true) {
                    meta = meta.child(chrome::badge("Thinking", BadgeTone::Success, theme));
                }

                let mut left = div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .min_w_0()
                    .flex_1()
                    .child(meta);
                if let Some(url) = &cfg.base_url {
                    left = left.child(
                        div()
                            .font_family(MedalTheme::mono_font())
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_muted)
                            .truncate()
                            .child(url.clone()),
                    );
                }

                custom_list = custom_list.child(
                    div()
                        .id(("settings-custom-model-row", idx))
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
                        .child(left)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(MedalTheme::space_1())
                                .child(
                                    chrome::button(
                                        ("settings-custom-model-edit", idx),
                                        "Edit",
                                        ButtonVariant::Ghost,
                                        ButtonSize::Sm,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev, _window, cx| {
                                            this.load_custom_model_for_edit(
                                                id_edit.clone(),
                                                &cfg_edit,
                                                cx,
                                            );
                                        },
                                    )),
                                )
                                .child(
                                    chrome::button(
                                        ("settings-custom-model-remove", idx),
                                        "Remove",
                                        ButtonVariant::Ghost,
                                        ButtonSize::Sm,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev, _window, cx| {
                                            this.remove_custom_model(id_remove.clone(), cx);
                                        },
                                    )),
                                ),
                        ),
                );
            }
        }

        let mut proto_pills = div().flex().flex_wrap().gap(MedalTheme::space_1());
        for &(proto, label, slug) in CUSTOM_MODEL_PROTOCOLS {
            let active = self.custom_model_protocol == proto;
            proto_pills = proto_pills.child(
                chrome::interactive_pill(
                    SharedString::from(format!("settings-cm-proto-{slug}")),
                    label,
                    BadgeTone::Info,
                    active,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.custom_model_protocol = proto;
                    cx.notify();
                })),
            );
        }

        let cm_heading = if let Some(editing) = &self.editing_custom_model_id {
            format!("Edit Custom Model ({editing})")
        } else {
            "Custom Models".to_owned()
        };

        let custom_models_card = group_card(theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(MedalTheme::text_sm())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text_primary)
                            .child(cm_heading),
                    )
                    .child(chrome::badge(
                        format!("{}", custom_models.len()),
                        BadgeTone::Neutral,
                        theme,
                    )),
            )
            .child(custom_list)
            .child(chrome::divider(theme))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(MedalTheme::space_2())
                    .child(div().flex_1().min_w_0().child(labeled_field(
                        "Model ID",
                        models_ed.custom_model_id_editor.clone(),
                        theme,
                    )))
                    .child(div().flex_1().min_w_0().child(labeled_field(
                        "Provider",
                        models_ed.custom_model_provider_editor.clone(),
                        theme,
                    ))),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(MedalTheme::space_1())
                    .child(field_label("Wire Protocol", theme))
                    .child(proto_pills),
            )
            .child(labeled_field(
                "Base URL",
                models_ed.custom_model_base_url_editor.clone(),
                theme,
            ))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(MedalTheme::space_2())
                    .child(div().flex_1().min_w_0().child(labeled_field(
                        "Context Window",
                        models_ed.custom_model_context_editor.clone(),
                        theme,
                    )))
                    .child(div().flex_1().min_w_0().child(labeled_field(
                        "Max Output Tokens",
                        models_ed.custom_model_max_out_editor.clone(),
                        theme,
                    ))),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap(MedalTheme::space_2())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_2())
                            .child(
                                chrome::interactive_pill(
                                    "settings-cm-thinking-toggle",
                                    if self.custom_model_thinking {
                                        "Thinking: On"
                                    } else {
                                        "Thinking: Off"
                                    },
                                    BadgeTone::Accent,
                                    self.custom_model_thinking,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |this, _ev, _window, cx| {
                                        this.custom_model_thinking = !this.custom_model_thinking;
                                        cx.notify();
                                    },
                                )),
                            )
                            .child(
                                chrome::interactive_pill(
                                    "settings-cm-reasoning-toggle",
                                    if self.custom_model_preserve_reasoning {
                                        "Preserve Reasoning: On"
                                    } else {
                                        "Preserve Reasoning: Off"
                                    },
                                    BadgeTone::Info,
                                    self.custom_model_preserve_reasoning,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |this, _ev, _window, cx| {
                                        this.custom_model_preserve_reasoning =
                                            !this.custom_model_preserve_reasoning;
                                        cx.notify();
                                    },
                                )),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_2())
                            .when(self.editing_custom_model_id.is_some(), |el| {
                                el.child(
                                    chrome::button(
                                        "settings-cm-clear-btn",
                                        "Cancel",
                                        ButtonVariant::Ghost,
                                        ButtonSize::Sm,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        |this, _ev, _window, cx| {
                                            this.clear_custom_model_form(cx);
                                        },
                                    )),
                                )
                            })
                            .child(
                                chrome::button(
                                    "settings-cm-save-btn",
                                    "Save Model",
                                    ButtonVariant::Primary,
                                    ButtonSize::Sm,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |this, _ev, _window, cx| {
                                        this.save_custom_model(cx);
                                    },
                                )),
                            ),
                    ),
            );

        div()
            .flex()
            .flex_col()
            .gap(MedalTheme::space_3())
            .child(models_ed.auth_panel.clone())
            .child(enabled_models_card)
            .child(defaults_card)
            .child(custom_models_card)
    }

    // --- Section 3: Approver ---

    #[allow(clippy::too_many_lines)]
    fn render_approver_section(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> gpui::Div {
        let Some(approver_ed) = &self.approver_editors else {
            return div();
        };
        let approval = self.current_approval_config(cx);
        let session_model = &self.session.read(cx).model;
        let sandbox_enabled = session_model.sandbox_enabled;
        let policy_mode = session_model.policy_mode;
        let last_test = session_model.last_approver_test.clone();

        let delegated_blocked = !sandbox_enabled
            || matches!(policy_mode, PolicyMode::Yolo | PolicyMode::BypassApprovals);

        let mut active_pills = div().flex().flex_wrap().gap(MedalTheme::space_1()).child(
            chrome::interactive_pill(
                "approver-active-human",
                "human",
                BadgeTone::Accent,
                self.approver_active == "human",
                theme,
            )
            .on_click(cx.listener(|this, _ev, _window, cx| {
                "human".clone_into(&mut this.approver_active);
                cx.notify();
            })),
        );

        for name in approval.providers.keys() {
            let is_active = self.approver_active == *name;
            let name_click = name.clone();
            active_pills = active_pills.child(
                chrome::interactive_pill(
                    SharedString::from(format!("approver-active-{name}")),
                    name.clone(),
                    BadgeTone::Accent,
                    is_active,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.approver_active.clone_from(&name_click);
                    cx.notify();
                })),
            );
        }

        let mut policy_card = group_card(theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(MedalTheme::space_2())
                    .child(card_heading("Delegated Approval Policy", theme))
                    .when(delegated_blocked, |el| {
                        el.child(chrome::badge(
                            "Requires Sandbox & Non-Bypass Mode",
                            BadgeTone::Warning,
                            theme,
                        ))
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(MedalTheme::space_1())
                    .child(field_label("Active Approver", theme))
                    .child(active_pills),
            )
            .child(
                div()
                    .flex()
                    .items_end()
                    .gap(MedalTheme::space_3())
                    .child(div().w(px(140.0)).child(labeled_field(
                        "Timeout (1-300s)",
                        approver_ed.timeout_editor.clone(),
                        theme,
                    )))
                    .child(div().flex_1()),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(MedalTheme::space_2())
                    .child(fallback_row(
                        "on-timeout",
                        "On Timeout",
                        self.approver_on_timeout,
                        theme,
                        cx.listener(|this, _ev, _window, cx| {
                            this.approver_on_timeout = Fallback::Deny;
                            cx.notify();
                        }),
                        cx.listener(|this, _ev, _window, cx| {
                            this.approver_on_timeout = Fallback::Human;
                            cx.notify();
                        }),
                    ))
                    .child(fallback_row(
                        "on-error",
                        "On Error",
                        self.approver_on_error,
                        theme,
                        cx.listener(|this, _ev, _window, cx| {
                            this.approver_on_error = Fallback::Deny;
                            cx.notify();
                        }),
                        cx.listener(|this, _ev, _window, cx| {
                            this.approver_on_error = Fallback::Human;
                            cx.notify();
                        }),
                    ))
                    .child(fallback_row(
                        "on-escalate",
                        "On Escalate",
                        self.approver_on_escalate,
                        theme,
                        cx.listener(|this, _ev, _window, cx| {
                            this.approver_on_escalate = Fallback::Deny;
                            cx.notify();
                        }),
                        cx.listener(|this, _ev, _window, cx| {
                            this.approver_on_escalate = Fallback::Human;
                            cx.notify();
                        }),
                    ))
                    .child(fallback_row(
                        "on-restricted",
                        "On Restricted",
                        self.approver_on_restricted,
                        theme,
                        cx.listener(|this, _ev, _window, cx| {
                            this.approver_on_restricted = Fallback::Deny;
                            cx.notify();
                        }),
                        cx.listener(|this, _ev, _window, cx| {
                            this.approver_on_restricted = Fallback::Human;
                            cx.notify();
                        }),
                    )),
            );

        if self.approver_testing || last_test.is_some() {
            policy_card = policy_card.child(render_approver_test_box(
                self.approver_testing,
                last_test.as_ref(),
                theme,
            ));
        }

        // Saved profiles card
        let mut profiles_list = div().flex().flex_col().gap(MedalTheme::space_1());
        if approval.providers.is_empty() {
            profiles_list = profiles_list.child(
                div()
                    .px(MedalTheme::space_3())
                    .py(MedalTheme::space_2())
                    .rounded(MedalTheme::radius_md())
                    .bg(theme.bg_canvas)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .child("No reviewer profiles saved."),
            );
        } else {
            for (idx, (name, reviewer)) in approval.providers.iter().enumerate() {
                let is_active = approval.provider == *name;
                let (kind_label, kind_tone) = match reviewer {
                    Reviewer::Cli { .. } => ("CLI", BadgeTone::Info),
                    Reviewer::Agent { .. } => ("Agent", BadgeTone::Accent),
                    Reviewer::Command { .. } => ("Command", BadgeTone::Neutral),
                    Reviewer::LegacyPi { .. } | Reviewer::LegacyCodex { .. } => {
                        ("Retired", BadgeTone::Warning)
                    }
                };
                let name_active = name.clone();
                let name_test = name.clone();
                let name_remove = name.clone();

                profiles_list = profiles_list.child(
                    div()
                        .id(("approver-profile-row", idx))
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(MedalTheme::space_2())
                        .px(MedalTheme::space_3())
                        .py(MedalTheme::space_2())
                        .rounded(MedalTheme::radius_md())
                        .bg(theme.bg_canvas)
                        .border_1()
                        .border_color(if is_active {
                            theme.accent_border
                        } else {
                            theme.border_subtle
                        })
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .min_w_0()
                                .flex_1()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(MedalTheme::space_1())
                                        .child(
                                            div()
                                                .font_family(MedalTheme::mono_font())
                                                .text_size(MedalTheme::text_xs())
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.text_primary)
                                                .child(name.clone()),
                                        )
                                        .child(chrome::badge(kind_label, kind_tone, theme))
                                        .when(is_active, |el| {
                                            el.child(chrome::badge(
                                                "Active",
                                                BadgeTone::Accent,
                                                theme,
                                            ))
                                        }),
                                )
                                .child(
                                    div()
                                        .font_family(MedalTheme::mono_font())
                                        .text_size(MedalTheme::text_xs())
                                        .text_color(theme.text_muted)
                                        .truncate()
                                        .child(reviewer.description()),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(MedalTheme::space_1())
                                .when(!is_active, |el| {
                                    el.child(
                                        chrome::button(
                                            ("approver-set-active", idx),
                                            "Set Active",
                                            ButtonVariant::Secondary,
                                            ButtonSize::Sm,
                                            theme,
                                        )
                                        .on_click(
                                            cx.listener(move |this, _ev, _window, cx| {
                                                this.set_active_approver(name_active.clone(), cx);
                                            }),
                                        ),
                                    )
                                })
                                .child(
                                    chrome::button(
                                        ("approver-test-profile", idx),
                                        if self.approver_testing {
                                            "Testing..."
                                        } else {
                                            "Test"
                                        },
                                        ButtonVariant::Secondary,
                                        ButtonSize::Sm,
                                        theme,
                                    )
                                    .when(!self.approver_testing, |el| {
                                        el.on_click(cx.listener(move |this, _ev, _window, cx| {
                                            this.test_saved_approver(name_test.clone(), cx);
                                        }))
                                    })
                                    .when(self.approver_testing, |el| {
                                        el.opacity(0.55).cursor_default()
                                    }),
                                )
                                .child(
                                    chrome::button(
                                        ("approver-remove-profile", idx),
                                        "Remove",
                                        ButtonVariant::Ghost,
                                        ButtonSize::Sm,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        move |this, _ev, _window, cx| {
                                            this.remove_approver_profile(name_remove.clone(), cx);
                                        },
                                    )),
                                ),
                        ),
                );
            }
        }

        let profiles_card = group_card(theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(card_heading("Reviewer Profiles", theme))
                    .child(chrome::badge(
                        format!("{}", approval.providers.len()),
                        BadgeTone::Neutral,
                        theme,
                    )),
            )
            .child(profiles_list);

        // Add Reviewer Profile card
        let mut kind_pills = div().flex().items_center().gap(MedalTheme::space_1());
        for kind in ApproverKind::ALL {
            kind_pills = kind_pills.child(
                chrome::interactive_pill(
                    SharedString::from(format!("approver-kind-{}", kind.label())),
                    kind.label(),
                    BadgeTone::Accent,
                    self.approver_form_kind == kind,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.approver_form_kind = kind;
                    cx.notify();
                })),
            );
        }

        let mut add_card = group_card(theme)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(card_heading("Add Reviewer Profile", theme))
                    .child(kind_pills),
            )
            .child(labeled_field(
                "Profile Name",
                approver_ed.name_editor.clone(),
                theme,
            ));

        match self.approver_form_kind {
            ApproverKind::Cli => {
                add_card = add_card
                    .child(labeled_field(
                        "Command",
                        approver_ed.command_editor.clone(),
                        theme,
                    ))
                    .child(labeled_field(
                        "Args",
                        approver_ed.args_editor.clone(),
                        theme,
                    ))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(MedalTheme::space_2())
                            .child(div().flex_1().min_w_0().child(labeled_field(
                                "Pass Env",
                                approver_ed.pass_env_editor.clone(),
                                theme,
                            )))
                            .child(div().flex_1().min_w_0().child(labeled_field(
                                "Instructions File",
                                approver_ed.instructions_editor.clone(),
                                theme,
                            ))),
                    );
            }
            ApproverKind::Agent => {
                add_card = add_card
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(MedalTheme::space_2())
                            .child(div().flex_1().min_w_0().child(labeled_field(
                                "Provider",
                                approver_ed.agent_provider_editor.clone(),
                                theme,
                            )))
                            .child(div().flex_1().min_w_0().child(labeled_field(
                                "Model",
                                approver_ed.agent_model_editor.clone(),
                                theme,
                            ))),
                    )
                    .child(labeled_field(
                        "Instructions File",
                        approver_ed.instructions_editor.clone(),
                        theme,
                    ));
            }
            ApproverKind::Command => {
                add_card = add_card
                    .child(labeled_field(
                        "Command (Absolute Path)",
                        approver_ed.command_editor.clone(),
                        theme,
                    ))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(MedalTheme::space_2())
                            .child(div().flex_1().min_w_0().child(labeled_field(
                                "Args",
                                approver_ed.args_editor.clone(),
                                theme,
                            )))
                            .child(div().flex_1().min_w_0().child(labeled_field(
                                "Pass Env",
                                approver_ed.pass_env_editor.clone(),
                                theme,
                            ))),
                    );
            }
        }

        add_card = add_card.child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(MedalTheme::space_2())
                .when(self.approver_form_kind == ApproverKind::Cli, |el| {
                    el.child(
                        chrome::button(
                            "approver-test-draft-btn",
                            if self.approver_testing {
                                "Testing..."
                            } else {
                                "Test Draft"
                            },
                            ButtonVariant::Secondary,
                            ButtonSize::Md,
                            theme,
                        )
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            if !this.approver_testing {
                                this.test_cli_approver_draft(cx);
                            }
                        })),
                    )
                })
                .child(
                    chrome::button(
                        "approver-save-profile-btn",
                        "Save Profile",
                        ButtonVariant::Primary,
                        ButtonSize::Md,
                        theme,
                    )
                    .on_click(cx.listener(|this, _ev, _window, cx| {
                        this.save_approver_profile(cx);
                    })),
                ),
        );

        div()
            .flex()
            .flex_col()
            .gap(MedalTheme::space_3())
            .child(policy_card)
            .child(profiles_card)
            .child(add_card)
    }

    // --- Section 4: Sandbox ---

    #[allow(clippy::too_many_lines)]
    fn render_sandbox_section(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> gpui::Div {
        let Some(sandbox_ed) = &self.sandbox_editors else {
            return div();
        };
        let sandbox_enabled = self.config_snapshot(cx).map_or_else(
            || self.session.read(cx).model.sandbox_enabled,
            |s| s.sandbox_enabled,
        );
        let read_only = self.config_snapshot(cx).is_some_and(|s| s.read_only);

        let (status_badge, shield_icon, shield_color) = if !sandbox_enabled {
            (
                chrome::badge("Disabled", BadgeTone::Danger, theme),
                IconName::ShieldAlert,
                theme.danger,
            )
        } else if read_only {
            (
                chrome::badge("Read-Only", BadgeTone::Warning, theme),
                IconName::ShieldAlert,
                theme.warning,
            )
        } else {
            (
                chrome::badge("Active", BadgeTone::Success, theme),
                IconName::ShieldCheck,
                theme.success,
            )
        };

        div()
            .flex()
            .flex_col()
            .gap(MedalTheme::space_3())
            .child(
                group_card(theme)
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
                                    .flex_wrap()
                                    .gap(MedalTheme::space_2())
                                    .child(icons::icon_sm(shield_icon, shield_color))
                                    .child(card_heading("OS Process Sandbox", theme))
                                    .child(status_badge)
                                    .when(self.sandbox_dirty, |el| {
                                        el.child(chrome::badge(
                                            "Unsaved defaults",
                                            BadgeTone::Warning,
                                            theme,
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(MedalTheme::space_2())
                                    .child(
                                        chrome::button(
                                            "sandbox-reset-btn",
                                            "Reset Session",
                                            ButtonVariant::Secondary,
                                            ButtonSize::Sm,
                                            theme,
                                        )
                                        .on_click(cx.listener(
                                            |this, _ev, _window, cx| {
                                                this.reset_sandbox_policy(cx);
                                            },
                                        )),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_muted)
                            .child(
                                "Session overrides (.git write and added paths) apply immediately; \
                                 click Save Sandbox Defaults to persist all toggles and path edits.",
                            ),
                    ),
            )
            .child(
                group_card(theme)
                    .child(toggle_row(
                        "sandbox-git-write-toggle",
                        ".git Write Access",
                        "Applies live to this session; .git/hooks and .git/config stay protected.",
                        self.git_write_enabled,
                        theme,
                        cx.listener(|this, _ev, _window, cx| {
                            this.toggle_git_write(!this.git_write_enabled, cx);
                        }),
                    ))
                    .child(chrome::divider(theme))
                    .child(toggle_row(
                        "sandbox-dev-caches-toggle",
                        "Include Dev Caches",
                        "Allow writes to existing Cargo, npm, Go, and XDG caches (saved default).",
                        self.include_dev_caches,
                        theme,
                        cx.listener(|this, _ev, _window, cx| {
                            this.include_dev_caches = !this.include_dev_caches;
                            this.sandbox_dirty = true;
                            this.feedback = Some((
                                "Updated dev cache default (Save Sandbox Defaults to persist)."
                                    .to_owned(),
                                false,
                            ));
                            cx.notify();
                        }),
                    ))
                    .child(chrome::divider(theme))
                    .child(toggle_row(
                        "sandbox-scrub-secrets-toggle",
                        "Scrub Secret Env Vars",
                        "Strip API keys and cloud tokens from child processes (saved default).",
                        self.scrub_secrets,
                        theme,
                        cx.listener(|this, _ev, _window, cx| {
                            this.scrub_secrets = !this.scrub_secrets;
                            this.sandbox_dirty = true;
                            this.feedback = Some((
                                "Updated secret scrubbing default (Save Sandbox Defaults to persist)."
                                    .to_owned(),
                                false,
                            ));
                            cx.notify();
                        }),
                    )),
            )
            .child(
                group_card(theme)
                    .child(Self::render_removable_path_group(
                        "Extra Writable Paths",
                        "sandbox-add-write-btn",
                        "sandbox-rm-write",
                        sandbox_ed.writable_path_editor.clone(),
                        &self.session_writable_paths,
                        BadgeTone::Accent,
                        theme,
                        cx.listener(|this, _ev, _window, cx| this.add_writable_path(cx)),
                        Self::remove_writable_path,
                        cx,
                    ))
                    .child(chrome::divider(theme))
                    .child(Self::render_removable_path_group(
                        "Allow Read Paths",
                        "sandbox-add-read-btn",
                        "sandbox-rm-read",
                        sandbox_ed.read_path_editor.clone(),
                        &self.session_read_paths,
                        BadgeTone::Info,
                        theme,
                        cx.listener(|this, _ev, _window, cx| this.add_read_path(cx)),
                        Self::remove_read_path,
                        cx,
                    ))
                    .child(chrome::divider(theme))
                    .child(Self::render_removable_path_group(
                        "Allowed Unix Sockets",
                        "sandbox-add-socket-btn",
                        "sandbox-rm-socket",
                        sandbox_ed.socket_path_editor.clone(),
                        &self.session_sockets,
                        BadgeTone::Warning,
                        theme,
                        cx.listener(|this, _ev, _window, cx| this.add_unix_socket(cx)),
                        Self::remove_unix_socket,
                        cx,
                    )),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_removable_path_group(
        label: &'static str,
        button_id: &'static str,
        remove_id_prefix: &'static str,
        editor: Entity<TextEditor>,
        paths: &[String],
        tone: BadgeTone,
        theme: &MedalTheme,
        on_add: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
        on_remove: fn(&mut Self, usize, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let mut group = div()
            .flex()
            .flex_col()
            .gap(MedalTheme::space_2())
            .child(field_label(label, theme))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(MedalTheme::space_2())
                    .child(div().flex_1().min_w_0().child(editor))
                    .child(
                        chrome::button(
                            button_id,
                            "Add",
                            ButtonVariant::Secondary,
                            ButtonSize::Md,
                            theme,
                        )
                        .on_click(on_add),
                    ),
            );

        if !paths.is_empty() {
            let mut chips = div()
                .flex()
                .flex_wrap()
                .gap(MedalTheme::space_1())
                .min_w_0();
            for (idx, path) in paths.iter().enumerate() {
                chips = chips.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(5.0))
                        .min_w_0()
                        .max_w(px(360.0))
                        .pl(px(8.0))
                        .pr(px(4.0))
                        .py(px(2.0))
                        .rounded_full()
                        .bg(theme.bg_canvas)
                        .border_1()
                        .border_color(theme.border)
                        .child(chrome::status_dot(tone, theme))
                        .child(
                            div()
                                .min_w_0()
                                .flex_1()
                                .font_family(MedalTheme::mono_font())
                                .text_size(MedalTheme::text_xs())
                                .text_color(theme.text_secondary)
                                .truncate()
                                .child(path.clone()),
                        )
                        .child(
                            div()
                                .id((remove_id_prefix, idx))
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .justify_center()
                                .size(px(16.0))
                                .rounded_full()
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.bg_surface_hover))
                                .on_click(cx.listener(move |this, _ev, _window, cx| {
                                    on_remove(this, idx, cx);
                                }))
                                .child(icons::icon_xs(IconName::X, theme.text_muted)),
                        ),
                );
            }
            group = group.child(chips);
        }

        group
    }

    // --- Section 5: Permissions ---

    #[allow(clippy::too_many_lines)]
    fn render_permissions_section(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> gpui::Div {
        let Some(perms_ed) = &self.permissions_editors else {
            return div();
        };
        let rules: Vec<PolicyRule> = self.permission_rules(cx).to_vec();
        let (has_project_cfg, trust_project) =
            self.config_snapshot(cx).map_or((false, false), |s| {
                (s.has_project_config, s.trust_project_config)
            });

        let mut action_row = div().flex().flex_wrap().gap(MedalTheme::space_1());
        for (action, hard_deny, label, tone) in [
            (PolicyAction::Allow, false, "Allow", BadgeTone::Success),
            (PolicyAction::Ask, false, "Ask", BadgeTone::Warning),
            (PolicyAction::Deny, false, "Deny", BadgeTone::Danger),
            (PolicyAction::Deny, true, "Hard Deny", BadgeTone::Danger),
        ] {
            let active = self.rule_action == action && self.rule_hard_deny == hard_deny;
            action_row = action_row.child(
                chrome::interactive_pill(
                    SharedString::from(format!("perm-action-{label}")),
                    label,
                    tone,
                    active,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.rule_action = action;
                    this.rule_hard_deny = hard_deny;
                    cx.notify();
                })),
            );
        }

        let mut cap_row = div().flex().flex_wrap().gap(MedalTheme::space_1());
        for &(cap, label, slug) in CAPABILITY_OPTIONS {
            let active = self.rule_capability == cap;
            cap_row = cap_row.child(
                chrome::interactive_pill(
                    SharedString::from(format!("perm-cap-{slug}")),
                    label,
                    BadgeTone::Info,
                    active,
                    theme,
                )
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.rule_capability = cap;
                    cx.notify();
                })),
            );
        }

        let mut rule_list = div().flex().flex_col().gap(MedalTheme::space_1());
        if rules.is_empty() {
            rule_list = rule_list.child(
                div()
                    .px(MedalTheme::space_3())
                    .py(MedalTheme::space_2())
                    .rounded(MedalTheme::radius_md())
                    .bg(theme.bg_canvas)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .text_size(MedalTheme::text_xs())
                    .text_color(theme.text_muted)
                    .child("No custom permission rules configured."),
            );
        } else {
            for (idx, rule) in rules.iter().enumerate() {
                let rule_id = rule.id.clone();
                let (action_label, action_tone) = match rule.action {
                    PolicyAction::Allow => ("Allow", BadgeTone::Success),
                    PolicyAction::Ask => ("Ask", BadgeTone::Warning),
                    PolicyAction::Deny if rule.hard_deny => ("Hard Deny", BadgeTone::Danger),
                    PolicyAction::Deny => ("Deny", BadgeTone::Danger),
                };

                let mut tags = div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(MedalTheme::space_1())
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .font_family(MedalTheme::mono_font())
                            .text_size(MedalTheme::text_xs())
                            .text_color(theme.text_muted)
                            .child(format!("#{}", idx + 1)),
                    )
                    .child(chrome::badge(action_label, action_tone, theme))
                    .child(chrome::badge(
                        capability_display_label(rule.capability),
                        BadgeTone::Info,
                        theme,
                    ));

                if let Some(pat) = &rule.tool_pattern {
                    tags = tags.child(chrome::badge(pat.clone(), BadgeTone::Neutral, theme));
                }
                tags = tags.child(
                    div()
                        .font_family(MedalTheme::mono_font())
                        .text_size(MedalTheme::text_xs())
                        .text_color(theme.text_secondary)
                        .truncate()
                        .child(rule.id.clone()),
                );

                rule_list = rule_list.child(
                    div()
                        .id(("perm-rule-row", idx))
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
                        .child(tags)
                        .child(
                            chrome::button(
                                ("perm-remove-row", idx),
                                "Remove",
                                ButtonVariant::Ghost,
                                ButtonSize::Sm,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |this, _ev, _window, cx| {
                                    this.remove_permission_rule(&rule_id, cx);
                                },
                            )),
                        ),
                );
            }
        }

        div()
            .flex()
            .flex_col()
            .gap(MedalTheme::space_3())
            .child(
                group_card(theme)
                    .child(card_heading("Add Permission Rule", theme))
                    .child(action_row)
                    .child(cap_row)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_2())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(perms_ed.rule_pattern_editor.clone()),
                            )
                            .child(
                                chrome::button(
                                    "perm-add-rule-btn",
                                    "Add Rule",
                                    ButtonVariant::Primary,
                                    ButtonSize::Md,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |this, _ev, _window, cx| {
                                        this.add_permission_rule(cx);
                                    },
                                )),
                            ),
                    ),
            )
            .child(
                group_card(theme)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(card_heading("Active Rules", theme))
                            .child(chrome::badge(
                                format!("{}", rules.len()),
                                BadgeTone::Neutral,
                                theme,
                            )),
                    )
                    .child(rule_list)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(MedalTheme::space_2())
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(perms_ed.remove_selector_editor.clone()),
                            )
                            .child(
                                chrome::button(
                                    "perm-remove-selector-btn",
                                    "Remove",
                                    ButtonVariant::Secondary,
                                    ButtonSize::Md,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    |this, _ev, _window, cx| {
                                        this.remove_permission_rule_from_input(cx);
                                    },
                                )),
                            ),
                    ),
            )
            .child(
                group_card(theme).child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(MedalTheme::space_2())
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(2.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(MedalTheme::space_2())
                                        .child(card_heading("Project .medal.toml", theme))
                                        .child(chrome::badge(
                                            if has_project_cfg {
                                                "Detected"
                                            } else {
                                                "Not Present"
                                            },
                                            if has_project_cfg {
                                                BadgeTone::Info
                                            } else {
                                                BadgeTone::Neutral
                                            },
                                            theme,
                                        )),
                                )
                                .child(
                                    div()
                                        .text_size(MedalTheme::text_xs())
                                        .text_color(theme.text_muted)
                                        .child("Trust workspace-local rules and overrides."),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(MedalTheme::space_2())
                                .child(
                                    chrome::interactive_pill(
                                        "perm-project-trust-toggle",
                                        if trust_project {
                                            "Trusted"
                                        } else if has_project_cfg {
                                            "Untrusted"
                                        } else {
                                            "Unavailable"
                                        },
                                        if trust_project {
                                            BadgeTone::Success
                                        } else {
                                            BadgeTone::Neutral
                                        },
                                        trust_project,
                                        theme,
                                    )
                                    .when(has_project_cfg || trust_project, |el| {
                                        el.on_click(cx.listener(move |this, _ev, _window, cx| {
                                            this.toggle_project_trust(!trust_project, cx);
                                        }))
                                    })
                                    .when(!has_project_cfg && !trust_project, |el| {
                                        el.opacity(0.45).cursor_default()
                                    }),
                                )
                                .child(
                                    chrome::button(
                                        "perm-reload-config-btn",
                                        "Reload Config",
                                        ButtonVariant::Secondary,
                                        ButtonSize::Sm,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        |this, _ev, _window, cx| {
                                            this.feedback = Some((
                                                "Reloading configuration from disk...".to_owned(),
                                                false,
                                            ));
                                            cx.emit(SettingsModalEvent::SendCommand(
                                                UiCommand::ReloadConfig {
                                                    trust_project: None,
                                                },
                                            ));
                                            cx.notify();
                                        },
                                    )),
                                ),
                        ),
                ),
            )
    }

    // --- Section 6: Skills & Runtime ---

    #[allow(clippy::too_many_lines)]
    fn render_runtime_section(&self, theme: &MedalTheme, cx: &mut Context<Self>) -> gpui::Div {
        let Some(runtime_ed) = &self.runtime_editors else {
            return div();
        };
        let (skills, memory_files): (Vec<SkillSummary>, Vec<MemoryFileSummary>) =
            self.config_snapshot(cx).map_or_else(
                || (Vec::new(), Vec::new()),
                |snap| (snap.skills.clone(), snap.memory_files.clone()),
            );

        let mut skill_rows = div().flex().flex_col().gap(MedalTheme::space_1());
        if skills.is_empty() {
            skill_rows = skill_rows.child(empty_row("No skills discovered.", theme));
        } else {
            for (idx, skill) in skills.iter().enumerate() {
                skill_rows = skill_rows.child(
                    div()
                        .id(("runtime-skill-row", idx))
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .px(MedalTheme::space_3())
                        .py(MedalTheme::space_2())
                        .rounded(MedalTheme::radius_md())
                        .bg(theme.bg_canvas)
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
                                        .gap(MedalTheme::space_1())
                                        .min_w_0()
                                        .child(
                                            div()
                                                .font_family(MedalTheme::mono_font())
                                                .text_size(MedalTheme::text_xs())
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.text_primary)
                                                .truncate()
                                                .child(skill.name.clone()),
                                        )
                                        .child(chrome::badge(
                                            skill.scope.clone(),
                                            BadgeTone::Info,
                                            theme,
                                        ))
                                        .when(skill.truncated, |el| {
                                            el.child(chrome::badge(
                                                "truncated",
                                                BadgeTone::Warning,
                                                theme,
                                            ))
                                        }),
                                )
                                .child(chrome::badge(
                                    format!("{} tok", skill.estimated_tokens),
                                    BadgeTone::Neutral,
                                    theme,
                                )),
                        )
                        .when(!skill.description.is_empty(), |el| {
                            el.child(
                                div()
                                    .text_size(MedalTheme::text_xs())
                                    .text_color(theme.text_muted)
                                    .truncate()
                                    .child(skill.description.clone()),
                            )
                        }),
                );
            }
        }

        let mut memory_rows = div().flex().flex_col().gap(MedalTheme::space_1());
        if memory_files.is_empty() {
            memory_rows = memory_rows.child(empty_row("No memory files loaded.", theme));
        } else {
            for (idx, mem) in memory_files.iter().enumerate() {
                memory_rows = memory_rows.child(
                    div()
                        .id(("runtime-memory-row", idx))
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
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(MedalTheme::space_2())
                                .min_w_0()
                                .flex_1()
                                .child(chrome::badge(mem.scope.clone(), BadgeTone::Accent, theme))
                                .child(
                                    div()
                                        .font_family(MedalTheme::mono_font())
                                        .text_size(MedalTheme::text_xs())
                                        .text_color(theme.text_secondary)
                                        .truncate()
                                        .child(mem.path.display().to_string()),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(MedalTheme::space_1())
                                .when(mem.truncated, |el| {
                                    el.child(chrome::badge("truncated", BadgeTone::Warning, theme))
                                })
                                .child(chrome::badge(
                                    format!("{} tok", mem.estimated_tokens),
                                    BadgeTone::Neutral,
                                    theme,
                                )),
                        ),
                );
            }
        }

        let context_card = group_card(theme)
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
                            .child(card_heading("Skills & Memory", theme))
                            .child(chrome::badge(
                                format!("{} skills · {} memory", skills.len(), memory_files.len()),
                                BadgeTone::Neutral,
                                theme,
                            )),
                    )
                    .child(
                        chrome::button(
                            "runtime-refresh-context-btn",
                            "Refresh Context",
                            ButtonVariant::Secondary,
                            ButtonSize::Sm,
                            theme,
                        )
                        .on_click(cx.listener(|this, _ev, _window, cx| {
                            this.feedback = Some((
                                "Refreshing workspace skills and memory...".to_owned(),
                                false,
                            ));
                            cx.emit(SettingsModalEvent::SendCommand(UiCommand::RefreshContext));
                            cx.notify();
                        })),
                    ),
            )
            .child(field_label("Discovered Skills", theme))
            .child(skill_rows)
            .child(field_label("Memory Files", theme))
            .child(memory_rows);

        let guardrails_card = group_card(theme)
            .child(card_heading("Runtime & Guardrails", theme))
            .child(toggle_row(
                "runtime-load-skills-toggle",
                "Load Agent Skills",
                "Discover SKILL.md catalogs from user and project directories.",
                self.runtime_load_skills,
                theme,
                cx.listener(|this, _ev, _window, cx| {
                    this.runtime_load_skills = !this.runtime_load_skills;
                    cx.notify();
                }),
            ))
            .child(chrome::divider(theme))
            .child(toggle_row(
                "runtime-load-memory-toggle",
                "Load Project Memory",
                "Include MEDAL.md, AGENTS.md, and CLAUDE.md instructions.",
                self.runtime_load_project_memory,
                theme,
                cx.listener(|this, _ev, _window, cx| {
                    this.runtime_load_project_memory = !this.runtime_load_project_memory;
                    cx.notify();
                }),
            ))
            .child(chrome::divider(theme))
            .child(toggle_row(
                "runtime-strict-read-toggle",
                "Strict Read Before Edit",
                "Require reading existing files before modifying them.",
                self.runtime_strict_read_before_edit,
                theme,
                cx.listener(|this, _ev, _window, cx| {
                    this.runtime_strict_read_before_edit = !this.runtime_strict_read_before_edit;
                    cx.notify();
                }),
            ))
            .child(chrome::divider(theme))
            .child(toggle_row(
                "runtime-synth-max-steps-toggle",
                "Synthesize on Max Steps",
                "Emit a closing summary if a turn reaches its step limit.",
                self.runtime_synthesize_on_max_steps,
                theme,
                cx.listener(|this, _ev, _window, cx| {
                    this.runtime_synthesize_on_max_steps = !this.runtime_synthesize_on_max_steps;
                    cx.notify();
                }),
            ))
            .child(chrome::divider(theme))
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(MedalTheme::space_2())
                    .child(div().flex_1().min_w_0().child(labeled_field(
                        "Max Tokens",
                        runtime_ed.max_tokens_editor.clone(),
                        theme,
                    )))
                    .child(div().flex_1().min_w_0().child(labeled_field(
                        "Max Turn Steps",
                        runtime_ed.max_turn_steps_editor.clone(),
                        theme,
                    )))
                    .child(div().flex_1().min_w_0().child(labeled_field(
                        "Max Subagent Steps",
                        runtime_ed.max_subagent_steps_editor.clone(),
                        theme,
                    ))),
            )
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap(MedalTheme::space_2())
                    .child(div().flex_1().min_w_0().child(labeled_field(
                        "Max Provider Retries",
                        runtime_ed.max_provider_retries_editor.clone(),
                        theme,
                    )))
                    .child(div().flex_1().min_w_0().child(labeled_field(
                        "Subagent Timeout (s)",
                        runtime_ed.subagent_timeout_editor.clone(),
                        theme,
                    ))),
            );

        let resume_card = group_card(theme)
            .child(card_heading("Session Resume", theme))
            .child(toggle_row(
                "runtime-resume-model-toggle",
                "Restore Model",
                "Restore saved provider and model when resuming a session.",
                self.runtime_resume.restore_model,
                theme,
                cx.listener(|this, _ev, _window, cx| {
                    this.runtime_resume.restore_model = !this.runtime_resume.restore_model;
                    cx.notify();
                }),
            ))
            .child(chrome::divider(theme))
            .child(toggle_row(
                "runtime-resume-effort-toggle",
                "Restore Thinking Effort",
                "Restore saved reasoning depth on session resume.",
                self.runtime_resume.restore_effort,
                theme,
                cx.listener(|this, _ev, _window, cx| {
                    this.runtime_resume.restore_effort = !this.runtime_resume.restore_effort;
                    cx.notify();
                }),
            ))
            .child(chrome::divider(theme))
            .child(toggle_row(
                "runtime-resume-mode-toggle",
                "Restore Policy Mode",
                "Restore saved permission policy mode on resume.",
                self.runtime_resume.restore_mode,
                theme,
                cx.listener(|this, _ev, _window, cx| {
                    this.runtime_resume.restore_mode = !this.runtime_resume.restore_mode;
                    cx.notify();
                }),
            ))
            .child(chrome::divider(theme))
            .child(toggle_row(
                "runtime-resume-bypass-toggle",
                "Restore Bypass / YOLO Modes",
                "Allow automatic restoration of BypassApprovals or YOLO.",
                self.runtime_resume.restore_bypass_modes,
                theme,
                cx.listener(|this, _ev, _window, cx| {
                    this.runtime_resume.restore_bypass_modes =
                        !this.runtime_resume.restore_bypass_modes;
                    cx.notify();
                }),
            ));

        div()
            .flex()
            .flex_col()
            .gap(MedalTheme::space_3())
            .child(context_card)
            .child(guardrails_card)
            .child(resume_card)
    }
}

impl Render for SettingsModal {
    #[allow(clippy::too_many_lines)]
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.try_global::<MedalTheme>().copied().unwrap_or_default();
        self.ensure_section_editors(self.active_section, cx);
        if self.active_section == SettingsSection::Models {
            self.ensure_enabled_models_cache(cx);
        }

        let body = match self.active_section {
            SettingsSection::Appearance => self.render_appearance_section(&theme, cx),
            SettingsSection::Models => self.render_models_section(&theme, cx),
            SettingsSection::Approver => self.render_approver_section(&theme, cx),
            SettingsSection::Sandbox => self.render_sandbox_section(&theme, cx),
            SettingsSection::Permissions => self.render_permissions_section(&theme, cx),
            SettingsSection::Runtime => self.render_runtime_section(&theme, cx),
        };

        let footer_feedback = match &self.feedback {
            Some((msg, is_error)) => {
                let (icon_name, color) = if *is_error {
                    (IconName::AlertTriangle, theme.danger)
                } else {
                    (IconName::CheckCircle, theme.success)
                };
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(icons::icon_xs(icon_name, color))
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .text_size(MedalTheme::text_xs())
                            .text_color(color)
                            .truncate()
                            .child(msg.clone()),
                    )
            }
            None => div().flex_1(),
        };

        chrome::card_shell(&theme)
            .id("settings-modal-sheet")
            .occlude()
            .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .w(px(900.).min(window.viewport_size().width * 0.94))
            .h(px(720.).min(window.viewport_size().height * 0.89))
            .rounded(MedalTheme::radius_xl())
            .overflow_hidden()
            .font_family(MedalTheme::ui_font())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .size_full()
                    .min_h_0()
                    .child(self.render_category_rail(&theme, cx))
                    .child(chrome::vertical_divider(&theme))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .px(px(metrics::SPACE_5))
                                    .py(MedalTheme::space_3())
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(MedalTheme::space_2())
                                            .child(icons::icon_md(
                                                section_rail_icon(self.active_section),
                                                theme.text_secondary,
                                            ))
                                            .child(
                                                div()
                                                    .text_size(MedalTheme::text_lg())
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.text_primary)
                                                    .child(section_heading(self.active_section)),
                                            ),
                                    )
                                    .child(
                                        chrome::svg_icon_button(
                                            "settings-close-btn",
                                            IconName::X,
                                            ButtonVariant::Ghost,
                                            &theme,
                                        )
                                        .on_click(
                                            cx.listener(|_this, _ev, _window, cx| {
                                                cx.emit(SettingsModalEvent::Close);
                                            }),
                                        ),
                                    ),
                            )
                            .child(chrome::divider(&theme))
                            .child(
                                div()
                                    .id("settings-modal-scroll-body")
                                    .debug_selector(|| "settings-body".into())
                                    .w_full()
                                    .overflow_x_hidden()
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_y_scroll()
                                    .track_scroll(&self.scroll_handle)
                                    .px(px(metrics::SPACE_5))
                                    .py(MedalTheme::space_4())
                                    .child(
                                        body.debug_selector(|| "settings-content".into())
                                            .w_full()
                                            .min_w_0()
                                            .flex_shrink_0(),
                                    ),
                            )
                            .child(chrome::divider(&theme))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(MedalTheme::space_3())
                                    .px(px(metrics::SPACE_5))
                                    .py(MedalTheme::space_3())
                                    .bg(theme.bg_sidebar)
                                    .child(footer_feedback)
                                    .children(self.save_label().map(|label| {
                                        chrome::button(
                                            "settings-save-section",
                                            label,
                                            ButtonVariant::Primary,
                                            ButtonSize::Md,
                                            &theme,
                                        )
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.save_section(cx)),
                                        )
                                    }))
                                    .child(
                                        chrome::button(
                                            "settings-done-btn",
                                            "Close",
                                            ButtonVariant::Secondary,
                                            ButtonSize::Md,
                                            &theme,
                                        )
                                        .on_click(
                                            cx.listener(|_this, _ev, _window, cx| {
                                                cx.emit(SettingsModalEvent::Close);
                                            }),
                                        ),
                                    ),
                            ),
                    ),
            )
    }
}

fn group_card(theme: &MedalTheme) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_3())
        .p(MedalTheme::space_3())
        .rounded(MedalTheme::radius_lg())
        .bg(theme.bg_input)
        .border_1()
        .border_color(theme.border_subtle)
}

fn card_heading(title: &'static str, theme: &MedalTheme) -> gpui::Div {
    div()
        .text_size(MedalTheme::text_sm())
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.text_primary)
        .child(title)
}

fn field_label(title: &'static str, theme: &MedalTheme) -> gpui::Div {
    div()
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.text_secondary)
        .child(title)
}

fn labeled_field(label: &'static str, editor: Entity<TextEditor>, theme: &MedalTheme) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_1())
        .child(field_label(label, theme))
        .child(editor)
}

fn empty_row(text: &'static str, theme: &MedalTheme) -> gpui::Div {
    div()
        .px(MedalTheme::space_3())
        .py(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_canvas)
        .border_1()
        .border_color(theme.border_subtle)
        .text_size(MedalTheme::text_xs())
        .text_color(theme.text_muted)
        .child(text)
}

fn toggle_row(
    id: &'static str,
    title: &'static str,
    caption: &'static str,
    enabled: bool,
    theme: &MedalTheme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Div {
    toggle_row_inner(id, None, title, caption, enabled, theme, on_click)
}

#[allow(clippy::too_many_arguments)]
fn toggle_row_with_icon(
    id: &'static str,
    icon: IconName,
    icon_color: gpui::Hsla,
    title: &'static str,
    caption: &'static str,
    enabled: bool,
    theme: &MedalTheme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Div {
    toggle_row_inner(
        id,
        Some((icon, icon_color)),
        title,
        caption,
        enabled,
        theme,
        on_click,
    )
}

fn toggle_row_inner(
    id: &'static str,
    leading_icon: Option<(IconName, gpui::Hsla)>,
    title: &'static str,
    caption: &'static str,
    enabled: bool,
    theme: &MedalTheme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Div {
    let hover = theme.bg_surface_hover;
    div().child(
        div()
            .id(id)
            .cursor_pointer()
            .rounded_md()
            .px(px(6.))
            .py(px(5.))
            .hover(move |s| s.bg(hover))
            .on_click(on_click)
            .flex()
            .items_center()
            .justify_between()
            .gap(MedalTheme::space_3())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(MedalTheme::space_2())
                    .min_w_0()
                    .flex_1()
                    .when_some(leading_icon, |el, (icon, color)| {
                        el.child(icons::icon_sm(icon, color))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .text_size(MedalTheme::text_sm())
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text_primary)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_size(MedalTheme::text_xs())
                                    .text_color(theme.text_muted)
                                    .child(caption),
                            ),
                    ),
            )
            .child(chrome::toggle_switch_track(enabled, theme)),
    )
}

fn fallback_row(
    slug: &'static str,
    label: &'static str,
    value: Fallback,
    theme: &MedalTheme,
    on_deny: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    on_human: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap(MedalTheme::space_2())
        .child(
            div()
                .text_size(MedalTheme::text_xs())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_secondary)
                .child(label),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(MedalTheme::space_1())
                .child(
                    chrome::interactive_pill(
                        SharedString::from(format!("approver-{slug}-deny")),
                        "Deny",
                        BadgeTone::Danger,
                        value == Fallback::Deny,
                        theme,
                    )
                    .on_click(on_deny),
                )
                .child(
                    chrome::interactive_pill(
                        SharedString::from(format!("approver-{slug}-human")),
                        "Human",
                        BadgeTone::Accent,
                        value == Fallback::Human,
                        theme,
                    )
                    .on_click(on_human),
                ),
        )
}

fn render_approver_test_box(
    testing: bool,
    result: Option<&Result<String, String>>,
    theme: &MedalTheme,
) -> gpui::Div {
    let (badge_label, icon_name, tone, text_color, bg, border, body) = if testing {
        (
            "Testing",
            IconName::Info,
            BadgeTone::Info,
            theme.info,
            theme.info_subtle,
            theme.info.opacity(0.4),
            "Running dry-run approval check...".to_owned(),
        )
    } else {
        match result {
            Some(Ok(report)) => (
                "Passed",
                IconName::CheckCircle,
                BadgeTone::Success,
                theme.success,
                theme.success_subtle,
                theme.success.opacity(0.4),
                report.clone(),
            ),
            Some(Err(err)) => (
                "Failed",
                IconName::XCircle,
                BadgeTone::Danger,
                theme.danger,
                theme.danger_subtle,
                theme.danger.opacity(0.4),
                err.clone(),
            ),
            None => (
                "Idle",
                IconName::Info,
                BadgeTone::Neutral,
                theme.text_muted,
                theme.bg_canvas,
                theme.border_subtle,
                String::new(),
            ),
        }
    };

    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(MedalTheme::space_1())
        .p(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(bg)
        .border_1()
        .border_color(border)
        .child(
            div()
                .flex()
                .items_center()
                .gap(MedalTheme::space_2())
                .child(icons::icon_xs(icon_name, text_color))
                .child(chrome::badge(badge_label, tone, theme))
                .child(
                    div()
                        .text_size(MedalTheme::text_xs())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.text_secondary)
                        .child("Dry-Run Output"),
                ),
        )
        .child(
            div()
                .id("approver-test-output")
                .max_h(px(140.0))
                .overflow_y_scroll()
                .occlude()
                .on_scroll_wheel(|_, _, cx| cx.stop_propagation())
                .font_family(MedalTheme::mono_font())
                .text_size(MedalTheme::text_xs())
                .text_color(text_color)
                .child(body),
        )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::runtime::protocol::RuntimePrefsView;

    use super::*;

    fn sample_config_snapshot() -> ConfigSnapshot {
        let mut custom_models = BTreeMap::new();
        custom_models.insert(
            "local-qwen".to_owned(),
            CustomModelConfig {
                provider: Some("ollama".to_owned()),
                protocol: Some(WireProtocol::OllamaNative),
                base_url: Some("http://127.0.0.1:11434".to_owned()),
                context_window: Some(65_536),
                max_output_tokens: Some(8_192),
                supports_thinking: Some(true),
                preserve_reasoning_content: Some(true),
                ..CustomModelConfig::default()
            },
        );

        let mut approval_providers = BTreeMap::new();
        approval_providers.insert(
            "claude-review".to_owned(),
            Reviewer::Cli {
                command: PathBuf::from("/usr/local/bin/claude"),
                args: vec!["--print".to_owned()],
                pass_env: vec!["ANTHROPIC_API_KEY".to_owned()],
                instructions_file: None,
            },
        );

        ConfigSnapshot {
            approval: ApprovalConfig {
                provider: "claude-review".to_owned(),
                providers: approval_providers,
                timeout_secs: 45,
                on_timeout: Fallback::Human,
                on_error: Fallback::Deny,
                on_escalate: Fallback::Human,
                on_restricted: Fallback::Deny,
            },
            sandbox_prefs: SandboxPreferences {
                allow_git_write: true,
                allow_loopback: true,
                include_dev_caches: false,
                scrub_secrets: true,
                extra_writable_paths: vec![PathBuf::from("/tmp/medal-out")],
                allow_read_paths: vec![PathBuf::from("~/.kube")],
                allow_unix_sockets: vec![PathBuf::from("/var/run/docker.sock")],
                pass_env: vec!["RUST_LOG".to_owned()],
                extra_scrub_env: Vec::new(),
                allowed_domains: vec!["crates.io".to_owned()],
            },
            sandbox_enabled: true,
            read_only: false,
            custom_models,
            runtime: RuntimePrefsView {
                default_provider: Some("anthropic".to_owned()),
                default_model: Some("claude-sonnet-5-6".to_owned()),
                default_effort: Some("high".to_owned()),
                default_policy_mode: Some("standard".to_owned()),
                cache_ttl: CacheTtl::Extended,
                load_skills: true,
                load_project_memory: false,
                strict_read_before_edit: true,
                synthesize_on_max_steps: false,
                max_tokens: 16_384,
                saved_max_tokens: None,
                max_turn_steps: Some(40),
                max_subagent_steps: Some(25),
                max_turn_duration_secs: None,
                subagent_timeout_secs: Some(300),
                saved_subagent_timeout_secs: Some(300),
                max_provider_retries: 4,
                resume: ResumeConfig {
                    restore_model: true,
                    restore_effort: false,
                    restore_mode: true,
                    restore_bypass_modes: false,
                },
            },
            skills: vec![SkillSummary {
                name: "rust-review".to_owned(),
                scope: "project:medal".to_owned(),
                description: "Audit Rust crates for unsafe and clippy warnings.".to_owned(),
                path: Some(PathBuf::from("/repo/.medal/skills/rust-review/SKILL.md")),
                estimated_tokens: 240,
                user_invocable: true,
                disable_model_invocation: false,
                truncated: false,
            }],
            memory_files: vec![MemoryFileSummary {
                path: PathBuf::from("/repo/AGENTS.md"),
                scope: "project".to_owned(),
                bytes: 1200,
                estimated_tokens: 300,
                truncated: false,
            }],
            trust_project_config: true,
            has_project_config: true,
            catalog_model_count: 42,
        }
    }

    #[test]
    fn build_permission_rule_validates_wildcard_and_constructs_deterministic_ids() {
        let allow_write = build_permission_rule(
            PolicyAction::Allow,
            false,
            Some(CapabilityKind::FsWrite),
            "edit_file",
        )
        .expect("allow fs_write rule");
        assert_eq!(allow_write.id, "user-allow-fs-write-edit_file");
        assert_eq!(allow_write.action, PolicyAction::Allow);
        assert_eq!(allow_write.capability, Some(CapabilityKind::FsWrite));
        assert_eq!(allow_write.tool_pattern.as_deref(), Some("edit_file"));
        assert!(!allow_write.hard_deny);

        let hard_deny =
            build_permission_rule(PolicyAction::Deny, true, None, "shell_*").expect("hard deny");
        assert_eq!(hard_deny.id, "user-hard-deny-any-shell_-");
        assert_eq!(hard_deny.action, PolicyAction::Deny);
        assert_eq!(hard_deny.capability, None);
        assert_eq!(hard_deny.tool_pattern.as_deref(), Some("shell_*"));
        assert!(hard_deny.hard_deny);

        assert!(build_permission_rule(PolicyAction::Allow, false, None, "").is_err());
        assert!(build_permission_rule(PolicyAction::Allow, false, None, " * ").is_err());
    }

    #[test]
    fn custom_model_builder_validates_fields_and_preserves_existing_extras() {
        let mut existing = CustomModelConfig::default();
        existing
            .extra_headers
            .insert("x-tenant".to_owned(), "acme".to_owned());

        let (id, cfg) = build_custom_model_config(
            &CustomModelDraft {
                model_id: "  qwen3-coder  ".to_owned(),
                provider: "OpenAI".to_owned(),
                protocol: Some(WireProtocol::OpenAiChat),
                base_url: "https://gateway.internal/v1".to_owned(),
                context_window: "131072".to_owned(),
                max_output_tokens: "8192".to_owned(),
                supports_thinking: true,
                preserve_reasoning_content: true,
            },
            Some(&existing),
        )
        .expect("valid custom model");
        assert_eq!(id, "qwen3-coder");
        assert_eq!(cfg.provider.as_deref(), Some("openai"));
        assert_eq!(cfg.protocol, Some(WireProtocol::OpenAiChat));
        assert_eq!(cfg.base_url.as_deref(), Some("https://gateway.internal/v1"));
        assert_eq!(cfg.context_window, Some(131_072));
        assert_eq!(cfg.max_output_tokens, Some(8_192));
        assert_eq!(cfg.supports_thinking, Some(true));
        assert_eq!(cfg.preserve_reasoning_content, Some(true));
        assert_eq!(
            cfg.extra_headers.get("x-tenant").map(String::as_str),
            Some("acme")
        );

        assert!(build_custom_model_config(&CustomModelDraft::default(), None).is_err());
        assert!(
            build_custom_model_config(
                &CustomModelDraft {
                    model_id: "bad-url".to_owned(),
                    base_url: "ftp://nope".to_owned(),
                    ..CustomModelDraft::default()
                },
                None
            )
            .is_err()
        );
        assert!(
            build_custom_model_config(
                &CustomModelDraft {
                    model_id: "bad-ctx".to_owned(),
                    context_window: "0".to_owned(),
                    ..CustomModelDraft::default()
                },
                None
            )
            .is_err()
        );
    }

    #[test]
    fn approver_builders_validate_cli_agent_command_and_policy_ranges() {
        let parsed = parse_cli_args(r#"--print --system-prompt "{system_prompt}" 'extra arg'"#)
            .expect("parse args");
        assert_eq!(
            parsed,
            vec!["--print", "--system-prompt", "{system_prompt}", "extra arg"]
        );
        assert!(parse_cli_args("--unclosed \"quote").is_err());
        assert_eq!(
            parse_env_list("ANTHROPIC_API_KEY, OPENAI_API_KEY ANTHROPIC_API_KEY"),
            vec!["ANTHROPIC_API_KEY", "OPENAI_API_KEY"]
        );

        let cli = build_approver_profile_draft(&ApproverProfileForm {
            kind: ApproverKind::Cli,
            name: "codex-rev".to_owned(),
            command: "codex".to_owned(),
            args: "exec --sandbox read-only".to_owned(),
            pass_env: "OPENAI_API_KEY".to_owned(),
            instructions_file: "~/.medal/rules.md".to_owned(),
            ..ApproverProfileForm::default()
        })
        .expect("cli draft");
        assert!(matches!(
            cli,
            ApproverProfileDraft::Cli { ref name, ref args, ref pass_env, .. }
                if name == "codex-rev"
                    && args == &vec!["exec".to_owned(), "--sandbox".to_owned(), "read-only".to_owned()]
                    && pass_env == &vec!["OPENAI_API_KEY".to_owned()]
        ));

        let agent = build_approver_profile_draft(&ApproverProfileForm {
            kind: ApproverKind::Agent,
            name: "haiku-rev".to_owned(),
            provider: "Anthropic".to_owned(),
            model: "claude-haiku-4-5".to_owned(),
            ..ApproverProfileForm::default()
        })
        .expect("agent draft");
        assert!(matches!(
            agent,
            ApproverProfileDraft::Agent { ref provider, ref model, .. }
                if provider == "anthropic" && model == "claude-haiku-4-5"
        ));

        // Reserved name 'human' must be rejected.
        assert!(
            build_approver_profile_draft(&ApproverProfileForm {
                kind: ApproverKind::Command,
                name: "human".to_owned(),
                command: "/usr/local/bin/check".to_owned(),
                ..ApproverProfileForm::default()
            })
            .is_err()
        );

        let mut base = ApprovalConfig::default();
        let (k, r) = cli.into_reviewer();
        base.providers.insert(k, r);

        let updated = build_approval_config_update(
            &base,
            &ApprovalPolicyDraft {
                active_provider: "codex-rev".to_owned(),
                timeout_secs: "30".to_owned(),
                on_timeout: Fallback::Human,
                on_error: Fallback::Deny,
                on_escalate: Fallback::Human,
                on_restricted: Fallback::Deny,
            },
        )
        .expect("valid policy update");
        assert_eq!(updated.provider, "codex-rev");
        assert_eq!(updated.timeout_secs, 30);
        assert_eq!(updated.on_timeout, Fallback::Human);

        // Out-of-range timeout must fail.
        assert!(
            build_approval_config_update(
                &base,
                &ApprovalPolicyDraft {
                    active_provider: "human".to_owned(),
                    timeout_secs: "301".to_owned(),
                    on_timeout: Fallback::Deny,
                    on_error: Fallback::Deny,
                    on_escalate: Fallback::Deny,
                    on_restricted: Fallback::Deny,
                }
            )
            .is_err()
        );
    }

    #[test]
    fn runtime_and_sandbox_builders_parse_limits_and_preserve_untouched_fields() {
        let patch = build_runtime_preferences_patch(&RuntimePreferencesDraft {
            load_skills: true,
            load_project_memory: false,
            strict_read_before_edit: true,
            synthesize_on_max_steps: false,
            max_tokens: "12000".to_owned(),
            max_turn_steps: "0".to_owned(),
            max_subagent_steps: "15".to_owned(),
            max_provider_retries: "3".to_owned(),
            subagent_timeout_secs: String::new(),
            resume: ResumeConfig {
                restore_model: true,
                restore_effort: false,
                restore_mode: true,
                restore_bypass_modes: false,
            },
        })
        .expect("valid runtime patch");
        assert_eq!(patch.max_tokens, Some(Some(12_000)));
        assert_eq!(patch.max_turn_steps, Some(None));
        assert_eq!(patch.max_subagent_steps, Some(Some(15)));
        assert_eq!(patch.max_provider_retries, Some(3));
        assert_eq!(patch.subagent_timeout_secs, Some(None));
        assert_eq!(
            patch.resume,
            Some(ResumeFileConfig {
                restore_model: Some(true),
                restore_effort: Some(false),
                restore_mode: Some(true),
                restore_bypass_modes: Some(false),
            })
        );

        let snap = sample_config_snapshot();
        let sb = build_sandbox_policy_config(
            Some(&snap.sandbox_prefs),
            &SandboxDefaultsDraft {
                allow_git_write: true,
                include_dev_caches: false,
                scrub_secrets: true,
                extra_writable_paths: vec!["/tmp/a".to_owned(), "/tmp/a".to_owned()],
                allow_read_paths: vec!["~/.kube".to_owned()],
                allow_unix_sockets: vec!["/var/run/docker.sock".to_owned()],
            },
        );
        assert_eq!(sb.allow_git_write, Some(true));
        assert_eq!(sb.include_dev_caches, Some(false));
        assert_eq!(sb.extra_writable_paths, vec![PathBuf::from("/tmp/a")]);
        assert_eq!(sb.pass_env, vec!["RUST_LOG".to_owned()]);
        assert_eq!(sb.allowed_domains, vec!["crates.io".to_owned()]);
    }

    #[gpui::test]
    #[allow(clippy::too_many_lines)]
    fn settings_modal_hydrates_snapshot_and_emits_commands_across_all_six_sections(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::cell::RefCell;
        use std::rc::Rc;

        use crate::runtime::protocol::BridgeEvent;
        use crate::state::types::{DesktopPreferences, TabId};

        let events: Rc<RefCell<Vec<SettingsModalEvent>>> = Rc::new(RefCell::new(Vec::new()));
        let events_clone = Rc::clone(&events);

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            let s =
                SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-settings"), cx);
            s.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::ConfigSnapshot(Box::new(sample_config_snapshot())),
                    cx,
                );
            });
            s
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (modal, vcx) = cx.add_window_view(|window, cx| {
            let settings = SettingsModal::new(app_clone, session_clone, cx);
            let entity = cx.entity();
            cx.subscribe(
                &entity,
                move |_this, _emitter, ev: &SettingsModalEvent, _cx| {
                    events_clone.borrow_mut().push(ev.clone());
                },
            )
            .detach();
            window.activate_window();
            settings
        });
        vcx.run_until_parked();

        // Hydrated from ConfigSnapshot on open (fixing sandbox reset-on-reopen) while keeping
        // section editors lazily unallocated on Appearance.
        modal.read_with(vcx, |m, cx| {
            assert_eq!(m.active_section(), SettingsSection::Appearance);
            assert_eq!(m.initialized_editor_count(), 0);
            assert!(m.auth_panel().is_none());
            assert!(m.git_write_enabled);
            assert!(!m.include_dev_caches);
            assert_eq!(m.session_writable_paths, vec!["/tmp/medal-out".to_owned()]);
            assert_eq!(m.session_read_paths, vec!["~/.kube".to_owned()]);
            assert_eq!(m.session_sockets, vec!["/var/run/docker.sock".to_owned()]);
            assert_eq!(m.approver_active, "claude-review");
            assert_eq!(m.default_cache_ttl, CacheTtl::Extended);
            assert!(!m.has_composing_editor(cx));
        });

        // Section 2: Models (Defaults, models.dev sync, Custom Model upsert & remove).
        modal.update(vcx, |m, cx| {
            m.select_section(SettingsSection::Models, cx);
            m.save_default_settings(cx);
            m.sync_models_dev(cx);
            let models = m.models_editors.as_ref().expect("models editors");
            models
                .custom_model_id_editor
                .update(cx, |ed, cx| ed.set_text("my-llama", cx));
            models
                .custom_model_provider_editor
                .update(cx, |ed, cx| ed.set_text("ollama", cx));
            models
                .custom_model_context_editor
                .update(cx, |ed, cx| ed.set_text("65536", cx));
            m.custom_model_protocol = Some(WireProtocol::OllamaNative);
            m.custom_model_thinking = true;
            m.save_custom_model(cx);
            m.remove_custom_model("local-qwen".to_owned(), cx);
        });
        vcx.run_until_parked();

        // Section 3: Approver (Policy, Test Saved, Test CLI Draft, Save Profile, Remove Profile).
        modal.update(vcx, |m, cx| {
            m.select_section(SettingsSection::Approver, cx);
            m.save_approval_policy(cx);
            m.test_saved_approver("claude-review".to_owned(), cx);
        });
        session.update(vcx, |vm, cx| {
            let _ = vm.apply_event(BridgeEvent::ApproverTestFinished(Ok("ok".to_owned())), cx);
        });
        vcx.run_until_parked();
        modal.update(vcx, |m, cx| {
            m.approver_form_kind = ApproverKind::Cli;
            let approver = m.approver_editors.as_ref().expect("approver editors");
            approver
                .name_editor
                .update(cx, |ed, cx| ed.set_text("codex-check", cx));
            approver
                .command_editor
                .update(cx, |ed, cx| ed.set_text("codex", cx));
            approver
                .args_editor
                .update(cx, |ed, cx| ed.set_text("exec --sandbox read-only", cx));
            m.test_cli_approver_draft(cx);
            m.save_approver_profile(cx);
            m.remove_approver_profile("claude-review".to_owned(), cx);
        });
        vcx.run_until_parked();

        // Section 4: Sandbox (live mutations + Save Defaults + Reset).
        modal.update(vcx, |m, cx| {
            m.select_section(SettingsSection::Sandbox, cx);
            m.toggle_git_write(false, cx);
            let sandbox = m.sandbox_editors.as_ref().expect("sandbox editors");
            sandbox
                .writable_path_editor
                .update(cx, |ed, cx| ed.set_text("/tmp/cache", cx));
            m.add_writable_path(cx);
            m.save_sandbox_defaults(cx);
            m.reset_sandbox_policy(cx);
        });
        vcx.run_until_parked();

        // Section 5: Permissions (add rule, remove rule, toggle project trust).
        modal.update(vcx, |m, cx| {
            m.select_section(SettingsSection::Permissions, cx);
            let perms = m.permissions_editors.as_ref().expect("permissions editors");
            perms
                .rule_pattern_editor
                .update(cx, |ed, cx| ed.set_text("write_file", cx));
            m.add_permission_rule(cx);
            m.remove_permission_rule("user-allow-fs-write-write_file", cx);
            m.toggle_project_trust(false, cx);
        });
        vcx.run_until_parked();

        // Section 6: Skills & Runtime (save runtime preferences).
        modal.update(vcx, |m, cx| {
            m.select_section(SettingsSection::Runtime, cx);
            m.save_runtime_preferences(cx);
        });
        vcx.run_until_parked();

        let captured = events.borrow();
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::SaveDefaultSettings { .. })
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::SyncModelsDev)
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::UpsertCustomModel { id, .. })
                if id == "my-llama"
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::RemoveCustomModel { id })
                if id == "local-qwen"
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::SaveApprovalConfig { config })
                if config.providers.contains_key("codex-check")
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::TestApprover { target })
                if matches!(target.as_ref(), ApproverTestTarget::Saved(n) if n == "claude-review")
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::TestApprover { target })
                if matches!(target.as_ref(), ApproverTestTarget::CliDraft { name, .. } if name == "codex-check")
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::RemoveApproverProfile { name })
                if name == "claude-review"
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::UpdateSandboxPolicy {
                update: SandboxPolicyUpdate::AllowWrite(p)
            }) if p == &PathBuf::from("/tmp/cache")
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::SaveRuntimePreferences { patch })
                if patch.sandbox_policy.is_some()
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::AddPermissionRule { rule })
                if rule.id == "user-allow-fs-write-write_file"
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::ReloadConfig {
                trust_project: Some(false)
            })
        )));
        assert!(captured.iter().any(|ev| matches!(
            ev,
            SettingsModalEvent::SendCommand(UiCommand::SaveRuntimePreferences { patch })
                if patch.resume.is_some()
        )));
    }

    #[gpui::test]
    fn settings_modal_live_sync_approver_test_edit_and_reopen_hydration(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::runtime::protocol::BridgeEvent;
        use crate::state::types::{DesktopPreferences, TabId};

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::light());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            let s =
                SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-settings-2"), cx);
            s.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::ConfigSnapshot(Box::new(sample_config_snapshot())),
                    cx,
                );
            });
            s
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (modal, vcx) = cx.add_window_view(|window, cx| {
            let settings = SettingsModal::new_for_section(
                app_clone,
                session_clone,
                SettingsSection::Models,
                Some("gemini"),
                cx,
            );
            window.activate_window();
            settings
        });
        vcx.run_until_parked();

        // Pre-selected provider and models.dev sync result clear syncing state.
        modal.update(vcx, |m, cx| {
            assert_eq!(m.active_section(), SettingsSection::Models);
            assert_eq!(
                m.auth_panel()
                    .expect("models auth panel initialized")
                    .read(cx)
                    .selected_preset(),
                "gemini"
            );
            m.sync_models_dev(cx);
            assert!(m.models_syncing);
        });
        session.update(vcx, |vm, cx| {
            let _ = vm.apply_event(BridgeEvent::ModelsDevSynced(Ok(128)), cx);
        });
        vcx.run_until_parked();

        modal.read_with(vcx, |m, _| {
            assert!(!m.models_syncing);
        });

        // Editing an existing custom model populates all fields cleanly.
        modal.update(vcx, |m, cx| {
            let existing = sample_config_snapshot()
                .custom_models
                .get("local-qwen")
                .cloned()
                .expect("sample custom model");
            m.load_custom_model_for_edit("local-qwen".to_owned(), &existing, cx);
            let models = m.models_editors.as_ref().expect("models editors");
            assert_eq!(models.custom_model_id_editor.read(cx).text(), "local-qwen");
            assert_eq!(
                models.custom_model_provider_editor.read(cx).text(),
                "ollama"
            );
            assert_eq!(m.custom_model_protocol, Some(WireProtocol::OllamaNative));
            assert!(m.custom_model_thinking);
            assert!(m.custom_model_preserve_reasoning);
        });

        // Live approver dry-run output updates & clears testing spinner.
        modal.update(vcx, |m, cx| {
            m.select_section(SettingsSection::Approver, cx);
            m.test_saved_approver("claude-review".to_owned(), cx);
            assert!(m.approver_testing);
        });
        session.update(vcx, |vm, cx| {
            let _ = vm.apply_event(
                BridgeEvent::ApproverTestFinished(Ok("approve_once (38ms) safe echo".to_owned())),
                cx,
            );
        });
        vcx.run_until_parked();

        modal.read_with(vcx, |m, _| {
            assert!(!m.approver_testing);
        });

        // Notifications toggle updates AppState preferences.
        app_state.update(vcx, |state, cx| {
            state.set_notifications_enabled(false, cx);
        });
        app_state.read_with(vcx, |state, _| {
            assert!(!state.preferences.notifications_enabled);
        });

        // Render every section under light theme without panicking.
        for section in SettingsSection::ALL {
            modal.update(vcx, |m, cx| m.select_section(section, cx));
            vcx.run_until_parked();
        }
    }

    #[gpui::test]
    fn settings_modal_lazily_initializes_section_editors_and_hydrates_on_first_visit(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::runtime::protocol::BridgeEvent;
        use crate::state::types::{DesktopPreferences, TabId};

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            let s = SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-lazy"), cx);
            s.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::ConfigSnapshot(Box::new(sample_config_snapshot())),
                    cx,
                );
            });
            s
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (modal, vcx) =
            cx.add_window_view(|_window, cx| SettingsModal::new(app_clone, session_clone, cx));
        vcx.run_until_parked();

        // Opening on Appearance creates 0 TextEditors and 0 AuthModal entities.
        modal.read_with(vcx, |m, _| {
            assert_eq!(m.active_section(), SettingsSection::Appearance);
            assert_eq!(m.initialized_editor_count(), 0);
            assert!(m.auth_panel().is_none());
        });

        // Visiting Runtime allocates only Runtime's 5 editors and hydrates from snapshot.
        modal.update(vcx, |m, cx| m.select_section(SettingsSection::Runtime, cx));
        vcx.run_until_parked();
        modal.read_with(vcx, |m, cx| {
            assert_eq!(m.initialized_editor_count(), 5);
            assert!(m.auth_panel().is_none());
            let rt = m.runtime_editors.as_ref().expect("runtime editors");
            assert_eq!(rt.max_turn_steps_editor.read(cx).text(), "40");
            assert_eq!(rt.max_provider_retries_editor.read(cx).text(), "4");
            assert_eq!(rt.subagent_timeout_editor.read(cx).text(), "300");
        });

        // Visiting Approver adds 8 editors hydrated with snapshot timeout (45).
        modal.update(vcx, |m, cx| m.select_section(SettingsSection::Approver, cx));
        vcx.run_until_parked();
        modal.read_with(vcx, |m, cx| {
            assert_eq!(m.initialized_editor_count(), 13);
            let ap = m.approver_editors.as_ref().expect("approver editors");
            assert_eq!(ap.timeout_editor.read(cx).text(), "45");
        });

        // Visiting Models allocates Models' 8 editors + AuthModal hydrated with default model.
        modal.update(vcx, |m, cx| m.select_section(SettingsSection::Models, cx));
        vcx.run_until_parked();
        modal.read_with(vcx, |m, cx| {
            assert_eq!(m.initialized_editor_count(), 21);
            assert!(m.auth_panel().is_some());
            let md = m.models_editors.as_ref().expect("models editors");
            assert_eq!(md.default_provider_editor.read(cx).text(), "anthropic");
            assert_eq!(md.default_model_editor.read(cx).text(), "claude-sonnet-5-6");
        });

        // Visiting Sandbox and Permissions fills out the remaining 3 + 2 = 26 editors.
        modal.update(vcx, |m, cx| m.select_section(SettingsSection::Sandbox, cx));
        modal.update(vcx, |m, cx| {
            m.select_section(SettingsSection::Permissions, cx);
        });
        vcx.run_until_parked();
        modal.read_with(vcx, |m, _| {
            assert_eq!(m.initialized_editor_count(), 26);
        });
    }

    #[gpui::test]
    fn settings_modal_gates_observers_against_streaming_and_unrelated_app_updates(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use medal_protocol::TurnId;

        use crate::runtime::protocol::BridgeEvent;
        use crate::state::types::{DesktopPreferences, TabId};

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            let s =
                SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-obs-gate"), cx);
            s.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::ConfigSnapshot(Box::new(sample_config_snapshot())),
                    cx,
                );
            });
            s
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (modal, vcx) =
            cx.add_window_view(|_window, cx| SettingsModal::new(app_clone, session_clone, cx));
        vcx.run_until_parked();

        let notify_count = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&notify_count);
        let _sub = vcx.update(|_window, cx| {
            cx.observe(&modal, move |_entity, _cx| {
                counter.fetch_add(1, Ordering::SeqCst);
            })
        });

        // Streaming deltas and unrelated AppState updates must produce 0 SettingsModal notifies.
        let turn_id = TurnId::new();
        for _ in 0..10 {
            session.update(vcx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::StreamBatch {
                        turn_id,
                        text_delta: "chunk ".to_owned(),
                        thinking_delta: String::new(),
                    },
                    cx,
                );
            });
        }
        app_state.update(vcx, |st, cx| {
            st.set_window_focused(false, cx);
            st.set_session_search("query".to_owned(), cx);
        });
        vcx.run_until_parked();
        assert_eq!(
            notify_count.load(Ordering::SeqCst),
            0,
            "streaming deltas and unrelated AppState changes must not notify SettingsModal"
        );

        // Preference updates (prefs_rev) and ConfigSnapshot updates MUST notify SettingsModal.
        app_state.update(vcx, |st, cx| {
            st.set_notifications_enabled(false, cx);
        });
        vcx.run_until_parked();
        let after_pref = notify_count.load(Ordering::SeqCst);
        assert!(
            after_pref >= 1,
            "prefs_rev update must notify SettingsModal"
        );

        let mut updated_snap = sample_config_snapshot();
        updated_snap.runtime.max_provider_retries = 7;
        session.update(vcx, |vm, cx| {
            let _ = vm.apply_event(BridgeEvent::ConfigSnapshot(Box::new(updated_snap)), cx);
        });
        vcx.run_until_parked();
        assert!(
            notify_count.load(Ordering::SeqCst) > after_pref,
            "ConfigSnapshot update must notify SettingsModal"
        );
    }

    #[gpui::test]
    fn settings_modal_preserves_unsaved_sandbox_edits_across_live_snapshots(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::runtime::protocol::BridgeEvent;
        use crate::state::types::{DesktopPreferences, TabId};

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            let s = SessionViewModel::create(
                TabId::new(),
                PathBuf::from("/tmp/medal-sandbox-dirty"),
                cx,
            );
            s.update(cx, |vm, cx| {
                let _ = vm.apply_event(
                    BridgeEvent::ConfigSnapshot(Box::new(sample_config_snapshot())),
                    cx,
                );
            });
            s
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (modal, vcx) = cx.add_window_view(|_window, cx| {
            SettingsModal::new_for_section(
                app_clone,
                session_clone,
                SettingsSection::Sandbox,
                None,
                cx,
            )
        });
        vcx.run_until_parked();

        // Make a deferred local edit (remove a path & toggle include_dev_caches), marking dirty.
        modal.update(vcx, |m, cx| {
            m.include_dev_caches = true;
            m.remove_writable_path(0, cx);
            assert!(m.sandbox_dirty);
            assert_eq!(m.session_writable_paths, Vec::<String>::new());
        });

        // Simulate a live ConfigSnapshot arriving (e.g. after toggling .git write) that still
        // contains the old persisted sandbox_prefs. Unsaved local edits must NOT be clobbered!
        let mut live_snap = sample_config_snapshot();
        live_snap.sandbox_prefs.allow_git_write = false;
        session.update(vcx, |vm, cx| {
            let _ = vm.apply_event(BridgeEvent::ConfigSnapshot(Box::new(live_snap)), cx);
        });
        vcx.run_until_parked();

        modal.read_with(vcx, |m, _| {
            assert!(m.sandbox_dirty);
            assert!(m.include_dev_caches);
            assert_eq!(m.session_writable_paths, Vec::<String>::new());
        });

        // Saving sandbox defaults clears dirty state so the persisted snapshot syncs cleanly.
        modal.update(vcx, |m, cx| {
            m.save_sandbox_defaults(cx);
            assert!(!m.sandbox_dirty);
        });
    }

    #[gpui::test]
    fn settings_models_toggles_enabled_models_in_app_state(cx: &mut gpui::TestAppContext) {
        use crate::state::types::{DesktopPreferences, TabId};

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            let st = AppState::create(DesktopPreferences::default(), cx);
            st.update(cx, |state, cx| {
                state.set_catalog(
                    vec![
                        CatalogModelChoice {
                            provider_id: "anthropic".to_owned(),
                            model_id: "claude-sonnet-5-6".to_owned(),
                            display_name: "Claude Sonnet 5.6".to_owned(),
                            protocol: WireProtocol::AnthropicMessages,
                            context_window: 200_000,
                            max_output_tokens: 16_384,
                            supports_thinking: true,
                            pricing: None,
                            auth_ready: true,
                            auth_tag: Some("auth.json".to_owned()),
                        },
                        CatalogModelChoice {
                            provider_id: "openai".to_owned(),
                            model_id: "gpt-6.3".to_owned(),
                            display_name: "GPT 6.3".to_owned(),
                            protocol: WireProtocol::OpenAiResponses,
                            context_window: 400_000,
                            max_output_tokens: 32_768,
                            supports_thinking: true,
                            pricing: None,
                            auth_ready: true,
                            auth_tag: Some("auth.json".to_owned()),
                        },
                    ],
                    Vec::new(),
                    Vec::new(),
                    cx,
                );
            });
            st
        });
        let session = cx.update(|cx| {
            SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-enable-models"), cx)
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (modal, vcx) = cx.add_window_view(|_window, cx| {
            SettingsModal::new_for_section(
                app_clone,
                session_clone,
                SettingsSection::Models,
                None,
                cx,
            )
        });
        vcx.run_until_parked();

        assert!(!app_state.read_with(vcx, |s, _| s.is_model_enabled("openai/gpt-6.3")));
        let rev_before = app_state.read_with(vcx, |s, _| s.prefs_rev);

        modal.update(vcx, |m, cx| {
            m.toggle_enabled_model("openai/gpt-6.3", cx);
        });
        vcx.run_until_parked();

        app_state.read_with(vcx, |s, _| {
            assert!(s.is_model_enabled("openai/gpt-6.3"));
            assert!(s.prefs_rev > rev_before);
        });

        modal.update(vcx, |m, cx| {
            m.toggle_enabled_model("openai/gpt-6.3", cx);
        });
        vcx.run_until_parked();

        app_state.read_with(vcx, |s, _| {
            assert!(!s.is_model_enabled("openai/gpt-6.3"));
        });
    }

    #[gpui::test]
    fn enabled_models_list_scroll_is_isolated_from_outer_settings_body(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::state::types::{DesktopPreferences, TabId};

        let catalog: Vec<CatalogModelChoice> = (0..24)
            .map(|idx| CatalogModelChoice {
                provider_id: "my-gateway".to_owned(),
                model_id: format!("workbuddy-ai/model-{idx:02}"),
                display_name: format!("Model {idx:02}"),
                protocol: WireProtocol::OpenAiChat,
                context_window: 128_000,
                max_output_tokens: 8_192,
                supports_thinking: true,
                pricing: None,
                auth_ready: true,
                auth_tag: Some("auth.json".to_owned()),
            })
            .collect();

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            let st = AppState::create(DesktopPreferences::default(), cx);
            st.update(cx, |state, cx| {
                state.set_catalog(catalog, Vec::new(), Vec::new(), cx);
            });
            st
        });
        let session = cx.update(|cx| {
            SessionViewModel::create(
                TabId::new(),
                PathBuf::from("/tmp/medal-settings-scroll-isolation"),
                cx,
            )
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (modal, vcx) = cx.add_window_view(|_window, cx| {
            SettingsModal::new_for_section(
                app_clone,
                session_clone,
                SettingsSection::Models,
                None,
                cx,
            )
        });
        vcx.run_until_parked();

        // Scroll outer Settings down first so the Enabled Models list box is fully visible inside
        // the viewport.
        let body = vcx.debug_bounds("settings-body").unwrap();
        let initial_content_top = vcx.debug_bounds("settings-content").unwrap().top();
        vcx.simulate_event(gpui::ScrollWheelEvent {
            position: gpui::point(body.center().x, body.top() + px(40.0)),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-280.))),
            ..Default::default()
        });
        vcx.run_until_parked();
        let outer_after_outer_scroll = vcx.debug_bounds("settings-content").unwrap().top();
        assert!(
            outer_after_outer_scroll < initial_content_top,
            "outer settings scroll should move settings-content"
        );
        let list_offset_before = modal.read_with(vcx, |m, _| {
            m.enabled_models_scroll.0.borrow().base_handle.offset().y
        });
        assert_eq!(list_offset_before, px(0.0));

        // Now scroll directly over the Enabled Models list box: ONLY the inner model list should
        // scroll; the outer Settings body must not move at all.
        let list_box = vcx
            .debug_bounds("settings-enabled-models-list-box")
            .unwrap();
        let visible_top = list_box.top().max(body.top());
        let visible_bottom = list_box.bottom().min(body.bottom());
        assert!(
            visible_bottom - visible_top > px(40.0),
            "expected enabled models list box to be visible in settings-body: {list_box:?} vs {body:?}"
        );
        let inside_list = gpui::point(list_box.center().x, (visible_top + visible_bottom) * 0.5);
        vcx.simulate_event(gpui::ScrollWheelEvent {
            position: inside_list,
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-220.))),
            ..Default::default()
        });
        vcx.run_until_parked();

        let outer_after_list_scroll = vcx.debug_bounds("settings-content").unwrap().top();
        let list_offset_after = modal.read_with(vcx, |m, _| {
            m.enabled_models_scroll.0.borrow().base_handle.offset().y
        });
        assert!(
            list_offset_after < list_offset_before,
            "scrolling inside enabled models list should scroll the model list (before={list_offset_before:?}, after={list_offset_after:?})"
        );
        assert_eq!(
            outer_after_list_scroll, outer_after_outer_scroll,
            "scrolling inside enabled models list must not simultaneously scroll outer Settings"
        );
    }

    #[gpui::test]
    #[allow(clippy::too_many_lines)]
    fn custom_model_without_provider_auto_enables_canonically_and_cleans_up_on_edit_and_delete(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::runtime::protocol::BridgeEvent;
        use crate::state::types::{DesktopPreferences, TabId};

        let app_state = cx.update(|cx| {
            cx.set_global(MedalTheme::dark());
            AppState::create(DesktopPreferences::default(), cx)
        });
        let session = cx.update(|cx| {
            SessionViewModel::create(TabId::new(), PathBuf::from("/tmp/medal-custom-ids"), cx)
        });
        let mut snap = sample_config_snapshot();
        snap.custom_models.clear();
        session.update(cx, |vm, cx| {
            let _ = vm.apply_event(BridgeEvent::ConfigSnapshot(Box::new(snap)), cx);
        });

        let app_clone = app_state.clone();
        let session_clone = session.clone();
        let (modal, vcx) = cx.add_window_view(|_window, cx| {
            SettingsModal::new_for_section(
                app_clone,
                session_clone,
                SettingsSection::Models,
                None,
                cx,
            )
        });
        vcx.run_until_parked();

        // Save a custom model with NO explicit provider: must auto-enable as
        // `openai-compatible/my-local-llama` matching `build_effective_catalog_entry`.
        modal.update(vcx, |m, cx| {
            let ed = m.models_editors.as_ref().expect("models editors");
            ed.custom_model_id_editor
                .update(cx, |e, cx| e.set_text("my-local-llama", cx));
            ed.custom_model_provider_editor
                .update(cx, TextEditor::clear);
            m.save_custom_model(cx);
        });
        vcx.run_until_parked();

        app_state.read_with(vcx, |s, _| {
            assert_eq!(
                s.preferences.enabled_models,
                vec!["openai-compatible/my-local-llama".to_owned()]
            );
        });

        // Simulate backend inserting the catalog entry + config snapshot: Enabled Models cache
        // must contain ONLY ONE row for `openai-compatible/my-local-llama` (no duplicates!).
        let mut updated_snap = sample_config_snapshot();
        updated_snap.custom_models.clear();
        updated_snap.custom_models.insert(
            "my-local-llama".to_owned(),
            CustomModelConfig {
                provider: None,
                ..CustomModelConfig::default()
            },
        );
        app_state.update(vcx, |state, cx| {
            state.set_catalog(
                vec![CatalogModelChoice {
                    provider_id: "openai-compatible".to_owned(),
                    model_id: "my-local-llama".to_owned(),
                    display_name: "my-local-llama".to_owned(),
                    protocol: WireProtocol::OpenAiChat,
                    context_window: 128_000,
                    max_output_tokens: 8_192,
                    supports_thinking: false,
                    pricing: None,
                    auth_ready: true,
                    auth_tag: None,
                }],
                Vec::new(),
                Vec::new(),
                cx,
            );
        });
        session.update(vcx, |vm, cx| {
            let _ = vm.apply_event(BridgeEvent::ConfigSnapshot(Box::new(updated_snap)), cx);
        });
        vcx.run_until_parked();

        modal.read_with(vcx, |m, _| {
            assert_eq!(m.cached_enabled_entries.len(), 1);
            assert!(matches!(
                m.cached_enabled_entries[0],
                EnabledModelEntry::Catalog(0)
            ));
        });

        // Editing the model's provider from None -> "ollama" disables the old canonical ID and
        // enables `ollama/my-local-llama`.
        modal.update(vcx, |m, cx| {
            m.load_custom_model_for_edit(
                "my-local-llama".to_owned(),
                &CustomModelConfig::default(),
                cx,
            );
            let ed = m.models_editors.as_ref().expect("models editors");
            ed.custom_model_provider_editor
                .update(cx, |e, cx| e.set_text("ollama", cx));
            m.save_custom_model(cx);
        });
        vcx.run_until_parked();

        app_state.read_with(vcx, |s, _| {
            assert_eq!(
                s.preferences.enabled_models,
                vec!["ollama/my-local-llama".to_owned()]
            );
        });

        // Update snapshot to reflect provider = "ollama", then delete the custom model:
        // `enabled_models` must be cleaned up with zero ghost entries left behind.
        let mut ollama_snap = sample_config_snapshot();
        ollama_snap.custom_models.clear();
        ollama_snap.custom_models.insert(
            "my-local-llama".to_owned(),
            CustomModelConfig {
                provider: Some("ollama".to_owned()),
                ..CustomModelConfig::default()
            },
        );
        session.update(vcx, |vm, cx| {
            let _ = vm.apply_event(BridgeEvent::ConfigSnapshot(Box::new(ollama_snap)), cx);
        });
        vcx.run_until_parked();

        modal.update(vcx, |m, cx| {
            m.remove_custom_model("my-local-llama".to_owned(), cx);
        });
        vcx.run_until_parked();

        app_state.read_with(vcx, |s, _| {
            assert_eq!(s.preferences.enabled_models, Vec::<String>::new());
        });
    }
}
