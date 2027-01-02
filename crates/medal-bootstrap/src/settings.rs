//! Shared host settings persistence, permission rules, live sandbox policy updates, and approver updates.

use std::path::Path;

use medal_app::{
    ChangeKind,
    permissions::{select_rule, unique_rule_id},
    reload::StartupIssue,
    sandbox::{SandboxPolicyUpdate, SandboxPreferences},
};
use medal_core::PolicyRule;
use medal_protocol::{PolicyMode, WireProtocol};
use medal_provider::{CatalogModelEntry, ModelCatalog, ModelPreset};

use crate::{
    config::{
        ConfigEdit, CustomModelConfig, FileConfig, ResolvedConfig, edit_config_field,
        edit_config_fields, render_approver_config,
    },
    error::CliError,
    reviewer::Reviewer,
    wiring::{ProviderUpdate, RuntimeChange, SessionWiringOptions, WiredSession},
};

/// Mutable handles to the on-disk global/project configuration layers owned by a host.
#[derive(Debug)]
pub struct ConfigStore<'a> {
    pub global_config_path: &'a Path,
    pub global_cfg: &'a mut Option<FileConfig>,
    pub project_cfg: &'a mut Option<FileConfig>,
    pub startup_issues: &'a [StartupIssue],
}

impl ConfigStore<'_> {
    /// Active settings file path (`--config` when set, otherwise global `config.toml`).
    pub fn settings_path<'a>(&'a self, cfg: &'a ResolvedConfig) -> &'a Path {
        cfg.explicit_config_path
            .as_deref()
            .unwrap_or(self.global_config_path)
    }

    /// Load the active settings file for editing (checks absolute HOME and explicit config existence).
    pub fn load_for_edit(&self, cfg: &ResolvedConfig) -> Result<FileConfig, CliError> {
        Ok(self.edit(cfg)?.0)
    }

    pub(crate) fn edit(&self, cfg: &ResolvedConfig) -> Result<(FileConfig, ConfigEdit), CliError> {
        if cfg.explicit_config_path.is_none() && !self.global_config_path.is_absolute() {
            return Err(CliError::Config(
                "editing global settings requires an absolute HOME".into(),
            ));
        }
        let path = self.settings_path(cfg);
        let edit = ConfigEdit::read(path)?;
        match edit.parsed()? {
            Some(config) => Ok((config, edit)),
            None if cfg.explicit_config_path.is_some() => Err(CliError::Config(format!(
                "explicit config '{}' is missing",
                path.display()
            ))),
            None => Ok((FileConfig::default(), edit)),
        }
    }

    /// Load the active settings file, refusing to overwrite a global config with syntax errors.
    pub fn load_writable(&self, cfg: &ResolvedConfig) -> Result<FileConfig, CliError> {
        Ok(self.writable_edit(cfg)?.0)
    }

    /// Read one validated layer and retain its original snapshot for conflict detection.
    pub fn writable_edit(
        &self,
        cfg: &ResolvedConfig,
    ) -> Result<(FileConfig, ConfigEdit), CliError> {
        if let Some(StartupIssue::InvalidGlobalConfig { path, .. }) = self
            .startup_issues
            .iter()
            .find(|i| matches!(i, StartupIssue::InvalidGlobalConfig { .. }))
        {
            return Err(CliError::Config(format!(
                "cannot save settings while {} has syntax errors; run /doctor fix first",
                path.display()
            )));
        }
        self.edit(cfg)
    }

    /// Persist a single TOML field via `toml_edit` and update the matching in-memory config layer.
    pub fn save_field(
        &mut self,
        cfg: &ResolvedConfig,
        key: &str,
        subkey: Option<&str>,
        file_cfg: &FileConfig,
    ) -> Result<(), CliError> {
        let saved = edit_config_field(self.settings_path(cfg), key, subkey, file_cfg)?;
        self.store_saved(cfg, saved);
        Ok(())
    }

    /// Persist multiple TOML fields via `toml_edit` and update the matching in-memory config layer.
    pub fn save_fields(
        &mut self,
        cfg: &ResolvedConfig,
        edits: &[(&str, Option<&str>)],
        file_cfg: &FileConfig,
    ) -> Result<(), CliError> {
        let saved = edit_config_fields(self.settings_path(cfg), edits, file_cfg)?;
        self.store_saved(cfg, saved);
        Ok(())
    }

    pub fn store_saved(&mut self, cfg: &ResolvedConfig, saved: FileConfig) {
        if cfg.explicit_config_path.is_some() {
            *self.project_cfg = Some(saved);
        } else {
            *self.global_cfg = Some(saved);
        }
    }

    /// Merge policy rules across global and trusted project layers using a candidate edited layer.
    pub fn merged_policy_rules(
        &self,
        cfg: &ResolvedConfig,
        edited: &FileConfig,
    ) -> Vec<PolicyRule> {
        let (glob, proj) = if cfg.explicit_config_path.is_some() {
            (self.global_cfg.as_ref(), Some(edited))
        } else {
            (Some(edited), self.project_cfg.as_ref())
        };
        let mut rules = glob.map(|g| g.policy_rules.clone()).unwrap_or_default();
        if (cfg.trust_project_config || cfg.explicit_config_path.is_some())
            && let Some(proj) = proj
        {
            rules.extend(proj.policy_rules.iter().cloned());
        }
        rules
    }
}

