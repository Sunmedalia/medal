//! In-process client with the same production adapters as the terminal.
use crate::{
    auth::{AuthStore, normalize_provider_id},
    config::{FileConfig, ResolvedConfig, resolve_live_target, resolve_model_override_with_auth},
    error::CliError,
    wiring::{
        SessionWiringOptions, WiredSession, build_policy_engine, build_provider,
        build_runtime_config, build_sandbox_with_spill, skill_records_from_skills,
        spawn_session_switch, spawn_wired_session_with_options,
    },
};
use medal_app::{
    AppSession, ChangeKind, RuntimeServices, SessionHost,
    workspace::{Operation, Report},
};
use medal_core::{ModelProvider, SessionHandle};
use medal_protocol::{AgentEvent, SessionId};
use medal_provider::{ModelCatalog, WireProtocol, gateway::discover_gateway_model};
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

pub async fn commit_runtime(
    wired: &mut WiredSession,
    prev_cfg: &ResolvedConfig,
    next_cfg: &ResolvedConfig,
    kind: ChangeKind,
    provider: Arc<dyn ModelProvider>,
    opts: &SessionWiringOptions,
) -> Result<Vec<AgentEvent>, CliError> {
    let spill_path = wired.spill_dir_path();
    let next_external_skill_roots = next_cfg.external_skill_roots();
    let next_skill_records = if next_cfg.load_skills {
        skill_records_from_skills(&next_cfg.skills)
    } else {
        Vec::new()
    };
    let next_load_skill_registered = next_cfg.load_skills
        && next_skill_records
            .iter()
            .any(|r| !r.disable_model_invocation);

    let prev_skill_records = wired.skill_store().list();
    wired.skill_store().set(next_skill_records);

    let commit_res: Result<Vec<AgentEvent>, CliError> = async {
        let should_update_reviewer = next_cfg.approval != prev_cfg.approval
            || (next_cfg.approval.provider != "human"
                && (kind == ChangeKind::Reload
                    || next_cfg.sandbox_prefs != prev_cfg.sandbox_prefs
                    || next_cfg.read_only != prev_cfg.read_only
                    || next_cfg.sandbox_enabled != prev_cfg.sandbox_enabled));
        let reviewer = if should_update_reviewer {
            Some(crate::reviewer::build(
                next_cfg,
                opts.catalog.as_ref(),
                &next_cfg.approval.provider,
            )?)
        } else {
            None
        };
        let sandbox = build_sandbox_with_spill(next_cfg, spill_path)?;
        let policy = build_policy_engine(next_cfg);
        let (registry, compactor) = wired
            .rebuild_registry_and_compactor(next_cfg, &provider, &sandbox, &policy, opts)
            .await?;

        let runtime = build_runtime_config(next_cfg, spill_path, wired.is_interactive());
        let services = RuntimeServices {
            provider: Arc::clone(&provider),
            compactor,
            registry,
            sandbox,
            policy,
            reviewer,
        };
        Ok(services.apply(&wired.handle, &runtime, kind).await?)
    }
    .await;

    let events = match commit_res {
        Ok(events) => events,
        Err(err) => {
            // 运行时拒绝或重建失败时回滚共享 SkillStore，确保其始终与 live 沙箱/工具注册表一致。
            wired.skill_store().set(prev_skill_records);
            return Err(err);
        }
    };

    // Actor 拒绝变更时，当前工具和前端继续使用原配置。
    wired.set_provider(provider);
    wired.record_skill_runtime_state(next_external_skill_roots, next_load_skill_registered);
    wired
        .file_tracker()
        .set_require_read_before_edit(next_cfg.strict_read_before_edit);

    Ok(events)
}

pub type Client = AppSession<NativeHost>;

