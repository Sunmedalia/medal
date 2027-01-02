//! In-process client with the same production adapters as the terminal.
pub use crate::wiring::commit_runtime;
use crate::{
    accounts::{
        AuthContext, AuthProviderPolicy, ProviderAuthUpdate, remove_provider_auth,
        save_provider_auth,
    },
    auth::{AuthStore, default_auth_path, normalize_provider_id, validate_http_url},
    catalog_cache::fetch_and_cache_catalog,
    config::{
        CustomModelConfig, FileConfig, ResolvedConfig, ResumeFileConfig, SandboxPolicyConfig,
        build_effective_catalog_entry, parse_policy_mode, parse_thinking_spec, resolve_live_target,
        resolve_model_override_with_auth,
    },
    error::CliError,
    reload::{
        ContextRefreshReport, ReloadProviderPolicy, ReloadReport, ReloadRequest, StartupIssue,
        apply_context_refresh, default_reload_catalog, prepare_context_refresh, reload_from_disk,
    },
    reviewer::{
        ApprovalConfig, dry_run_saved_verbose, dry_run_test_cli_verbose, validate_profile_name,
    },
    settings::{
        ConfigStore, add_permission_rule, apply_sandbox_policy_update, remove_permission_rule,
    },
    wiring::{ProviderUpdate, RuntimeChange, SessionWiringOptions, WiredSession},
};
use medal_app::{
    AppSession, ChangeKind, SessionHost,
    sandbox::SandboxPolicyUpdate,
    settings::{PolicyChange, PolicyConstraints},
    workspace::{Operation, Report},
};
use medal_core::{CacheTtl, ModelProvider, PolicyRule, SessionHandle};
use medal_protocol::{AgentEvent, SessionId};
use medal_provider::{
    CatalogModelEntry, ModelCatalog, WireProtocol, gateway::discover_gateway_model,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
pub async fn resolve_model(
    cfg: &ResolvedConfig,
    global: Option<&FileConfig>,
    project: Option<&FileConfig>,
    catalog: &mut ModelCatalog,
    auth: &AuthStore,
    explicit_provider: Option<&str>,
    model_spec: &str,
) -> Result<ResolvedConfig, CliError> {
    let trimmed = model_spec.trim();
    let explicit_split = if let Some(provider) = explicit_provider {
        let norm = normalize_provider_id(provider.trim());
        (!norm.is_empty()).then_some((norm, trimmed.to_owned()))
    } else if catalog.lookup(None, trimmed).is_none()
        && let Some((provider, id)) = trimmed.split_once('/')
    {
        let norm = normalize_provider_id(provider.trim());
        let clean_id = id.trim();
        (!norm.is_empty()
            && !clean_id.is_empty()
            && (catalog.lookup(Some(&norm), clean_id).is_some() || auth.get(&norm).is_some()))
        .then_some((norm, clean_id.to_owned()))
    } else {
        None
    };

    let mut next_cfg = if let Some((ref pid, ref id)) = explicit_split {
        resolve_live_target(
            cfg,
            global,
            project,
            catalog,
            Some(pid),
            id,
            None,
            auth,
            |k| std::env::var(k).ok(),
        )?
    } else {
        resolve_model_override_with_auth(cfg, global, project, catalog, trimmed, None, auth, |k| {
            std::env::var(k).ok()
        })?
    };

    if next_cfg.base_url.is_some()
        && next_cfg.catalog_entry.protocol != WireProtocol::AnthropicMessages
        && catalog
            .lookup(
                Some(&next_cfg.catalog_entry.provider_id),
                &next_cfg.catalog_entry.model_id,
            )
            .is_none()
        && let Ok(Some(found)) =
            discover_gateway_model(&next_cfg.catalog_entry, next_cfg.api_key.as_deref()).await
    {
        catalog.insert(found);
        next_cfg = if let Some((ref pid, ref id)) = explicit_split {
            resolve_live_target(
                cfg,
                global,
                project,
                catalog,
                Some(pid),
                id,
                None,
                auth,
                |k| std::env::var(k).ok(),
            )?
        } else {
            resolve_model_override_with_auth(
                cfg,
                global,
                project,
                catalog,
                trimmed,
                None,
                auth,
                |k| std::env::var(k).ok(),
            )?
        };
        catalog.insert(next_cfg.catalog_entry.clone());
    }

    Ok(next_cfg)
}

/// Bind resolved launch restrictions to the shared live mode transition.
pub fn plan_policy_change(
    cfg: &ResolvedConfig,
    current: medal_protocol::PolicyMode,
    target: medal_protocol::PolicyMode,
    sandbox_before_yolo: Option<bool>,
) -> Result<PolicyChange, CliError> {
    Ok(PolicyConstraints {
        read_only: cfg.read_only,
        sandbox_lock: cfg.security.sandbox,
        approver: &cfg.approval.provider,
    }
    .plan(current, target, cfg.sandbox_enabled, sandbox_before_yolo)?)
}

pub type Client = AppSession<NativeHost>;

/// Detached handle for running read-only change inspection or restore operations off a caller's
/// actor loop without borrowing [`NativeHost`].
#[derive(Debug, Clone)]
pub struct DetachedChangesInspector {
    config: ResolvedConfig,
    handle: SessionHandle,
    tracker: Arc<medal_tools::FileReadTracker>,
}

impl DetachedChangesInspector {
    /// Inspect tracked workspace changes starting from 1-based user turn `from`.
    pub async fn changes(&self, from: usize) -> Result<Report, CliError> {
        let mode = self.handle.policy_mode().await?;
        crate::workspace::inspect(
            &self.config,
            mode,
            &self.handle,
            &self.tracker,
            from,
            Operation::List,
        )
        .await
    }

    /// Load a unified diff preview for a single 1-based change row `index`.
    pub async fn preview_restore(&self, from: usize, index: usize) -> Result<Report, CliError> {
        let mode = self.handle.policy_mode().await?;
        crate::workspace::inspect(
            &self.config,
            mode,
            &self.handle,
            &self.tracker,
            from,
            Operation::Diff(index),
        )
        .await
    }

    /// Restore a single tracked file (`Some(index)`) or all tracked files (`None`).
    pub async fn restore(&self, from: usize, index: Option<usize>) -> Result<Report, CliError> {
        let mode = self.handle.policy_mode().await?;
        crate::workspace::inspect(
            &self.config,
            mode,
            &self.handle,
            &self.tracker,
            from,
            Operation::Restore(index),
        )
        .await
    }
}

/// Target for [`NativeHost::test_approver`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApproverTestTarget {
    /// Dry-run an already-saved approver profile by name.
    Saved(String),
    /// Dry-run an unsaved CLI approver candidate without writing configuration.
    CliDraft {
        name: String,
        command: PathBuf,
        args: Vec<String>,
        pass_env: Vec<String>,
        instructions_file: Option<PathBuf>,
    },
}