/// Add a user permission rule, coordinating Core admission and persistence.
pub async fn add_permission_rule(
    wired: &mut WiredSession,
    cfg: &mut ResolvedConfig,
    policy_mode: PolicyMode,
    mut rule: PolicyRule,
    store: &mut ConfigStore<'_>,
    opts: &SessionWiringOptions,
) -> Result<String, CliError> {
    if cfg.ephemeral {
        rule.id = unique_rule_id(&rule.id, &cfg.policy_rules);
        let rule_id = rule.id.clone();
        let mut next_cfg = cfg.clone();
        next_cfg.policy_mode = policy_mode;
        next_cfg.policy_rules.push(rule);
        let change = RuntimeChange::new(next_cfg, ChangeKind::Reload, ProviderUpdate::Keep);
        Box::pin(change.apply(wired, cfg, opts)).await?;
        return Ok(format!(
            "added permission rule '{rule_id}' live (--ephemeral: not written to config.toml)"
        ));
    }

    let (mut target_cfg, edit) = store.writable_edit(cfg)?;
    let mut existing_ids: Vec<PolicyRule> = target_cfg.policy_rules.clone();
    existing_ids.extend(cfg.policy_rules.iter().cloned());
    rule.id = unique_rule_id(&rule.id, &existing_ids);
    let rule_id = rule.id.clone();
    target_cfg.policy_rules.push(rule);

    let mut next_cfg = cfg.clone();
    next_cfg.policy_mode = policy_mode;
    next_cfg.policy_rules = store.merged_policy_rules(cfg, &target_cfg);
    let change = RuntimeChange::new(next_cfg, ChangeKind::Reload, ProviderUpdate::Keep);
    let (saved, write) = edit.field("policy_rules", None, &target_cfg)?;
    Box::pin(change.with_write(write).apply(wired, cfg, opts)).await?;
    store.store_saved(cfg, saved);
    Ok(format!(
        "added permission rule '{rule_id}' and saved to {}",
        store.settings_path(cfg).display()
    ))
}

/// Remove a user permission rule by 1-based index or ID, coordinating Core admission and persistence.
pub async fn remove_permission_rule(
    wired: &mut WiredSession,
    cfg: &mut ResolvedConfig,
    policy_mode: PolicyMode,
    selector: &str,
    store: &mut ConfigStore<'_>,
    opts: &SessionWiringOptions,
) -> Result<String, CliError> {
    let target_rule = select_rule(&cfg.policy_rules, selector)?;
    if cfg.ephemeral {
        let mut next_cfg = cfg.clone();
        next_cfg.policy_mode = policy_mode;
        if let Some(pos) = next_cfg
            .policy_rules
            .iter()
            .position(|r| r.id == target_rule.id)
        {
            next_cfg.policy_rules.remove(pos);
        }
        let change = RuntimeChange::new(next_cfg, ChangeKind::Reload, ProviderUpdate::Keep);
        Box::pin(change.apply(wired, cfg, opts)).await?;
        return Ok(format!(
            "removed permission rule '{}' live (--ephemeral: config.toml unchanged)",
            target_rule.id
        ));
    }

    let (mut target_cfg, edit) = store.writable_edit(cfg)?;
    let Some(pos) = target_cfg
        .policy_rules
        .iter()
        .position(|r| r.id == target_rule.id)
    else {
        return Err(CliError::Config(format!(
            "permission rule '{}' is defined in project .medal.toml, not in {}",
            target_rule.id,
            store.settings_path(cfg).display()
        )));
    };
    target_cfg.policy_rules.remove(pos);

    let mut next_cfg = cfg.clone();
    next_cfg.policy_mode = policy_mode;
    next_cfg.policy_rules = store.merged_policy_rules(cfg, &target_cfg);
    let change = RuntimeChange::new(next_cfg, ChangeKind::Reload, ProviderUpdate::Keep);
    let (saved, write) = edit.field("policy_rules", None, &target_cfg)?;
    Box::pin(change.with_write(write).apply(wired, cfg, opts)).await?;
    store.store_saved(cfg, saved);
    Ok(format!(
        "removed permission rule '{}' and updated {}",
        target_rule.id,
        store.settings_path(cfg).display()
    ))
}

