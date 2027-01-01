//! 四级配置加载、合并与优先级解析（`CLI > 项目 .medal.toml > 全局 ~/.medal/config.toml > 模型目录/内置默认`）。

mod files;
mod keys;
mod model;
mod resolve;
#[cfg(test)]
mod tests;
mod types;

#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::time::Duration;

#[cfg(test)]
use medal_core::{PolicyRule, ReasoningEffort, ThinkingConfig};
#[cfg(test)]
use medal_protocol::{PolicyMode, SessionEntry, SessionId, TodoItem};
#[cfg(test)]
use medal_provider::{ModelCatalog, WireProtocol};

#[cfg(test)]
use crate::auth::AuthStore;
#[cfg(test)]
use crate::cli::Cli;
use crate::error::CliError;

pub use crate::prompt::DEFAULT_SYSTEM_PROMPT;
pub use crate::trust::{
    default_trusted_projects_path, is_project_config_trusted, is_project_config_trusted_at,
    project_config_sha256, record_project_config_trust, record_project_config_trust_at,
    revoke_project_config_trust, revoke_project_config_trust_at,
};
pub use medal_app::credentials::ApiKeySource;
pub use medal_app::resume::{
    ResumeCliOverrides, ResumeConfig, ResumeFileConfig, ResumedSessionSettings,
    resolve_resumed_session_settings,
};
pub use medal_app::sandbox::{SandboxPolicyConfig, SandboxPreferences};
pub use medal_app::settings::{parse_effort, parse_policy_mode, parse_thinking_spec};

pub(crate) use files::{
    edit_config_field, edit_config_fields, remove_approver_profile, render_approver_config,
    save_approver, upsert_approver_profile,
};
pub use files::{
    load_project_config_with_trust, load_toml_file, load_toml_file_lenient,
    persist_tui_setting_show_live_thinking, persist_tui_theme, save_toml_file,
};
pub use keys::detect_unknown_config_keys;
#[cfg(test)]
use model::pick_configured_auth_default;
pub(crate) use model::{
    build_effective_catalog_entry, cli_base_url_applies_to_provider, credential_target,
    custom_matches_provider_scope, resolve_api_key_with_source, resolve_live_target,
    resolve_live_target_with_base_url_override, scoped_api_key_env, scoped_file_base_url,
};
pub use model::{resolve_model_override, resolve_model_override_with_auth};
pub use resolve::{resolve_config, resolve_config_with_auth};
pub use types::{
    CustomModelConfig, FileConfig, ResolvedConfig, ResumePrompt, TuiFileConfig, TuiPreferences,
    default_global_config_path, default_starter_config,
};
pub(crate) use types::{SecurityOverrides, resolve_session_dir};