/// Patch for persisting top-level default settings in global `config.toml`.
///
/// Fields set to `None` are left untouched on disk. Passing `Some("")` for string fields clears
/// the saved override.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DefaultSettingsPatch {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub policy_mode: Option<String>,
    pub cache_ttl: Option<CacheTtl>,
}

/// Patch for persisting runtime guardrails, discovery toggles, `[resume]`, and `[sandbox_policy]`
/// defaults to global `config.toml`, followed by a live reload.
///
/// Fields set to `None` are left untouched on disk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimePreferencesPatch {
    pub load_skills: Option<bool>,
    pub load_project_memory: Option<bool>,
    pub strict_read_before_edit: Option<bool>,
    pub synthesize_on_max_steps: Option<bool>,
    pub max_tokens: Option<Option<u32>>,
    pub max_turn_steps: Option<Option<usize>>,
    pub max_subagent_steps: Option<Option<usize>>,
    pub max_provider_retries: Option<u32>,
    pub subagent_timeout_secs: Option<Option<u64>>,
    pub resume: Option<ResumeFileConfig>,
    pub sandbox_policy: Option<SandboxPolicyConfig>,
}

/// Production launch bundle. The optional provider is for custom transports and offline tests.
pub struct Launch {
    pub config: ResolvedConfig,
    pub options: SessionWiringOptions,
    pub provider: Option<Arc<dyn ModelProvider>>,
    /// Allow startup when provider credentials are missing by installing a placeholder provider
    /// (`provider_ready() == false`) so interactive/GUI clients can recover via login.
    pub allow_unconfigured: bool,
}
impl Launch {
    pub fn new(config: ResolvedConfig) -> Self {
        Self {
            config,
            options: SessionWiringOptions::default(),
            provider: None,
            allow_unconfigured: false,
        }
    }
}
impl std::fmt::Debug for Launch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Launch")
            .field("model", &self.config.model_id)
            .field("allow_unconfigured", &self.allow_unconfigured)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct NativeHost {
    wired: WiredSession,
    launch: Launch,
    sandbox_before_yolo: Option<bool>,
    yolo_confirmed: bool,
    custom_provider: bool,
    provider_ready: bool,
    baseline_thinking: medal_core::ThinkingConfig,
    pub warnings: Vec<String>,
    pub issues: Vec<StartupIssue>,
}
impl NativeHost {
    pub const fn config(&self) -> &ResolvedConfig {
        &self.launch.config
    }

    pub const fn provider_ready(&self) -> bool {
        self.provider_ready
    }

    pub const fn catalog(&self) -> Option<&ModelCatalog> {
        self.launch.options.catalog.as_ref()
    }

    pub const fn auth_store(&self) -> Option<&AuthStore> {
        self.launch.options.auth_store.as_ref()
    }

    pub const fn sandbox_enabled(&self) -> bool {
        self.launch.config.sandbox_enabled
    }

    pub fn workspace_root(&self) -> &Path {
        &self.launch.config.workspace_root
    }

    pub fn bg_shells(&self) -> Arc<medal_tools::BackgroundShellManager> {
        self.wired.bg_shells()
    }

    /// Build a cloneable, detached inspector so background actors can run `changes`,
    /// `preview_restore`, and `restore` off their command loop.
    pub fn detached_changes_inspector(&self) -> DetachedChangesInspector {
        DetachedChangesInspector {
            config: self.launch.config.clone(),
            handle: self.wired.handle.clone(),
            tracker: self.wired.file_tracker(),
        }
    }

    /// Merge a discovered model catalog entry into the host's live catalog (used after off-loop
    /// gateway model discovery so `select_model` does not stall on HTTP).
    pub fn insert_catalog_entry(&mut self, entry: CatalogModelEntry) {
        self.launch
            .options
            .catalog
            .get_or_insert_with(ModelCatalog::builtin)
            .insert(entry);
    }

    pub const fn global_config(&self) -> Option<&FileConfig> {
        self.launch.options.global_cfg.as_ref()
    }

    pub const fn project_config(&self) -> Option<&FileConfig> {
        self.launch.options.project_cfg.as_ref()
    }

    /// Validate, persist, and apply a full `[approval]` configuration live on Core.
    pub async fn save_approval_config(
        &mut self,
        config: ApprovalConfig,
    ) -> Result<String, CliError> {
        if !(1..=300).contains(&config.timeout_secs) {
            return Err(CliError::Config(
                "approval.timeout_secs must be between 1 and 300".into(),
            ));
        }
        for profile_name in config.providers.keys() {
            validate_profile_name(profile_name)?;
        }

        let revision = self
            .wired
            .sync_live_settings(&mut self.launch.config)
            .await?;
        config.validate_active(
            self.launch.config.policy_mode,
            self.launch.config.sandbox_enabled,
            false,
        )?;

        let mut next = self.launch.config.clone();
        next.approval = config.clone();
        let fallback_catalog = ModelCatalog::builtin();
        let catalog = self
            .launch
            .options
            .catalog
            .as_ref()
            .unwrap_or(&fallback_catalog);
        let router = crate::reviewer::build(&next, Some(catalog), &next.approval.provider)?;

        let global_config_path = self.launch.config.medal_home.join("config.toml");
        let (saved_cfg, write) = if self.launch.config.ephemeral {
            (None, None)
        } else {
            let cfg_snap = self.launch.config.clone();
            let issues = self.issues.clone();
            let approval_cfg = config.clone();
            let (saved, write) = tokio::task::spawn_blocking(move || {
                let mut g = None;
                let mut p = None;
                let store = ConfigStore {
                    global_config_path: &global_config_path,
                    global_cfg: &mut g,
                    project_cfg: &mut p,
                    startup_issues: &issues,
                };
                let (mut file_cfg, edit) = store.writable_edit(&cfg_snap)?;
                file_cfg.approval = Some(approval_cfg);
                edit.field("approval", None, &file_cfg)
            })
            .await
            .map_err(|err| CliError::Config(format!("config edit task failed: {err}")))??;
            (Some(saved), Some(write))
        };

        let receipt = self
            .wired
            .handle
            .set_reviewer_checked(router, write, Some(revision))
            .await?;
        self.wired.acknowledge_adapters(receipt.revision);
        self.launch.config.approval = config;
        self.launch.config.explicit_cli_approver = None;

        if let Some(saved) = saved_cfg {
            let global_config_path = self.launch.config.medal_home.join("config.toml");
            let mut store = ConfigStore {
                global_config_path: &global_config_path,
                global_cfg: &mut self.launch.options.global_cfg,
                project_cfg: &mut self.launch.options.project_cfg,
                startup_issues: &self.issues,
            };
            store.store_saved(&self.launch.config, saved);
            Ok(format!(
                "Saved approval config (active: {})",
                self.launch.config.approval.label()
            ))
        } else {
            Ok(format!(
                "Applied approval config live (active: {}; --ephemeral: not written to config.toml)",
                self.launch.config.approval.label()
            ))
        }
    }