/// Apply a session-scoped OS sandbox boundary update live without weakening disk configuration.
pub async fn apply_sandbox_policy_update(
    wired: &mut WiredSession,
    cfg: &mut ResolvedConfig,
    policy_mode: PolicyMode,
    update: SandboxPolicyUpdate,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
    opts: &SessionWiringOptions,
) -> Result<String, CliError> {
    let mut next = cfg.clone();
    next.policy_mode = policy_mode;
    let msg = stage_sandbox_update(cfg, &mut next, update, global_cfg, project_cfg)?;
    let change = RuntimeChange::new(next, ChangeKind::Reload, ProviderUpdate::Keep);
    Box::pin(change.apply(wired, cfg, opts)).await?;
    Ok(msg)
}

fn stage_sandbox_update(
    cfg: &ResolvedConfig,
    next: &mut ResolvedConfig,
    update: SandboxPolicyUpdate,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
) -> Result<String, CliError> {
    match update {
        SandboxPolicyUpdate::SetGitWrite(enabled) => {
            if cfg.read_only && enabled {
                return Err(CliError::Config(
                    "cannot enable .git writes under --sandbox read-only".to_owned(),
                ));
            }
            next.sandbox_prefs.allow_git_write = enabled;
            Ok(if enabled {
                "enabled .git writes for this session (hooks/config remain locked; configure [sandbox_policy].allow_git_write to persist)".to_owned()
            } else {
                "locked .git read-only for this session".to_owned()
            })
        }
        SandboxPolicyUpdate::AllowWrite(raw_path) => stage_allow_write(cfg, next, &raw_path),
        SandboxPolicyUpdate::AllowRead(raw_path) => {
            let expanded = medal_sandbox::expand_allow_read_paths(&raw_path, &cfg.workspace_root);
            let Some(primary) = expanded.into_iter().next() else {
                return Err(CliError::Config(format!(
                    "refusing unsafe allow-read path '{}' (must not be '/', $HOME, or an ancestor of $HOME)",
                    raw_path.display()
                )));
            };
            if !next.sandbox_prefs.allow_read_paths.contains(&primary) {
                next.sandbox_prefs.allow_read_paths.push(primary.clone());
            }
            Ok(format!(
                "exempted '{}' from sandbox secret read-deny for this session (add to [sandbox_policy].allow_read_paths to persist)",
                primary.display()
            ))
        }
        SandboxPolicyUpdate::AllowSocket(raw_path) => {
            if cfg.read_only {
                return Err(CliError::Config(
                    "cannot allow host Unix sockets under --sandbox read-only".to_owned(),
                ));
            }
            let expanded = medal_sandbox::expand_host_socket_paths(&raw_path, &cfg.workspace_root);
            if expanded.is_empty() {
                return Err(CliError::Config(format!(
                    "refusing unsafe Unix socket path '{}' (must not be '/', $HOME, or an ancestor of $HOME)",
                    raw_path.display()
                )));
            }
            let display_path = expanded[0].display().to_string();
            if !next.sandbox_prefs.allow_unix_sockets.contains(&raw_path) {
                next.sandbox_prefs.allow_unix_sockets.push(raw_path);
            }
            Ok(format!(
                "warning: allowed host Unix socket '{display_path}' for this session (host daemons like docker.sock can bypass sandbox boundaries; add to [sandbox_policy].allow_unix_sockets to persist)"
            ))
        }
        SandboxPolicyUpdate::Reset => {
            let trusted_proj = (cfg.trust_project_config || cfg.explicit_config_path.is_some())
                .then_some(project_cfg)
                .flatten()
                .and_then(|p| p.sandbox_policy.as_ref());
            let glob = global_cfg.and_then(|g| g.sandbox_policy.as_ref());
            next.sandbox_prefs = SandboxPreferences::merge(cfg.read_only, trusted_proj, glob);
            Ok("reset session sandbox policy overrides back to config defaults".to_owned())
        }
    }
}

