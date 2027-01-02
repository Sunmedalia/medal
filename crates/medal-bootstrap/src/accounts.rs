//! Shared provider credential management (`auth.json`) and live runtime synchronization.

use std::path::Path;

pub use medal_app::auth::ProviderAuthUpdate;
use medal_app::{
    ChangeKind,
    auth::{AuthEdit, AuthStore, StoredCredential, normalize_provider_id, validate_http_url},
};
use medal_core::{ThinkingConfig, ThinkingMode};
use medal_protocol::PolicyMode;
use medal_provider::ModelCatalog;

use crate::{
    config::{ApiKeySource, ResolvedConfig, resolve_live_target},
    error::CliError,
    settings::{
        ConfigStore, add_catalog_model, custom_model_config,
        persist_active_default_model_best_effort,
    },
    wiring::{ProviderUpdate, RuntimeChange, SessionWiringOptions, WiredSession},
};

/// How provider auth updates build the replacement `ModelProvider`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthProviderPolicy {
    /// Interactive terminal: degrade to a placeholder when credentials are missing.
    AllowPlaceholder,
    /// Native host: require a configured provider, preserving a caller-injected provider
    /// if credentials were updated for a different provider.
    Native { custom_provider: bool },
}

/// Shared mutable host state needed to save or remove provider credentials.
#[derive(Debug)]
pub struct AuthContext<'a> {
    pub wired: &'a mut WiredSession,
    pub cfg: &'a mut ResolvedConfig,
    pub policy_mode: PolicyMode,
    pub provider_ready: bool,
    pub auth_path: &'a Path,
    pub auth_store: &'a mut AuthStore,
    pub catalog: &'a mut ModelCatalog,
    pub store: ConfigStore<'a>,
    pub provider_policy: AuthProviderPolicy,
}

/// Outcome returned after saving or removing credentials and reconfiguring Core.
#[derive(Debug)]
pub struct AuthChange {
    pub provider_id: String,
    pub message: String,
    pub provider_ready: Option<bool>,
}

/// Load `auth.json` for editing, refusing relative HOME or malformed files.
pub fn load_auth_for_edit(auth_path: &Path) -> Result<AuthStore, CliError> {
    Ok(AuthEdit::load(auth_path)?.0)
}

/// Pick the preferred default model when switching to a newly authenticated provider.
pub fn pick_default_model_for_provider(
    catalog: &ModelCatalog,
    provider_id: &str,
) -> Option<String> {
    match provider_id {
        "anthropic" => Some("claude-sonnet-5-6".to_owned()),
        "openai" => Some("gpt-6.3-astra".to_owned()),
        "deepseek" => Some("deepseek-flash".to_owned()),
        other => catalog
            .list_entries(Some(other))
            .into_iter()
            .next()
            .map(|e| e.model_id.clone()),
    }
}