    /// Remove a saved approver profile, falling back to `"human"` if it was active.
    pub async fn remove_approver_profile(&mut self, name: &str) -> Result<bool, CliError> {
        let trimmed = name.trim();
        validate_profile_name(trimmed)?;
        let revision = self
            .wired
            .sync_live_settings(&mut self.launch.config)
            .await?;

        let mut next_approval = self.launch.config.approval.clone();
        let removed_live = next_approval.providers.remove(trimmed).is_some();
        let was_active_live = next_approval.provider == trimmed;
        if was_active_live {
            next_approval.provider = "human".into();
        }

        if self.launch.config.ephemeral {
            if !removed_live && !was_active_live {
                return Ok(false);
            }
            if was_active_live {
                let receipt = self
                    .wired
                    .handle
                    .set_reviewer_checked(None, None, Some(revision))
                    .await?;
                self.wired.acknowledge_adapters(receipt.revision);
                self.launch.config.explicit_cli_approver = None;
            }
            self.launch.config.approval = next_approval;
            return Ok(true);
        }

        let global_config_path = self.launch.config.medal_home.join("config.toml");
        let cfg_snap = self.launch.config.clone();
        let issues = self.issues.clone();
        let trimmed_owned = trimmed.to_owned();
        let (file_cfg, edit, removed_disk, reset_disk) = tokio::task::spawn_blocking(move || {
            let mut g = None;
            let mut p = None;
            let store = ConfigStore {
                global_config_path: &global_config_path,
                global_cfg: &mut g,
                project_cfg: &mut p,
                startup_issues: &issues,
            };
            let (mut file_cfg, edit) = store.writable_edit(&cfg_snap)?;
            let (removed_disk, reset_disk) = match file_cfg.approval.as_mut() {
                Some(approval) => {
                    let removed = approval.providers.remove(&trimmed_owned).is_some();
                    let reset = if approval.provider == trimmed_owned {
                        approval.provider = "human".into();
                        true
                    } else {
                        false
                    };
                    (removed, reset)
                }
                None => (false, false),
            };
            Ok::<_, CliError>((file_cfg, edit, removed_disk, reset_disk))
        })
        .await
        .map_err(|err| CliError::Config(format!("config edit task failed: {err}")))??;
        if !removed_disk && !reset_disk && !removed_live && !was_active_live {
            return Ok(false);
        }

        let saved = if was_active_live {
            let (saved, write) = edit.field("approval", None, &file_cfg)?;
            let receipt = self
                .wired
                .handle
                .set_reviewer_checked(None, Some(write), Some(revision))
                .await?;
            self.wired.acknowledge_adapters(receipt.revision);
            self.launch.config.explicit_cli_approver = None;
            saved
        } else {
            tokio::task::spawn_blocking(move || edit.save_fields(&[("approval", None)], &file_cfg))
                .await
                .map_err(|err| CliError::Config(format!("config save task failed: {err}")))??
        };
        self.launch.config.approval = next_approval;
        let global_config_path = self.launch.config.medal_home.join("config.toml");
        let mut store = ConfigStore {
            global_config_path: &global_config_path,
            global_cfg: &mut self.launch.options.global_cfg,
            project_cfg: &mut self.launch.options.project_cfg,
            startup_issues: &self.issues,
        };
        store.store_saved(&self.launch.config, saved);
        Ok(true)
    }

    /// Run a non-destructive synthetic approval dry-run against a saved profile or unsaved CLI draft.
    pub async fn test_approver(&self, target: ApproverTestTarget) -> Result<String, CliError> {
        let fallback_catalog = ModelCatalog::builtin();
        let catalog = self
            .launch
            .options
            .catalog
            .as_ref()
            .unwrap_or(&fallback_catalog);
        match target {
            ApproverTestTarget::Saved(name) => {
                dry_run_saved_verbose(&self.launch.config, catalog, name.trim()).await
            }
            ApproverTestTarget::CliDraft {
                name,
                command,
                args,
                pass_env,
                instructions_file,
            } => {
                let label = name.trim();
                let label = if label.is_empty() { "draft" } else { label };
                let (resp, latency_ms) = dry_run_test_cli_verbose(
                    &self.launch.config,
                    label,
                    &command,
                    &args,
                    &pass_env,
                    instructions_file.as_deref(),
                )
                .await?;
                Ok(format!(
                    "{label} (CLI · {}) · {:?} ({latency_ms}ms) {}",
                    command.display(),
                    resp.decision,
                    resp.reason
                ))
            }
        }
    }

    /// Create or update `[models.<id>]` in global config and merge into the active catalog.
    pub async fn upsert_custom_model(
        &mut self,
        id: String,
        cfg: CustomModelConfig,
    ) -> Result<String, CliError> {
        self.upsert_custom_model_with_rename(id, None, cfg).await
    }