fn stage_allow_write(
    cfg: &ResolvedConfig,
    next: &mut ResolvedConfig,
    raw_path: &Path,
) -> Result<String, CliError> {
    if cfg.read_only {
        return Err(CliError::Config(
            "cannot add writable paths under --sandbox read-only".to_owned(),
        ));
    }
    let normalized =
        medal_sandbox::normalize_extra_writable_path(raw_path, &cfg.workspace_root).ok_or_else(
            || {
                CliError::Config(format!(
                    "refusing unsafe writable path '{}' (must not be '/', $HOME, or an ancestor of $HOME)",
                    raw_path.display()
                ))
            },
        )?;
    if crate::reviewer::exposes_active_reviewer(cfg, &normalized) {
        return Err(CliError::Config(format!(
            "refusing to allow sandbox writes to '{}' while active approver '{}' resides under it (switch to /approver human first)",
            normalized.display(),
            cfg.approval.provider
        )));
    }
    if !cfg.ephemeral {
        let sess_canon = cfg
            .session_dir
            .canonicalize()
            .unwrap_or_else(|_| cfg.session_dir.clone());
        let norm_canon = normalized
            .canonicalize()
            .unwrap_or_else(|_| normalized.clone());
        if sess_canon.starts_with(&norm_canon) || cfg.session_dir.starts_with(&normalized) {
            return Err(CliError::Config(format!(
                "refusing to allow sandbox writes to '{}' because it contains session storage '{}'",
                normalized.display(),
                cfg.session_dir.display()
            )));
        }
    }
    if !next
        .sandbox_prefs
        .extra_writable_paths
        .contains(&normalized)
    {
        next.sandbox_prefs
            .extra_writable_paths
            .push(normalized.clone());
    }
    Ok(format!(
        "allowed sandbox writes to '{}' for this session (add to [sandbox_policy].extra_writable_paths to persist)",
        normalized.display()
    ))
}

/// Register a custom gateway model entry in `config.toml` (when absent/auto-generated) and catalog.
pub fn register_custom_model(
    cfg: &ResolvedConfig,
    store: &mut ConfigStore<'_>,
    catalog: &mut ModelCatalog,
    provider_id: &str,
    model_id: &str,
    base_url: Option<&str>,
    protocol: Option<WireProtocol>,
) -> Result<(), CliError> {
    if let Some(glob) = custom_model_config(store.load_for_edit(cfg)?, provider_id, model_id) {
        store.save_field(cfg, "models", Some(model_id), &glob)?;
    }
    add_catalog_model(catalog, provider_id, model_id, base_url, protocol);
    Ok(())
}

pub(crate) fn custom_model_config(
    mut glob: FileConfig,
    provider_id: &str,
    model_id: &str,
) -> Option<FileConfig> {
    // URL 和协议跟随 auth.json。仅当模型条目不存在或只有自动写入的 provider 字段时才更新，
    // 保留用户显式声明的能力参数与注释。
    let should_write = match glob.models.get(model_id) {
        None => true,
        Some(existing) => {
            existing.provider.as_deref() != Some(provider_id)
                && existing.protocol.is_none()
                && existing.base_url.is_none()
                && existing.context_window.is_none()
                && existing.max_output_tokens.is_none()
                && existing.supports_thinking.is_none()
                && existing.preserve_reasoning_content.is_none()
        }
    };
    if should_write {
        glob.models.insert(
            model_id.to_owned(),
            CustomModelConfig {
                provider: Some(provider_id.to_owned()),
                ..CustomModelConfig::default()
            },
        );
    }
    should_write.then_some(glob)
}