/// Save or update provider credentials in `auth.json` (`0600`) and hot-reload Core.
pub async fn save_provider_auth(
    ctx: &mut AuthContext<'_>,
    update: ProviderAuthUpdate,
    prepare_catalog: impl FnOnce(&str, bool, &mut ModelCatalog),
) -> Result<AuthChange, CliError> {
    let live = ctx.wired.checked_runtime()?;
    let pid = normalize_provider_id(&update.provider_id);
    if pid.is_empty() {
        return Err(CliError::Parse("provider id must not be empty".to_owned()));
    }
    let cleaned_url = validate_http_url(update.base_url.as_deref())?;

    let (mut auth, edit) = AuthEdit::load(ctx.auth_path)?;
    let updated_cred = auth.credential_for_update(
        &pid,
        update.api_key.as_deref(),
        cleaned_url.as_deref(),
        update.protocol,
        update.is_custom,
    )?;
    let existing = auth.get(&pid);
    let endpoint_or_protocol_changed = existing.and_then(StoredCredential::base_url)
        != updated_cred.base_url()
        || existing.and_then(StoredCredential::protocol) != updated_cred.protocol();
    auth.insert(&pid, updated_cred);
    let mut opts = wiring_options(ctx);
    let mut catalog = ctx.catalog.clone();
    prepare_catalog(&pid, endpoint_or_protocol_changed, &mut catalog);
    let mut write = edit.prepare(&auth)?;

    let custom_model_id = update
        .default_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if update.is_custom
        && let Some(ref mid) = custom_model_id
    {
        write = stage_custom_model(ctx, &mut opts, &pid, mid, write)?;
        add_catalog_model(
            &mut catalog,
            &pid,
            mid,
            cleaned_url.as_deref(),
            update.protocol,
        );
    }

    let target_model = custom_model_id.or_else(|| {
        if !ctx.provider_ready && ctx.cfg.catalog_entry.provider_id != pid {
            pick_default_model_for_provider(&catalog, &pid)
        } else {
            None
        }
    });
    let (provider, spec) = target_model.as_deref().map_or(
        (
            ctx.cfg.catalog_entry.provider_id.as_str(),
            ctx.cfg.catalog_entry.model_id.as_str(),
        ),
        |id| (pid.as_str(), id),
    );
    let mut next_cfg = resolve_live_target(
        ctx.cfg,
        opts.global_cfg.as_ref(),
        opts.project_cfg.as_ref(),
        &catalog,
        Some(provider),
        spec,
        live.thinking.effort,
        &auth,
        |k| std::env::var(k).ok(),
    )?;
    next_cfg.policy_mode = live.policy_mode;
    if live.thinking.mode == ThinkingMode::Disabled && target_model.is_none() {
        next_cfg.thinking = ThinkingConfig::disabled();
    }

    let provider_update = select_save_provider_update(ctx.provider_policy, &pid, &next_cfg);
    let change = RuntimeChange::new(next_cfg, ChangeKind::Reload, provider_update)
        .at_revision(live.revision)
        .with_write(write);
    let applied = Box::pin(commit_auth(ctx, opts, auth, catalog, change)).await?;
    let now_ready = applied.provider_ready.unwrap_or(ctx.provider_ready);
    if now_ready
        && (!ctx.provider_ready
            || target_model.is_some()
            || ctx.cfg.catalog_entry.provider_id == pid)
    {
        persist_active_default_model_best_effort(ctx.cfg, &mut ctx.store);
    }

    Ok(AuthChange {
        message: format!(
            "saved credentials for '{}' (active model: {})",
            pid, ctx.cfg.model_id
        ),
        provider_id: pid,
        provider_ready: applied.provider_ready,
    })
}

/// Remove saved credentials for a provider from `auth.json` and immediately evict any
/// revoked live credentials from the active runtime.
pub async fn remove_provider_auth(
    ctx: &mut AuthContext<'_>,
    provider_id: &str,
    prepare_catalog: impl FnOnce(&str, &mut ModelCatalog),
) -> Result<Option<AuthChange>, CliError> {
    let live = ctx.wired.checked_runtime()?;
    let pid = normalize_provider_id(provider_id);
    let (mut auth, edit) = AuthEdit::load(ctx.auth_path)?;
    // Another client may already have deleted the file. Still revoke the
    // local adapter and cache, without creating or rewriting auth.json.
    let removed = auth.remove(&pid);
    let active = matches!(
        &ctx.cfg.api_key_source,
        ApiKeySource::AuthFile { provider_id, .. } if normalize_provider_id(provider_id) == pid
    );
    if !removed && !active && ctx.auth_store.get(&pid).is_none() {
        return Ok(None);
    }
    let opts = wiring_options(ctx);
    let mut catalog = ctx.catalog.clone();
    prepare_catalog(&pid, &mut catalog);
    let mut next_cfg = resolve_live_target(
        ctx.cfg,
        opts.global_cfg.as_ref(),
        opts.project_cfg.as_ref(),
        &catalog,
        Some(&ctx.cfg.catalog_entry.provider_id),
        &ctx.cfg.catalog_entry.model_id,
        live.thinking.effort,
        &auth,
        |k| std::env::var(k).ok(),
    )?;
    next_cfg.policy_mode = live.policy_mode;
    if live.thinking.mode == ThinkingMode::Disabled {
        next_cfg.thinking = ThinkingConfig::disabled();
    }

    let provider_update = select_remove_provider_update(ctx.provider_policy, &pid, &next_cfg);
    let mut change = RuntimeChange::new(next_cfg, ChangeKind::Reload, provider_update)
        .at_revision(live.revision);
    if removed {
        change = change.with_write(edit.prepare(&auth)?);
    }
    let applied = Box::pin(commit_auth(ctx, opts, auth, catalog, change)).await?;
    let now_ready = applied.provider_ready.unwrap_or(ctx.provider_ready);
    if !ctx.cfg.ephemeral
        && ctx.cfg.explicit_config_path.is_none()
        && !now_ready
        && let Ok((mut file_cfg, edit)) = ctx.store.writable_edit(ctx.cfg)
        && file_cfg
            .provider
            .as_deref()
            .map(normalize_provider_id)
            .as_deref()
            == Some(pid.as_str())
    {
        file_cfg.provider = None;
        file_cfg.model = None;
        match edit.save_fields(&[("provider", None), ("model", None)], &file_cfg) {
            Ok(saved) => ctx.store.store_saved(ctx.cfg, saved),
            Err(err) => {
                tracing::warn!(%err, provider = %pid, "failed to clear logged-out default provider");
            }
        }
    }

    Ok(Some(AuthChange {
        message: format!("removed credentials for '{pid}'"),
        provider_id: pid,
        provider_ready: applied.provider_ready,
    }))
}