    /// Atomically create or update `[models.<id>]`, optionally removing `previous_id` in the
    /// same locked config write so a failed rename never deletes the original model entry.
    pub async fn upsert_custom_model_with_rename(
        &mut self,
        id: String,
        previous_id: Option<&str>,
        mut cfg: CustomModelConfig,
    ) -> Result<String, CliError> {
        let model_id = id.trim().to_owned();
        if model_id.is_empty() {
            return Err(CliError::Parse("model id must not be empty".into()));
        }
        let rename_old = previous_id
            .map(str::trim)
            .filter(|old| !old.is_empty() && *old != model_id)
            .map(str::to_owned);
        cfg.base_url = validate_http_url(cfg.base_url.as_deref())?;
        cfg.provider = cfg
            .provider
            .as_deref()
            .map(normalize_provider_id)
            .filter(|s| !s.is_empty());

        if self.launch.config.ephemeral {
            let models = &mut self
                .launch
                .options
                .global_cfg
                .get_or_insert_with(FileConfig::default)
                .models;
            if let Some(ref old_id) = rename_old {
                models.remove(old_id);
            }
            models.insert(model_id.clone(), cfg);
            if rename_old.is_some() {
                self.launch.options.catalog = Some(default_reload_catalog(&self.launch.config));
            }
            self.sync_custom_models_into_catalog();
            return Ok(format!(
                "Registered custom model '{model_id}' live (--ephemeral: not written to config.toml)"
            ));
        }

        let global_config_path = self.launch.config.medal_home.join("config.toml");
        let cfg_snap = self.launch.config.clone();
        let issues = self.issues.clone();
        let model_id_for_save = model_id.clone();
        let rename_old_for_save = rename_old.clone();
        let (saved, saved_path) = tokio::task::spawn_blocking(move || {
            let mut g = None;
            let mut p = None;
            let store = ConfigStore {
                global_config_path: &global_config_path,
                global_cfg: &mut g,
                project_cfg: &mut p,
                startup_issues: &issues,
            };
            let saved_path = store.settings_path(&cfg_snap).to_path_buf();
            let (mut file_cfg, edit) = store.writable_edit(&cfg_snap)?;
            let mut edits: Vec<(&str, Option<&str>)> = Vec::with_capacity(2);
            if let Some(ref old_id) = rename_old_for_save {
                file_cfg.models.remove(old_id);
                edits.push(("models", Some(old_id.as_str())));
            }
            file_cfg.models.insert(model_id_for_save.clone(), cfg);
            edits.push(("models", Some(model_id_for_save.as_str())));
            let saved = edit.save_fields(&edits, &file_cfg)?;
            Ok::<_, CliError>((saved, saved_path))
        })
        .await
        .map_err(|err| CliError::Config(format!("config save task failed: {err}")))??;
        {
            let global_config_path = self.launch.config.medal_home.join("config.toml");
            let mut store = ConfigStore {
                global_config_path: &global_config_path,
                global_cfg: &mut self.launch.options.global_cfg,
                project_cfg: &mut self.launch.options.project_cfg,
                startup_issues: &self.issues,
            };
            store.store_saved(&self.launch.config, saved);
        }
        if rename_old.is_some() {
            self.launch.options.catalog = Some(default_reload_catalog(&self.launch.config));
        }
        self.sync_custom_models_into_catalog();
        if self.launch.config.model_id == model_id
            || rename_old
                .as_deref()
                .is_some_and(|old| self.launch.config.model_id == old)
        {
            let _ = medal_app::session::ConfigurationHost::reload_config(self, None).await?;
        }
        Ok(format!(
            "Saved custom model '{model_id}' to {}",
            saved_path.display()
        ))
    }

    /// Remove `[models.<id>]` from global config and refresh the active catalog.
    pub async fn remove_custom_model(&mut self, id: &str) -> Result<bool, CliError> {
        let model_id = id.trim();
        if model_id.is_empty() {
            return Err(CliError::Parse("model id must not be empty".into()));
        }

        if self.launch.config.ephemeral {
            let removed = self
                .launch
                .options
                .global_cfg
                .as_mut()
                .and_then(|g| g.models.remove(model_id))
                .is_some();
            if removed {
                self.launch.options.catalog = Some(default_reload_catalog(&self.launch.config));
                self.sync_custom_models_into_catalog();
            }
            return Ok(removed);
        }

        let global_config_path = self.launch.config.medal_home.join("config.toml");
        let cfg_snap = self.launch.config.clone();
        let issues = self.issues.clone();
        let model_id_owned = model_id.to_owned();
        let saved_opt = tokio::task::spawn_blocking(move || {
            let mut g = None;
            let mut p = None;
            let store = ConfigStore {
                global_config_path: &global_config_path,
                global_cfg: &mut g,
                project_cfg: &mut p,
                startup_issues: &issues,
            };
            let (mut file_cfg, edit) = store.writable_edit(&cfg_snap)?;
            if file_cfg.models.remove(&model_id_owned).is_none() {
                return Ok::<_, CliError>(None);
            }
            let saved = edit.save_fields(&[("models", Some(&model_id_owned))], &file_cfg)?;
            Ok(Some(saved))
        })
        .await
        .map_err(|err| CliError::Config(format!("config save task failed: {err}")))??;
        let Some(saved) = saved_opt else {
            return Ok(false);
        };
        {
            let global_config_path = self.launch.config.medal_home.join("config.toml");
            let mut store = ConfigStore {
                global_config_path: &global_config_path,
                global_cfg: &mut self.launch.options.global_cfg,
                project_cfg: &mut self.launch.options.project_cfg,
                startup_issues: &self.issues,
            };
            store.store_saved(&self.launch.config, saved);
        }
        self.launch.options.catalog = Some(default_reload_catalog(&self.launch.config));
        self.sync_custom_models_into_catalog();
        if self.launch.config.model_id == model_id {
            let _ = medal_app::session::ConfigurationHost::reload_config(self, None).await?;
        }
        Ok(true)
    }