pub(crate) fn add_catalog_model(
    catalog: &mut ModelCatalog,
    provider_id: &str,
    model_id: &str,
    base_url: Option<&str>,
    protocol: Option<WireProtocol>,
) {
    let proto = protocol.unwrap_or(WireProtocol::OpenAiChat);
    if catalog.lookup(Some(provider_id), model_id).is_none() {
        let template = catalog.lookup(None, model_id);
        let preset = template
            .is_none()
            .then(|| {
                ModelPreset::from_model_id(model_id).or_else(|| {
                    model_id
                        .rsplit_once('/')
                        .and_then(|(_, suffix)| ModelPreset::from_model_id(suffix))
                })
            })
            .flatten();
        catalog.insert(CatalogModelEntry {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            display_name: model_id.to_owned(),
            protocol: proto,
            base_url: base_url.map(str::to_owned),
            env_vars: Vec::new(),
            capabilities: template
                .map(|e| e.capabilities.clone())
                .or_else(|| preset.as_ref().map(|p| p.capabilities.clone()))
                .unwrap_or_default(),
            preserve_reasoning_content: provider_id == "deepseek"
                || template.is_some_and(|e| e.preserve_reasoning_content)
                || preset
                    .as_ref()
                    .is_some_and(|p| p.id.starts_with("deepseek")),
            supports_temperature: template.map_or_else(
                || {
                    preset
                        .as_ref()
                        .map_or(proto == WireProtocol::OpenAiChat, |p| {
                            p.protocol == WireProtocol::OpenAiChat
                        })
                },
                |e| e.supports_temperature,
            ),
            pricing: template.and_then(|e| e.pricing),
            max_compaction_trigger_tokens: template
                .and_then(|e| e.max_compaction_trigger_tokens)
                .or_else(|| {
                    preset
                        .as_ref()
                        .and_then(|p| p.recommended_budget.max_compaction_trigger_tokens)
                }),
        });
    }
}

/// Best-effort persistence of active `provider` and `model` defaults to global `config.toml`.
pub fn persist_active_default_model_best_effort(cfg: &ResolvedConfig, store: &mut ConfigStore<'_>) {
    if cfg.ephemeral || cfg.explicit_config_path.is_some() {
        return;
    }
    let Ok((mut file_cfg, edit)) = store.writable_edit(cfg) else {
        return;
    };
    file_cfg.provider = Some(cfg.catalog_entry.provider_id.clone());
    file_cfg.model = Some(cfg.model_id.clone());
    match edit.save_fields(&[("provider", None), ("model", None)], &file_cfg) {
        Ok(saved) => store.store_saved(cfg, saved),
        Err(err) => tracing::warn!(%err, "failed to persist active provider/model defaults"),
    }
}

/// Switch the delegated approver live on Core and persist the selection when non-ephemeral.
pub async fn set_default_approver(
    wired: &mut WiredSession,
    cfg: &mut ResolvedConfig,
    catalog: &ModelCatalog,
    store: &mut ConfigStore<'_>,
    name: &str,
    profile: Option<Reviewer>,
) -> Result<(), CliError> {
    apply_approver(wired, cfg, catalog, Some(store), name, profile).await
}

/// Change the current session's approver without modifying the saved default.
pub async fn set_session_approver(
    wired: &mut WiredSession,
    cfg: &mut ResolvedConfig,
    catalog: &ModelCatalog,
    name: &str,
) -> Result<(), CliError> {
    apply_approver(wired, cfg, catalog, None, name, None).await
}

async fn apply_approver(
    wired: &mut WiredSession,
    cfg: &mut ResolvedConfig,
    catalog: &ModelCatalog,
    store: Option<&mut ConfigStore<'_>>,
    name: &str,
    profile: Option<Reviewer>,
) -> Result<(), CliError> {
    let revision = wired.sync_live_settings(cfg).await?;
    let mut next = cfg.clone();
    name.clone_into(&mut next.approval.provider);
    if let Some(choice) = &profile {
        next.approval.providers.insert(name.into(), choice.clone());
    }
    let router = crate::reviewer::build(&next, Some(catalog), name)?;
    let (saved, write) = if let Some(store) = store.filter(|_| !next.ephemeral) {
        let (_, edit) = store.writable_edit(cfg)?;
        let (saved, write) = edit.stage(|_, raw| {
            let body = render_approver_config(raw, name, profile.as_ref(), true)?;
            let parsed = toml::from_str(&body).map_err(|e| CliError::Parse(e.to_string()))?;
            Ok((body, parsed))
        })?;
        (Some((store, saved)), Some(write))
    } else {
        (None, None)
    };
    let receipt = wired
        .handle
        .set_reviewer_checked(router, write, Some(revision))
        .await?;
    wired.acknowledge_adapters(receipt.revision);
    cfg.approval = next.approval;
    cfg.explicit_cli_approver = None;
    if let Some((store, saved)) = saved {
        store.store_saved(cfg, saved);
    }
    Ok(())
}
