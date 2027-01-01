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
    let prepared = prepare_resume_session(
        &store,
        session_id,
        fork_query,
        &base_cfg.resume,
        launch_overrides(base_cfg),
    )
    .await?;

    let (cfg, warnings) = resolve_settings(
        base_cfg,
        cli_base_url,
        global_cfg,
        project_cfg,
        catalog,
        auth_store,
        prepared.session.state(),
        &prepared.settings,
        allow_auth_fallback,
        env_lookup,
    )
    .await?;
    Ok((cfg, prepared, warnings))
}

pub(crate) fn launch_overrides(base_cfg: &config::ResolvedConfig) -> ResumeCliOverrides {
    ResumeCliOverrides {
        read_only: base_cfg.read_only,
        sandbox_enabled: base_cfg.sandbox_enabled,
        explicit_model: base_cfg.explicit_cli_model,
        explicit_provider: base_cfg.explicit_cli_provider,
        explicit_effort: base_cfg.explicit_cli_effort,
        explicit_mode: base_cfg.explicit_cli_mode,
    }
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) async fn resolve_settings(
    base_cfg: &config::ResolvedConfig,
    cli_base_url: Option<&str>,
    global_cfg: Option<&config::FileConfig>,
    project_cfg: Option<&config::FileConfig>,
    catalog: &mut ModelCatalog,
    auth_store: &AuthStore,
    state: &medal_core::SessionState,
    settings: &medal_app::resume::ResumedSessionSettings,
    allow_auth_fallback: bool,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<(config::ResolvedConfig, Vec<String>), CliError> {
    let mut next_cfg = base_cfg.clone();
    let mut warnings = settings.warnings.clone();
    if let Some(note) =
        crate::workspace::recovery_notice(&base_cfg.session_dir, state.session_id(), state.head())
            .await
    {
        warnings.push(note);
    }
    let base_ready = build_provider(base_cfg).is_ok();

    if let Some(ref saved_model) = settings.model {
        let target_label = settings
            .provider
            .as_deref()
            .map_or_else(|| saved_model.clone(), |p| format!("{p}/{saved_model}"));
        let mut candidate_res = resolve_live_target_with_base_url_override(
            base_cfg,
            global_cfg,
            project_cfg,
            catalog,
            settings.provider.as_deref(),
            saved_model,
            None,
            cli_base_url,
            auth_store,
            &env_lookup,
        );
        if let Ok(ref candidate) = candidate_res
            && candidate.base_url.is_some()
            && candidate.catalog_entry.protocol != WireProtocol::AnthropicMessages
            && catalog
                .lookup(
                    Some(&candidate.catalog_entry.provider_id),
                    &candidate.catalog_entry.model_id,
                )
                .is_none()
            && let Ok(Some(found)) =
                discover_gateway_model(&candidate.catalog_entry, candidate.api_key.as_deref()).await
        {
            catalog.insert(found);
            candidate_res = resolve_live_target_with_base_url_override(
                base_cfg,
                global_cfg,
                project_cfg,
                catalog,
                settings.provider.as_deref(),
                saved_model,
                None,
                cli_base_url,
                auth_store,
                &env_lookup,
            );
            if let Ok(ref refreshed) = candidate_res {
                catalog.insert(refreshed.catalog_entry.clone());
            }
        }

        match candidate_res {
            Ok(candidate) => {
                if build_provider(&candidate).is_ok() || !allow_auth_fallback || !base_ready {
                    next_cfg = candidate;
                } else {
                    warnings.push(format!(
                        "resumed session model '{target_label}' has no configured credentials; falling back to '{}/{}' (run /login or /model to switch)",
                        base_cfg.catalog_entry.provider_id, base_cfg.model_id
                    ));
                }
            }
            Err(err) if allow_auth_fallback && base_ready => {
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
    if let Some(saved_mode) = settings.policy_mode {
        next_cfg.policy_mode = medal_app::resume::constrain_mode(
            saved_mode,
            next_cfg.read_only,
            next_cfg.security.sandbox == Some(true),
            &next_cfg.approval.provider,
            &mut warnings,
        );
    }
    if next_cfg.policy_mode == medal_protocol::PolicyMode::Yolo && !next_cfg.read_only {
        next_cfg.sandbox_enabled = false;
    } else if base_cfg.policy_mode == medal_protocol::PolicyMode::Yolo
        && next_cfg.policy_mode != medal_protocol::PolicyMode::Yolo
    {
        let empty = crate::config::FileConfig::default();
        let proj_ref = project_cfg
            .filter(|_| next_cfg.trust_project_config || next_cfg.explicit_config_path.is_some())
            .unwrap_or(&empty);
        let glob_ref = global_cfg.unwrap_or(&empty);
        next_cfg.sandbox_enabled = next_cfg.security.sandbox_enabled(proj_ref, glob_ref);
    }

    Ok((next_cfg, warnings))
}