    /// Persist default top-level settings (`provider`, `model`, `effort`, `policy_mode`, `cache_ttl`).
    pub async fn save_default_settings(
        &mut self,
        patch: DefaultSettingsPatch,
    ) -> Result<String, CliError> {
        if self.launch.config.ephemeral {
            return Err(CliError::Config(
                "cannot persist default settings in --ephemeral mode".into(),
            ));
        }

        if let Some(ref raw) = patch.effort {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let _ = parse_thinking_spec(trimmed)?;
            }
        }
        if let Some(ref raw) = patch.policy_mode {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                let _ = parse_policy_mode(trimmed)?;
            }
        }

        let global_config_path = self.launch.config.medal_home.join("config.toml");
        let cfg_snap = self.launch.config.clone();
        let issues = self.issues.clone();
        let reload_cache_ttl = patch.cache_ttl.is_some();
        let gcp_for_save = global_config_path.clone();
        let (saved_opt, edit_count) = tokio::task::spawn_blocking(move || {
            let mut g = None;
            let mut p = None;
            let store = ConfigStore {
                global_config_path: &gcp_for_save,
                global_cfg: &mut g,
                project_cfg: &mut p,
                startup_issues: &issues,
            };
            let (mut file_cfg, edit) = store.writable_edit(&cfg_snap)?;
            let mut edits: Vec<(&str, Option<&str>)> = Vec::new();

            if let Some(ref raw) = patch.provider {
                let norm = normalize_provider_id(raw);
                file_cfg.provider = (!norm.is_empty()).then_some(norm);
                edits.push(("provider", None));
            }
            if let Some(ref raw) = patch.model {
                let trimmed = raw.trim();
                file_cfg.model = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                edits.push(("model", None));
            }
            if let Some(ref raw) = patch.effort {
                let trimmed = raw.trim();
                file_cfg.effort = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                edits.push(("effort", None));
            }
            if let Some(ref raw) = patch.policy_mode {
                let trimmed = raw.trim();
                file_cfg.policy_mode = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                edits.push(("policy_mode", None));
            }
            if let Some(ttl) = patch.cache_ttl {
                file_cfg.cache_ttl = Some(ttl);
                edits.push(("cache_ttl", None));
            }

            if edits.is_empty() {
                return Ok::<_, CliError>((None, 0));
            }
            let saved = edit.save_fields(&edits, &file_cfg)?;
            Ok((Some(saved), edits.len()))
        })
        .await
        .map_err(|err| CliError::Config(format!("config save task failed: {err}")))??;

        let Some(saved) = saved_opt else {
            return Ok("No default settings changed.".to_owned());
        };
        {
            let mut store = ConfigStore {
                global_config_path: &global_config_path,
                global_cfg: &mut self.launch.options.global_cfg,
                project_cfg: &mut self.launch.options.project_cfg,
                startup_issues: &self.issues,
            };
            store.store_saved(&self.launch.config, saved);
        }

        if reload_cache_ttl {
            let _ = medal_app::session::ConfigurationHost::reload_config(self, None).await?;
        }
        Ok(format!(
            "Saved {edit_count} default setting(s) to {}",
            self.launch
                .config
                .explicit_config_path
                .as_deref()
                .unwrap_or(&global_config_path)
                .display()
        ))
    }

    /// Fetch the latest `models.dev` catalog, persist it to cache, and merge onto built-ins.
    pub async fn sync_models_dev(&mut self) -> Result<usize, CliError> {
        let cache_path = self.launch.config.cache_path.clone();
        let overlay = fetch_and_cache_catalog(&cache_path).await?;
        Ok(self.apply_models_dev_overlay(overlay))
    }

    /// Merge a fetched `models.dev` catalog overlay onto built-ins and custom models.
    pub fn apply_models_dev_overlay(&mut self, overlay: ModelCatalog) -> usize {
        let mut merged = ModelCatalog::builtin();
        merged.merge_overlay(overlay);
        self.launch.options.catalog = Some(merged);
        self.sync_custom_models_into_catalog();
        self.launch
            .options
            .catalog
            .as_ref()
            .map_or(0, ModelCatalog::len)
    }

    /// Persist runtime guardrails, discovery toggles, `[resume]`, and `[sandbox_policy]` defaults
    /// and hot-reload disk configuration.
    #[allow(clippy::too_many_lines)]
    pub async fn save_runtime_preferences(
        &mut self,
        patch: RuntimePreferencesPatch,
    ) -> Result<String, CliError> {
        if self.launch.config.ephemeral {
            return Err(CliError::Config(
                "cannot persist runtime preferences in --ephemeral mode".into(),
            ));
        }

        if let Some(ref sp) = patch.sandbox_policy {
            validate_sandbox_policy_paths(&self.launch.config, sp)?;
        }

        let global_config_path = self.launch.config.medal_home.join("config.toml");
        let prev_global = self.launch.options.global_cfg.clone();
        let prev_project = self.launch.options.project_cfg.clone();
        let load_project_memory_override = patch.load_project_memory;
        let cfg_snap = self.launch.config.clone();
        let issues = self.issues.clone();
        let gcp_for_save = global_config_path.clone();

        let (saved_opt, edit_count, rollback_opt) = tokio::task::spawn_blocking(move || {
            let mut g = None;
            let mut p = None;
            let store = ConfigStore {
                global_config_path: &gcp_for_save,
                global_cfg: &mut g,
                project_cfg: &mut p,
                startup_issues: &issues,
            };
            let (mut file_cfg, edit) = store.writable_edit(&cfg_snap)?;
            let mut edits: Vec<(&str, Option<&str>)> = Vec::new();

            if let Some(v) = patch.load_skills {
                file_cfg.load_skills = Some(v);
                edits.push(("load_skills", None));
            }
            if let Some(v) = patch.load_project_memory {
                file_cfg.load_project_memory = Some(v);
                edits.push(("load_project_memory", None));
            }
            if let Some(v) = patch.strict_read_before_edit {
                file_cfg.strict_read_before_edit = Some(v);
                edits.push(("strict_read_before_edit", None));
            }
            if let Some(v) = patch.synthesize_on_max_steps {
                file_cfg.synthesize_on_max_steps = Some(v);
                edits.push(("synthesize_on_max_steps", None));
            }
            if let Some(v) = patch.max_tokens {
                file_cfg.max_tokens = v;
                edits.push(("max_tokens", None));
            }
            if let Some(v) = patch.max_turn_steps {
                file_cfg.max_turn_steps = v.filter(|&n| n > 0);
                edits.push(("max_turn_steps", None));
            }
            if let Some(v) = patch.max_subagent_steps {
                file_cfg.max_subagent_steps = v.filter(|&n| n > 0);
                edits.push(("max_subagent_steps", None));
            }
            if let Some(v) = patch.max_provider_retries {
                file_cfg.max_provider_retries = Some(v);
                edits.push(("max_provider_retries", None));
            }
            if let Some(v) = patch.subagent_timeout_secs {
                file_cfg.subagent_timeout_secs = v;
                edits.push(("subagent_timeout_secs", None));
            }
            if let Some(v) = patch.resume {
                file_cfg.resume = Some(v);
                edits.push(("resume", None));
            }
            if let Some(v) = patch.sandbox_policy {
                file_cfg.sandbox_policy = Some(v);
                edits.push(("sandbox_policy", None));
            }

            if edits.is_empty() {
                return Ok::<_, CliError>((None, 0, None));
            }
            let (saved, rollback) = edit.save_fields_with_rollback(&edits, &file_cfg)?;
            Ok((Some(saved), edits.len(), Some(rollback)))
        })
        .await
        .map_err(|err| CliError::Config(format!("config save task failed: {err}")))??;

        let Some(saved) = saved_opt else {
            return Ok("No runtime preferences changed.".to_owned());
        };
        {
            let mut store = ConfigStore {
                global_config_path: &global_config_path,
                global_cfg: &mut self.launch.options.global_cfg,
                project_cfg: &mut self.launch.options.project_cfg,
                startup_issues: &self.issues,
            };
            store.store_saved(&self.launch.config, saved);
        }

        let prev_load_memory = self.launch.config.load_project_memory;
        if let Some(enabled) = load_project_memory_override {
            self.launch.config.load_project_memory = enabled;
        }
        if let Err(err) = medal_app::session::ConfigurationHost::reload_config(self, None).await {
            self.launch.config.load_project_memory = prev_load_memory;
            self.launch.options.global_cfg = prev_global;
            self.launch.options.project_cfg = prev_project;
            if let Some(rollback) = rollback_opt {
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(rb_err) = rollback() {
                        tracing::warn!(
                            error = %rb_err,
                            "failed to roll back config file after reload error"
                        );
                    }
                })
                .await;
            }
            return Err(err);
        }
        Ok(format!(
            "Saved {edit_count} runtime preference(s) and reloaded configuration."
        ))
    }

    fn sync_custom_models_into_catalog(&mut self) {
        let catalog = self
            .launch
            .options
            .catalog
            .get_or_insert_with(ModelCatalog::builtin);
        let project_models = (self.launch.config.explicit_config_path.is_some()
            || self.launch.config.trust_project_config)
            .then_some(self.launch.options.project_cfg.as_ref())
            .flatten();
        for cfg in [self.launch.options.global_cfg.as_ref(), project_models]
            .into_iter()
            .flatten()
        {
            for (model_id, custom) in &cfg.models {
                let mut entry = build_effective_catalog_entry(
                    catalog,
                    custom.provider.as_deref(),
                    model_id,
                    Some(custom),
                );
                if custom.base_url.is_some() {
                    entry.base_url.clone_from(&custom.base_url);
                }
                catalog.insert(entry);
            }
        }
    }

    async fn open(
        launch: Launch,
        resume: Option<SessionId>,
        current: Option<&Self>,
    ) -> Result<Self, CliError> {
        let custom_provider = launch.provider.is_some();
        let fallback = if launch.allow_unconfigured {
            crate::resume::Fallback::Interactive {
                provider_ready: current.is_some_and(|host| host.provider_ready),
            }
        } else {
            crate::resume::Fallback::Strict
        };
        let sandbox = crate::resume::sandbox_baseline(
            &launch.config,
            launch.options.global_cfg.as_ref(),
            launch.options.project_cfg.as_ref(),
        );
        let ready = Box::pin(crate::lifecycle::open(
            launch,
            current.map(|host| (&host.wired, &host.launch.config)),
            resume.map(|id| (id, None)),
            sandbox,
            fallback,
        ))
        .await?;
        let yolo_confirmed = ready.launch.config.policy_mode == medal_protocol::PolicyMode::Yolo;
        let baseline_thinking = ready.launch.config.thinking.clone();
        Ok(Self {
            wired: ready.wired,
            launch: ready.launch,
            sandbox_before_yolo: ready.sandbox_before_yolo,
            yolo_confirmed,
            custom_provider,
            provider_ready: ready.provider_ready,
            baseline_thinking,
            warnings: ready.warnings,
            issues: Vec::new(),
        })
    }
}

