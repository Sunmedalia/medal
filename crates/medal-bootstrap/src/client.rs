//! In-process client with the same production adapters as the terminal.
pub use crate::wiring::commit_runtime;
use crate::{
    accounts::{
        AuthContext, AuthProviderPolicy, ProviderAuthUpdate, remove_provider_auth,
        save_provider_auth,
    },
    auth::{AuthStore, default_auth_path, normalize_provider_id},
    config::{FileConfig, ResolvedConfig, resolve_live_target, resolve_model_override_with_auth},
    error::CliError,
    reload::{
        ContextRefreshReport, ReloadProviderPolicy, ReloadReport, ReloadRequest, StartupIssue,
        apply_context_refresh, default_reload_catalog, prepare_context_refresh, reload_from_disk,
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
use medal_core::{ModelProvider, PolicyRule, SessionHandle};
use medal_protocol::{AgentEvent, SessionId};
use medal_provider::{ModelCatalog, WireProtocol, gateway::discover_gateway_model};
use std::path::Path;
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
        self.warnings.extend(result.warnings);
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