fn stage_custom_model(
    ctx: &AuthContext<'_>,
    opts: &mut SessionWiringOptions,
    pid: &str,
    mid: &str,
    mut write: medal_core::RuntimeWrite,
) -> Result<medal_core::RuntimeWrite, CliError> {
    let (current, edit) = ctx.store.edit(ctx.cfg)?;
    if let Some(glob) = custom_model_config(current, pid, mid) {
        let (saved, config_write) = edit.field("models", Some(mid), &glob)?;
        if ctx.cfg.explicit_config_path.is_some() {
            opts.project_cfg = Some(saved);
        } else {
            opts.global_cfg = Some(saved);
        }
        write = config_write.then(write);
    }
    Ok(write)
}

async fn commit_auth(
    ctx: &mut AuthContext<'_>,
    mut opts: SessionWiringOptions,
    auth: AuthStore,
    catalog: ModelCatalog,
    change: RuntimeChange,
) -> Result<crate::wiring::AppliedChange, CliError> {
    opts.catalog = Some(catalog.clone());
    opts.auth_store = Some(auth.clone());
    let applied =
        Box::pin(change.apply_with_reviewer_auth(ctx.wired, ctx.cfg, &opts, Some(&auth))).await?;
    *ctx.auth_store = auth;
    *ctx.catalog = catalog;
    *ctx.store.global_cfg = opts.global_cfg;
    *ctx.store.project_cfg = opts.project_cfg;
    Ok(applied)
}

fn wiring_options(ctx: &AuthContext<'_>) -> SessionWiringOptions {
    SessionWiringOptions {
        interactive: ctx.wired.is_interactive(),
        auto_title: ctx.wired.is_auto_title_enabled(),
        catalog: None,
        auth_store: None,
        global_cfg: ctx.store.global_cfg.clone(),
        project_cfg: ctx.store.project_cfg.clone(),
    }
}

fn select_save_provider_update(
    policy: AuthProviderPolicy,
    saved_provider: &str,
    next_cfg: &ResolvedConfig,
) -> ProviderUpdate {
    match policy {
        AuthProviderPolicy::AllowPlaceholder => ProviderUpdate::AllowPlaceholder,
        AuthProviderPolicy::Native {
            custom_provider: true,
        } if next_cfg.catalog_entry.provider_id != saved_provider => ProviderUpdate::Keep,
        AuthProviderPolicy::Native { .. } => ProviderUpdate::RequireConfigured,
    }
}

fn select_remove_provider_update(
    policy: AuthProviderPolicy,
    removed_provider: &str,
    next_cfg: &ResolvedConfig,
) -> ProviderUpdate {
    match policy {
        AuthProviderPolicy::Native {
            custom_provider: true,
        } if next_cfg.catalog_entry.provider_id != removed_provider => ProviderUpdate::Keep,
        // Always replace an active revoked provider with an UnconfiguredProvider so the
        // deleted credential cannot remain live in memory.
        AuthProviderPolicy::AllowPlaceholder | AuthProviderPolicy::Native { .. } => {
            ProviderUpdate::AllowPlaceholder
        }
    }
}