#[async_trait::async_trait]
impl SessionHost for NativeHost {
    type Launch = Launch;
    type Error = CliError;
    async fn start(launch: Launch, resume: Option<SessionId>) -> Result<Self, CliError> {
        Self::open(launch, resume, None).await
    }
    async fn reload(&self, launch: Launch) -> Result<Self, CliError> {
        Self::open(launch, Some(self.wired.session_id), Some(self)).await
    }
    fn handle(&self) -> &SessionHandle {
        &self.wired.handle
    }
    fn events(&mut self) -> &mut tokio::sync::mpsc::Receiver<AgentEvent> {
        &mut self.wired.events
    }
    async fn inspect(&self, from: usize, op: Operation) -> Result<Report, CliError> {
        let mode = self.handle().policy_mode().await?;
        crate::workspace::inspect(
            &self.launch.config,
            mode,
            self.handle(),
            &self.wired.file_tracker(),
            from,
            op,
        )
        .await
    }
    async fn set_policy_mode(
        &mut self,
        mode: medal_protocol::PolicyMode,
    ) -> Result<AgentEvent, CliError> {
        let revision = self
            .wired
            .sync_live_settings(&mut self.launch.config)
            .await?;
        let prev_mode = self.launch.config.policy_mode;
        if let PolicyChange::Reconfigure {
            sandbox_enabled,
            sandbox_before_yolo,
        } = plan_policy_change(
            &self.launch.config,
            prev_mode,
            mode,
            self.sandbox_before_yolo,
        )? {
            let mut next = self.launch.config.clone();
            next.policy_mode = mode;
            next.sandbox_enabled = sandbox_enabled;
            let update = RuntimeChange::new(next, ChangeKind::SelectModel, ProviderUpdate::Keep)
                .at_revision(revision);
            let events = Box::pin(update.apply(
                &mut self.wired,
                &mut self.launch.config,
                &self.launch.options,
            ))
            .await?
            .events;
            self.sandbox_before_yolo = sandbox_before_yolo;
            if mode == medal_protocol::PolicyMode::Yolo {
                self.yolo_confirmed = true;
            }
            let event = events
                .into_iter()
                .find(|e| matches!(e, AgentEvent::PolicyModeChanged { .. }))
                .unwrap_or(AgentEvent::PolicyModeChanged {
                    previous: prev_mode,
                    current: mode,
                });
            return Ok(event);
        }
        let event = self
            .handle()
            .apply_setting_checked(
                medal_core::LiveSetting::PolicyMode(mode),
                None,
                Some(revision),
            )
            .await?
            .value;
        self.launch.config.policy_mode = mode;
        if mode == medal_protocol::PolicyMode::Yolo {
            self.yolo_confirmed = true;
        }
        Ok(event)
    }
    async fn set_thinking(
        &mut self,
        thinking: medal_protocol::ThinkingConfig,
    ) -> Result<AgentEvent, medal_app::error::AppError> {
        let revision = self
            .wired
            .sync_live_settings(&mut self.launch.config)
            .await?;
        Ok(medal_app::settings::apply_thinking_checked(
            &self.wired.handle,
            thinking,
            &mut self.launch.config.thinking,
            None,
            Some(revision),
        )
        .await?)
    }
    async fn select_model(&mut self, model: &str) -> Result<Vec<AgentEvent>, CliError> {
        let revision = self
            .wired
            .sync_live_settings(&mut self.launch.config)
            .await?;
        let opts = &mut self.launch.options;
        let cfg = &mut self.launch.config;
        let next = resolve_model(
            cfg,
            opts.global_cfg.as_ref(),
            opts.project_cfg.as_ref(),
            opts.catalog.get_or_insert_with(ModelCatalog::builtin),
            opts.auth_store.get_or_insert_with(AuthStore::default),
            None,
            model,
        )
        .await?;
        let update = RuntimeChange::new(
            next,
            ChangeKind::SelectModel,
            ProviderUpdate::RequireConfigured,
        )
        .at_revision(revision);
        let events = Box::pin(update.apply(&mut self.wired, cfg, opts))
            .await?
            .events;
        self.custom_provider = false;
        self.provider_ready = true;
        Ok(events)
    }
    fn configuration(
        &mut self,
    ) -> Option<&mut dyn medal_app::session::ConfigurationHost<Error = CliError>> {
        Some(self)
    }
    fn credentials(
        &mut self,
    ) -> Option<&mut dyn medal_app::session::CredentialHost<Error = CliError>> {
        Some(self)
    }
    async fn after_rewind(&mut self) -> Result<(), CliError> {
        let result = crate::branch::sync(
            &mut self.wired,
            &mut self.launch.config,
            self.sandbox_before_yolo,
            crate::branch::Host::Native(&mut self.launch.options),
        )
        .await?;
        self.sandbox_before_yolo = result.sandbox_before_yolo;
        if self.launch.config.policy_mode == medal_protocol::PolicyMode::Yolo {
            self.yolo_confirmed = true;
        }
        for warn in result.warnings {
            if !self.warnings.contains(&warn) {
                self.warnings.push(warn);
            }
        }
        Ok(())
    }
    async fn close(&self) {
        self.wired.shutdown().await;
    }
}