/// Production launch bundle. The optional provider is for custom transports and offline tests.
pub struct Launch {
    pub config: ResolvedConfig,
    pub options: SessionWiringOptions,
    pub provider: Option<Arc<dyn ModelProvider>>,
}
impl Launch {
    pub fn new(config: ResolvedConfig) -> Self {
        Self {
            config,
            options: SessionWiringOptions::default(),
            provider: None,
        }
    }
}
impl std::fmt::Debug for Launch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Launch")
            .field("model", &self.config.model_id)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct NativeHost {
    wired: WiredSession,
    launch: Launch,
    sandbox_before_yolo: Option<bool>,
    pub warnings: Vec<String>,
}
impl NativeHost {
    async fn open(
        mut launch: Launch,
        resume: Option<SessionId>,
        current: Option<&Self>,
    ) -> Result<Self, CliError> {
        let mut warnings = Vec::new();
        let opts = &mut launch.options;
        let cfg = &mut launch.config;
        if cfg.ephemeral && resume.is_some() {
            return Err(CliError::Config(
                "ephemeral clients cannot resume a disk session".into(),
            ));
        }
        let prepared = if let Some(id) = resume {
            let prepared = medal_app::resume::PreparedSwitch::prepare(
                &medal_store::JsonlSessionStore::new(&cfg.session_dir),
                current.map(|host| host.wired.session_id),
                id,
                None,
                &cfg.resume,
                crate::resume::launch_overrides(cfg),
            )
            .await?;
            let (resolved, notices) = crate::resume::resolve_settings(
                cfg,
                cfg.cli_base_url.as_deref(),
                opts.global_cfg.as_ref(),
                opts.project_cfg.as_ref(),
                opts.catalog.get_or_insert_with(ModelCatalog::builtin),
                opts.auth_store.get_or_insert_with(AuthStore::default),
                prepared.state(),
                prepared.settings(),
                false,
                |key| std::env::var(key).ok(),
            )
            .await?;
            warnings = notices;
            *cfg = resolved;
            Some(prepared)
        } else {
            None
        };
        let provider = match launch.provider.take() {
            Some(provider) => provider,
            None => build_provider(cfg)?,
        };
        let wired = if let Some(prepared) = prepared {
            spawn_session_switch(
                cfg,
                provider,
                current.map(|host| &host.wired),
                prepared,
                opts,
            )
            .await?
        } else {
            spawn_wired_session_with_options(cfg, provider, None, None, opts).await?
        };
        Ok(Self {
            wired,
            launch,
            sandbox_before_yolo: None,
            warnings,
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
        let old = &self.launch.config;
        let new = &launch.config;
        if old.ephemeral
            || old.session_dir != new.session_dir
            || old.workspace_root != new.workspace_root
        {
            return Err(CliError::Config(
                "reload requires the same persistent session directory and workspace".into(),
            ));
        }
        if (old.read_only && !new.read_only)
            || (old.security.sandbox == Some(true) && new.security.sandbox != Some(true))
        {
            return Err(CliError::Config(
                "reload cannot relax launch restrictions".into(),
            ));
        }
        Self::open(launch, Some(self.wired.session_id), Some(self)).await
    }
    fn handle(&self) -> &SessionHandle {
        &self.wired.handle
    }
    fn events(&mut self) -> &mut tokio::sync::mpsc::Receiver<AgentEvent> {
        &mut self.wired.events
    }
    async fn inspect(&self, from: usize, op: Operation) -> Result<Report, CliError> {
        let mode = self.handle().tool_policy().await?.policy_mode;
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
        use medal_protocol::PolicyMode;
        let prev_mode = self.handle().tool_policy().await?.policy_mode;
        if self.launch.config.read_only && mode != PolicyMode::Plan {
            return Err(CliError::Config(
                "cannot change mode under --sandbox read-only".into(),
            ));
        }
        if mode == PolicyMode::Yolo {
            if self.launch.config.security.sandbox == Some(true) {
                return Err(CliError::Config(
                    "cannot enable YOLO mode because OS sandbox is locked by launch options".into(),
                ));
            }
            if self.launch.config.approval.provider != "human" {
                return Err(CliError::Config(
                    "switch to human approver before enabling YOLO mode".into(),
                ));
            }
            if prev_mode != PolicyMode::Yolo || self.launch.config.sandbox_enabled {
                let prev_sandbox = self.launch.config.sandbox_enabled;
                let mut next = self.launch.config.clone();
                next.policy_mode = PolicyMode::Yolo;
                next.sandbox_enabled = false;
                let provider = self.wired.provider();
                let events = commit_runtime(
                    &mut self.wired,
                    &self.launch.config,
                    &next,
                    ChangeKind::SelectModel,
                    provider,
                    &self.launch.options,
                )
                .await?;
                if prev_mode != PolicyMode::Yolo {
                    self.sandbox_before_yolo = Some(prev_sandbox);
                }
                self.launch.config = next;
                let event = events
                    .into_iter()
                    .find(|e| matches!(e, AgentEvent::PolicyModeChanged { .. }))
                    .unwrap_or(AgentEvent::PolicyModeChanged {
                        previous: prev_mode,
                        current: mode,
                    });
                return Ok(event);
            }
        } else if prev_mode == PolicyMode::Yolo {
            let restored_sandbox = self
                .sandbox_before_yolo
                .unwrap_or_else(|| self.launch.config.security.sandbox != Some(false));
            let mut next = self.launch.config.clone();
            next.policy_mode = mode;
            next.sandbox_enabled = restored_sandbox;
            let provider = self.wired.provider();
            let events = commit_runtime(
                &mut self.wired,
                &self.launch.config,
                &next,
                ChangeKind::SelectModel,
                provider,
                &self.launch.options,
            )
            .await?;
            self.sandbox_before_yolo = None;
            self.launch.config = next;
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
            .apply_setting(medal_core::LiveSetting::PolicyMode(mode))
            .await?;
        self.launch.config.policy_mode = mode;
        Ok(event)
    }
    async fn select_model(&mut self, model: &str) -> Result<Vec<AgentEvent>, CliError> {
        let status = self.handle().status().await?;
        let opts = &mut self.launch.options;
        let cfg = &mut self.launch.config;
        cfg.policy_mode = status.policy_mode;
        cfg.thinking = status.thinking;
        let mut next = resolve_model(
            cfg,
            opts.global_cfg.as_ref(),
            opts.project_cfg.as_ref(),
            opts.catalog.get_or_insert_with(ModelCatalog::builtin),
            opts.auth_store.get_or_insert_with(AuthStore::default),
            None,
            model,
        )
        .await?;
        next.explicit_cli_model = false;
        next.explicit_cli_provider = false;
        let provider = build_provider(&next)?;
        let events = commit_runtime(
            &mut self.wired,
            cfg,
            &next,
            ChangeKind::SelectModel,
            provider,
            opts,
        )
        .await?;
        *cfg = next;
        Ok(events)
    }
    async fn after_rewind(&mut self) -> Result<(), CliError> {
        self.wired.clear_file_tracker();
        if let Err(err) = self.sync_branch().await {
            // HEAD has already moved. Never send a subsequent turn to a stale provider.
            self.close().await;
            return Err(CliError::Config(format!(
                "chat rewound but adapter refresh failed; resume this session: {err}"
            )));
        }
        Ok(())
    }
    async fn close(&self) {
        self.wired.shutdown().await;
    }
}

impl NativeHost {
    async fn sync_branch(&mut self) -> Result<(), CliError> {
        let status = self.handle().status().await?;
        self.wired.head_entry_id = status.head_entry_id;
        self.wired.todo_store().set(status.todos);
        let opts = &mut self.launch.options;
        let cfg = &mut self.launch.config;
        let model_changed = status.model != cfg.model_id
            || status.provider.as_deref().is_some_and(|p| {
                normalize_provider_id(p) != normalize_provider_id(&cfg.catalog_entry.provider_id)
            });
        let mut next = if model_changed {
            resolve_model(
                cfg,
                opts.global_cfg.as_ref(),
                opts.project_cfg.as_ref(),
                opts.catalog.get_or_insert_with(ModelCatalog::builtin),
                opts.auth_store.get_or_insert_with(AuthStore::default),
                status.provider.as_deref(),
                &status.model,
            )
            .await?
        } else {
            cfg.clone()
        };
        next.policy_mode = status.policy_mode;
        next.thinking = status.thinking;
        if next.policy_mode == medal_protocol::PolicyMode::Yolo
            && (next.read_only || next.security.sandbox == Some(true))
        {
            next.policy_mode = if next.read_only {
                medal_protocol::PolicyMode::Plan
            } else {
                medal_protocol::PolicyMode::Standard
            };
        }
        let prev_mode = cfg.policy_mode;
        let prev_sandbox = cfg.sandbox_enabled;
        if next.policy_mode == medal_protocol::PolicyMode::Yolo && !next.read_only {
            next.sandbox_enabled = false;
        } else if prev_mode == medal_protocol::PolicyMode::Yolo {
            next.sandbox_enabled = self
                .sandbox_before_yolo
                .unwrap_or_else(|| cfg.security.sandbox != Some(false));
        }
        if model_changed || next.sandbox_enabled != cfg.sandbox_enabled {
            let provider = if model_changed {
                build_provider(&next)?
            } else {
                self.wired.provider()
            };
            commit_runtime(
                &mut self.wired,
                cfg,
                &next,
                ChangeKind::RestoreBranch,
                provider,
                opts,
            )
            .await?;
        }
        if next.policy_mode == medal_protocol::PolicyMode::Yolo {
            if prev_mode != medal_protocol::PolicyMode::Yolo {
                self.sandbox_before_yolo = Some(prev_sandbox);
            }
        } else if prev_mode == medal_protocol::PolicyMode::Yolo {
            self.sandbox_before_yolo = None;
        }
        *cfg = next;
        Ok(())
    }
}
