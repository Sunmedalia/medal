//! Shared launch-time model resolution and credential fallback.
use crate::{
    auth::AuthStore,
    config::{self, ResumeCliOverrides, resolve_live_target_with_base_url_override},
    error::CliError,
    wiring::build_provider,
};
use medal_app::resume::{PreparedResume, prepare_resume_session};
use medal_protocol::SessionId;
use medal_provider::{ModelCatalog, WireProtocol, gateway::discover_gateway_model};
use medal_store::JsonlSessionStore;
#[allow(clippy::too_many_arguments)]
pub async fn apply_startup_resume_settings(
    base_cfg: &config::ResolvedConfig,
    cli_base_url: Option<&str>,
    global_cfg: Option<&config::FileConfig>,
    project_cfg: Option<&config::FileConfig>,
    catalog: &mut ModelCatalog,
    auth_store: &AuthStore,
    session_id: SessionId,
    fork_query: Option<&str>,
    allow_auth_fallback: bool,
) -> Result<(config::ResolvedConfig, PreparedResume, Vec<String>), CliError> {
    apply_startup_resume_settings_with_env(
        base_cfg,
        cli_base_url,
        global_cfg,
        project_cfg,
        catalog,
        auth_store,
        session_id,
        fork_query,
        allow_auth_fallback,
        |k| std::env::var(k).ok(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn apply_startup_resume_settings_with_env(
    base_cfg: &config::ResolvedConfig,
    cli_base_url: Option<&str>,
    global_cfg: Option<&config::FileConfig>,
    project_cfg: Option<&config::FileConfig>,
    catalog: &mut ModelCatalog,
    auth_store: &AuthStore,
    session_id: SessionId,
    fork_query: Option<&str>,
    allow_auth_fallback: bool,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<(config::ResolvedConfig, PreparedResume, Vec<String>), CliError> {
    let store = JsonlSessionStore::new(&base_cfg.session_dir);
    let sandbox = sandbox_baseline(base_cfg, global_cfg, project_cfg);
    let prepared = prepare_resume_session(
        &store,
        session_id,
        fork_query,
        &base_cfg.resume,
        launch_overrides(base_cfg, sandbox),
    )
    .await?;

    let context = ResumeContext {
        base_cfg,
        cli_base_url,
        global_cfg,
        project_cfg,
        catalog,
        auth_store,
        sandbox,
        fallback: if allow_auth_fallback {
            Fallback::Configured
        } else {
            Fallback::Strict
        },
    };
    let (cfg, warnings, _) = context
        .resolve(prepared.session.state(), &prepared.settings, env_lookup)
        .await?;
    Ok((cfg, prepared, warnings))
}

/// Sandbox used outside YOLO. Only trusted project settings can override the global value.
pub(crate) fn sandbox_baseline(
    cfg: &config::ResolvedConfig,
    global: Option<&config::FileConfig>,
    project: Option<&config::FileConfig>,
) -> bool {
    if cfg.policy_mode != medal_protocol::PolicyMode::Yolo {
        return cfg.sandbox_enabled;
    }
    let empty = config::FileConfig::default();
    let project =
        project.filter(|_| cfg.trust_project_config || cfg.explicit_config_path.is_some());
    cfg.security
        .sandbox_enabled(project.unwrap_or(&empty), global.unwrap_or(&empty))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fallback {
    Strict,
    Configured,
    Interactive { provider_ready: bool },
}

pub(crate) fn launch_overrides(
    base_cfg: &config::ResolvedConfig,
    sandbox_enabled: bool,
) -> ResumeCliOverrides {
    ResumeCliOverrides {
        read_only: base_cfg.read_only,
        sandbox_enabled,
        explicit_model: base_cfg.explicit_cli_model,
        explicit_provider: base_cfg.explicit_cli_provider,
        explicit_effort: base_cfg.explicit_cli_effort,
        explicit_mode: base_cfg.explicit_cli_mode,
    }
}

pub(crate) struct ResumeContext<'a> {
    pub base_cfg: &'a config::ResolvedConfig,
    pub cli_base_url: Option<&'a str>,
    pub global_cfg: Option<&'a config::FileConfig>,
    pub project_cfg: Option<&'a config::FileConfig>,
    pub catalog: &'a mut ModelCatalog,
    pub auth_store: &'a AuthStore,
    pub sandbox: bool,
    pub fallback: Fallback,
}

impl ResumeContext<'_> {
    async fn candidate(
        &mut self,
        provider: Option<&str>,
        model: &str,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<config::ResolvedConfig, CliError> {
        let resolve = |catalog: &ModelCatalog| {
            resolve_live_target_with_base_url_override(
                self.base_cfg,
                self.global_cfg,
                self.project_cfg,
                catalog,
                provider,
                model,
                None,
                self.cli_base_url,
                self.auth_store,
                &env_lookup,
            )
        };
        let mut candidate = resolve(self.catalog)?;
        if candidate.base_url.is_some()
            && candidate.catalog_entry.protocol != WireProtocol::AnthropicMessages
            && self
                .catalog
                .lookup(
                    Some(&candidate.catalog_entry.provider_id),
                    &candidate.catalog_entry.model_id,
                )
                .is_none()
            && let Ok(Some(found)) =
                discover_gateway_model(&candidate.catalog_entry, candidate.api_key.as_deref()).await
        {
            self.catalog.insert(found);
            candidate = resolve(self.catalog)?;
            self.catalog.insert(candidate.catalog_entry.clone());
        }
        Ok(candidate)
    }

    pub(crate) async fn resolve(
        mut self,
        state: &medal_core::SessionState,
        settings: &medal_app::resume::ResumedSessionSettings,
        env_lookup: impl Fn(&str) -> Option<String>,
    ) -> Result<(config::ResolvedConfig, Vec<String>, Option<bool>), CliError> {
        let base_cfg = self.base_cfg;
        let fallback = self.fallback;
        let mut next_cfg = base_cfg.clone();
        let mut warnings = settings.warnings.clone();
        if let Some(note) = crate::workspace::recovery_notice(&base_cfg.session_dir, state).await {
            warnings.push(note);
        }
        // Keep an exact live binding for an interactive switch. A legacy log without a
        // provider must be resolved again even if its model name matches the current one.
        let same_binding = matches!(fallback, Fallback::Interactive { .. })
            && settings.model.as_ref() == Some(&base_cfg.model_id)
            && settings.provider.as_deref().is_some_and(|id| {
                id.trim()
                    .eq_ignore_ascii_case(base_cfg.catalog_entry.provider_id.trim())
            });
        if let Some(ref saved_model) = settings.model
            && !same_binding
        {
            let base_ready = match fallback {
                Fallback::Strict
                | Fallback::Interactive {
                    provider_ready: false,
                } => false,
                Fallback::Configured
                | Fallback::Interactive {
                    provider_ready: true,
                } => build_provider(base_cfg).is_ok(),
            };
            let target_label = settings
                .provider
                .as_deref()
                .map_or_else(|| saved_model.clone(), |p| format!("{p}/{saved_model}"));
            match self.candidate(settings.provider.as_deref(), saved_model, env_lookup).await {
                Ok(candidate) if !base_ready || build_provider(&candidate).is_ok() => {
                    next_cfg = candidate;
                }
                Ok(_) => warnings.push(format!(
                    "resumed session model '{target_label}' has no configured credentials; falling back to '{}/{}' (run /login or /model to switch)",
                    base_cfg.catalog_entry.provider_id, base_cfg.model_id
                )),
                Err(err) if base_ready || matches!(fallback, Fallback::Interactive { .. }) => {
                    warnings.push(format!(
                        "failed to resolve resumed session model '{target_label}' ({err}); falling back to '{}/{}'",
                        base_cfg.catalog_entry.provider_id, base_cfg.model_id
                    ));
                }
                Err(err) => return Err(err),
            }
        }

        next_cfg.thinking = medal_app::resume::compatible_thinking(
            settings
                .thinking
                .clone()
                .unwrap_or_else(|| base_cfg.thinking.clone()),
            next_cfg.catalog_entry.capabilities.supports_thinking,
        );
        let policy = medal_app::resume::ResumePolicy::plan(
            settings.policy_mode,
            base_cfg.policy_mode,
            self.sandbox,
            medal_app::settings::PolicyConstraints {
                read_only: next_cfg.read_only,
                sandbox_lock: next_cfg.security.sandbox,
                approver: &next_cfg.approval.provider,
            },
            &mut warnings,
        );
        next_cfg.policy_mode = policy.mode;
        next_cfg.sandbox_enabled = policy.sandbox_enabled;
        Ok((next_cfg, warnings, policy.sandbox_before_yolo))
    }
}