#[async_trait::async_trait]
impl medal_app::session::ConfigurationHost for NativeHost {
    type Error = CliError;
    async fn reload_config(
        &mut self,
        trust_project: Option<bool>,
    ) -> Result<ReloadReport, CliError> {
        let live = self.handle().runtime_state();
        let global_config_path = self.launch.config.medal_home.join("config.toml");
        let auth_path = default_auth_path(&self.launch.config.medal_home);
        let catalog_base = self
            .launch
            .options
            .catalog
            .clone()
            .unwrap_or_else(ModelCatalog::builtin);
        let provider_policy = if self.custom_provider {
            ReloadProviderPolicy::KeepInjected
        } else if self.launch.allow_unconfigured {
            ReloadProviderPolicy::AllowPlaceholder
        } else {
            ReloadProviderPolicy::RequireConfigured
        };
        let request = ReloadRequest {
            global_config_path: &global_config_path,
            auth_path: &auth_path,
            trust_project,
            live_policy_mode: live.policy_mode,
            live_thinking: &live.thinking,
            yolo_confirmed: self.yolo_confirmed,
            baseline_thinking: &self.baseline_thinking,
            pending_memory_reload: None,
            provider_policy,
        };
        let reloaded = Box::pin(reload_from_disk(
            &mut self.wired,
            &mut self.launch.config,
            &catalog_base,
            request,
            |next, _| default_reload_catalog(next),
        ))
        .await?;
        if let Some(ready) = reloaded.provider_ready {
            self.custom_provider = false;
            self.provider_ready = ready;
        }
        self.launch.options.global_cfg = reloaded.global_cfg;
        self.launch.options.project_cfg = reloaded.project_cfg;
        self.launch.options.auth_store = Some(reloaded.auth_store);
        self.launch.options.catalog = Some(reloaded.catalog);
        self.sync_custom_models_into_catalog();
        self.baseline_thinking = reloaded.baseline_thinking;
        self.warnings.clone_from(&reloaded.report.warnings);
        self.issues.clone_from(&reloaded.report.issues);
        Ok(reloaded.report)
    }
    async fn refresh_context(&mut self) -> Result<ContextRefreshReport, CliError> {
        let mode = self.handle().policy_mode().await?;
        let next = prepare_context_refresh(
            &self.launch.config,
            mode,
            self.launch.config.load_project_memory,
        );
        Box::pin(apply_context_refresh(
            &mut self.wired,
            &mut self.launch.config,
            next,
            &self.launch.options,
        ))
        .await
    }
    async fn add_permission_rule(&mut self, rule: PolicyRule) -> Result<String, CliError> {
        let mode = self.handle().policy_mode().await?;
        let global_config_path = self.launch.config.medal_home.join("config.toml");
        let opts = self.launch.options.clone();
        let mut store = ConfigStore {
            global_config_path: &global_config_path,
            global_cfg: &mut self.launch.options.global_cfg,
            project_cfg: &mut self.launch.options.project_cfg,
            startup_issues: &self.issues,
        };
        Box::pin(add_permission_rule(
            &mut self.wired,
            &mut self.launch.config,
            mode,
            rule,
            &mut store,
            &opts,
        ))
        .await
    }
    async fn remove_permission_rule(&mut self, selector: &str) -> Result<String, CliError> {
        let mode = self.handle().policy_mode().await?;
        let global_config_path = self.launch.config.medal_home.join("config.toml");
        let opts = self.launch.options.clone();
        let mut store = ConfigStore {
            global_config_path: &global_config_path,
            global_cfg: &mut self.launch.options.global_cfg,
            project_cfg: &mut self.launch.options.project_cfg,
            startup_issues: &self.issues,
        };
        Box::pin(remove_permission_rule(
            &mut self.wired,
            &mut self.launch.config,
            mode,
            selector,
            &mut store,
            &opts,
        ))
        .await
    }
    async fn update_sandbox_policy(
        &mut self,
        update: SandboxPolicyUpdate,
    ) -> Result<String, CliError> {
        let mode = self.handle().policy_mode().await?;
        Box::pin(apply_sandbox_policy_update(
            &mut self.wired,
            &mut self.launch.config,
            mode,
            update,
            self.launch.options.global_cfg.as_ref(),
            self.launch.options.project_cfg.as_ref(),
            &self.launch.options,
        ))
        .await
    }
}

#[async_trait::async_trait]
impl medal_app::session::CredentialHost for NativeHost {
    type Error = CliError;
    async fn save_provider_auth(&mut self, update: ProviderAuthUpdate) -> Result<String, CliError> {
        let mode = self.handle().policy_mode().await?;
        let global_config_path = self.launch.config.medal_home.join("config.toml");
        let auth_path = default_auth_path(&self.launch.config.medal_home);
        let auth_store = self
            .launch
            .options
            .auth_store
            .get_or_insert_with(AuthStore::default);
        let catalog = self
            .launch
            .options
            .catalog
            .get_or_insert_with(ModelCatalog::builtin);
        let mut ctx = AuthContext {
            wired: &mut self.wired,
            cfg: &mut self.launch.config,
            policy_mode: mode,
            provider_ready: self.provider_ready,
            auth_path: &auth_path,
            auth_store,
            catalog,
            store: ConfigStore {
                global_config_path: &global_config_path,
                global_cfg: &mut self.launch.options.global_cfg,
                project_cfg: &mut self.launch.options.project_cfg,
                startup_issues: &self.issues,
            },
            provider_policy: if self.launch.allow_unconfigured && !self.custom_provider {
                AuthProviderPolicy::AllowPlaceholder
            } else {
                AuthProviderPolicy::Native {
                    custom_provider: self.custom_provider,
                }
            },
        };
        let change = Box::pin(save_provider_auth(&mut ctx, update, |_, _, _| {})).await?;
        self.issues
            .retain(|i| !matches!(i, StartupIssue::InvalidAuthFile { .. }));
        if let Some(ready) = change.provider_ready {
            self.custom_provider = false;
            self.provider_ready = ready;
        }
        Ok(change.message)
    }
    async fn remove_provider_auth(&mut self, provider_id: &str) -> Result<bool, CliError> {
        let mode = self.handle().policy_mode().await?;
        let global_config_path = self.launch.config.medal_home.join("config.toml");
        let auth_path = default_auth_path(&self.launch.config.medal_home);
        let auth_store = self
            .launch
            .options
            .auth_store
            .get_or_insert_with(AuthStore::default);
        let catalog = self
            .launch
            .options
            .catalog
            .get_or_insert_with(ModelCatalog::builtin);
        let mut ctx = AuthContext {
            wired: &mut self.wired,
            cfg: &mut self.launch.config,
            policy_mode: mode,
            provider_ready: self.provider_ready,
            auth_path: &auth_path,
            auth_store,
            catalog,
            store: ConfigStore {
                global_config_path: &global_config_path,
                global_cfg: &mut self.launch.options.global_cfg,
                project_cfg: &mut self.launch.options.project_cfg,
                startup_issues: &self.issues,
            },
            provider_policy: AuthProviderPolicy::Native {
                custom_provider: self.custom_provider,
            },
        };
        let Some(change) = Box::pin(remove_provider_auth(&mut ctx, provider_id, |_, _| {})).await?
        else {
            return Ok(false);
        };
        if let Some(ready) = change.provider_ready {
            self.custom_provider = false;
            self.provider_ready = ready;
        }
        Ok(true)
    }
}

fn validate_sandbox_policy_paths(
    cfg: &ResolvedConfig,
    policy: &SandboxPolicyConfig,
) -> Result<(), CliError> {
    for raw in &policy.extra_writable_paths {
        let normalized = medal_sandbox::normalize_extra_writable_path(raw, &cfg.workspace_root)
            .ok_or_else(|| {
                CliError::Config(format!(
                    "refusing unsafe writable path '{}' (must not be '/', $HOME, or an ancestor of $HOME)",
                    raw.display()
                ))
            })?;
        if crate::reviewer::exposes_active_reviewer(cfg, &normalized) {
            return Err(CliError::Config(format!(
                "refusing to allow sandbox writes to '{}' while active approver '{}' resides under it",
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
    }
    for raw in &policy.allow_read_paths {
        if medal_sandbox::expand_allow_read_paths(raw, &cfg.workspace_root).is_empty() {
            return Err(CliError::Config(format!(
                "refusing unsafe allow-read path '{}' (must not be '/', $HOME, or an ancestor of $HOME)",
                raw.display()
            )));
        }
    }
    for raw in &policy.allow_unix_sockets {
        if medal_sandbox::expand_host_socket_paths(raw, &cfg.workspace_root).is_empty() {
            return Err(CliError::Config(format!(
                "refusing unsafe Unix socket path '{}' (must not be '/', $HOME, or an ancestor of $HOME)",
                raw.display()
            )));
        }
    }
    Ok(())
}
