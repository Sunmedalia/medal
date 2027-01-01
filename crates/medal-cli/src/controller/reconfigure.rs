//! 解析模型选择、装配适配器并在运行时确认后发布配置。
use super::{SessionController, build_provider_for_interactive_with_shared};
use crate::auth::normalize_provider_id;
use crate::config::{ResolvedConfig, resolve_live_target, resolve_model_override_with_auth};
use crate::error::CliError;
use crate::render::CommandSink;
use crate::wiring::{
    SessionWiringOptions, build_policy_engine, build_provider_with_shared_client,
    build_runtime_config, build_sandbox_with_spill, skill_records_from_skills,
};
use medal_app::{ChangeKind, RuntimeServices};
use medal_protocol::AgentEvent;
use medal_provider::{
    ModelCatalog, WireProtocol, gateway::discover_gateway_model, is_loopback_base_url,
};
use std::sync::Arc;

impl SessionController {
    /// 在运行期空闲时热切换模型与 `ModelProvider`，并同步更新价格、工具子代理与补全目录。
    pub async fn switch_model<S: CommandSink>(
        &mut self,
        model_spec: &str,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        let next_cfg = self.resolve_live_model(model_spec).await?;
        self.install_model(next_cfg, renderer).await
    }

    pub(super) async fn resolve_live_model(
        &mut self,
        model_spec: &str,
    ) -> Result<ResolvedConfig, CliError> {
        self.resolve_live_model_with_provider(None, model_spec)
            .await
    }

    pub(super) async fn resolve_live_model_with_provider(
        &mut self,
        explicit_provider: Option<&str>,
        model_spec: &str,
    ) -> Result<ResolvedConfig, CliError> {
        let trimmed = model_spec.trim();
        let explicit_split = if let Some(provider) = explicit_provider {
            let norm = normalize_provider_id(provider.trim());
            (!norm.is_empty()).then_some((norm, trimmed.to_owned()))
        } else if self.catalog.lookup(None, trimmed).is_none()
            && let Some((provider, id)) = trimmed.split_once('/')
        {
            let norm = normalize_provider_id(provider.trim());
            let clean_id = id.trim();
            (!norm.is_empty()
                && !clean_id.is_empty()
                && (self.catalog.lookup(Some(&norm), clean_id).is_some()
                    || self.auth_store.get(&norm).is_some()))
            .then_some((norm, clean_id.to_owned()))
        } else {
            None
        };

        let mut next_cfg = if let Some((ref pid, ref id)) = explicit_split {
            resolve_live_target(
                &self.cfg,
                self.global_cfg.as_ref(),
                self.project_cfg.as_ref(),
                &self.catalog,
                Some(pid),
                id,
                None,
                &self.auth_store,
                |k| std::env::var(k).ok(),
            )?
        } else {
            resolve_model_override_with_auth(
                &self.cfg,
                self.global_cfg.as_ref(),
                self.project_cfg.as_ref(),
                &self.catalog,
                trimmed,
                None,
                &self.auth_store,
                |k| std::env::var(k).ok(),
            )?
        };

        if next_cfg.base_url.is_some()
            && next_cfg.catalog_entry.protocol != WireProtocol::AnthropicMessages
            && self
                .catalog
                .lookup(
                    Some(&next_cfg.catalog_entry.provider_id),
                    &next_cfg.catalog_entry.model_id,
                )
                .is_none()
            && let Ok(Some(found)) =
                discover_gateway_model(&next_cfg.catalog_entry, next_cfg.api_key.as_deref()).await
        {
            self.catalog.insert(found);
            next_cfg = if let Some((ref pid, ref id)) = explicit_split {
                resolve_live_target(
                    &self.cfg,
                    self.global_cfg.as_ref(),
                    self.project_cfg.as_ref(),
                    &self.catalog,
                    Some(pid),
                    id,
                    None,
                    &self.auth_store,
                    |k| std::env::var(k).ok(),
                )?
            } else {
                resolve_model_override_with_auth(
                    &self.cfg,
                    self.global_cfg.as_ref(),
                    self.project_cfg.as_ref(),
                    &self.catalog,
                    trimmed,
                    None,
                    &self.auth_store,
                    |k| std::env::var(k).ok(),
                )?
            };
            self.catalog.insert(next_cfg.catalog_entry.clone());
        }

        Ok(next_cfg)
    }

    pub(super) fn wiring_options(&self) -> SessionWiringOptions {
        SessionWiringOptions {
            interactive: self.wired.is_interactive(),
            auto_title: self.wired.is_auto_title_enabled(),
            catalog: Some(self.catalog.clone()),
            auth_store: Some(self.auth_store.clone()),
            global_cfg: self.global_cfg.clone(),
            project_cfg: self.project_cfg.clone(),
        }
    }

    pub(super) fn reusable_http_client_for(
        &self,
        next_cfg: &ResolvedConfig,
    ) -> Option<reqwest::Client> {
        let cur_loopback = self
            .cfg
            .base_url
            .as_deref()
            .is_some_and(is_loopback_base_url);
        let next_loopback = next_cfg
            .base_url
            .as_deref()
            .is_some_and(is_loopback_base_url);
        let compatible = cur_loopback == next_loopback
            && self.cfg.ca_cert_path == next_cfg.ca_cert_path
            && self.cfg.proxy_url == next_cfg.proxy_url
            && self.cfg.connect_timeout_secs == next_cfg.connect_timeout_secs
            && self.cfg.idle_timeout_secs == next_cfg.idle_timeout_secs
            && self.cfg.request_timeout_secs == next_cfg.request_timeout_secs;
        compatible
            .then(|| self.wired.shared_http_client())
            .flatten()
    }

    pub(crate) async fn install_model<S: CommandSink>(
        &mut self,
        next_cfg: ResolvedConfig,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        self.select_model(next_cfg, renderer, false).await.map(drop)
    }

    /// 交互式 TUI 专用模型切换：即使目标模型尚未配置密钥，也降级为占位 Provider 并提示去 `/login`。
    pub async fn switch_model_interactive<S: CommandSink>(
        &mut self,
        model_spec: &str,
        renderer: &mut S,
    ) -> Result<bool, CliError> {
        let next_cfg = self.resolve_live_model(model_spec).await?;
        let ready = self.install_model_interactive(next_cfg, renderer).await?;
        if ready {
            self.persist_selected_model();
        }
        Ok(ready)
    }

    // Only explicit selections change the default. Workflow overrides use switch_model directly.
    pub(super) fn persist_selected_model(&mut self) {
        if self.cfg.ephemeral || self.cfg.explicit_config_path.is_some() {
            return;
        }
        let pid = self.cfg.catalog_entry.provider_id.clone();
        let mid = self.cfg.model_id.clone();
        let builtin_owns_other = ModelCatalog::builtin().lookup(None, &mid).is_some();
        let catalog_owns_other = self
            .catalog
            .lookup(None, &mid)
            .is_some_and(|e| e.provider_id != pid);
        let is_core = matches!(pid.as_str(), "anthropic" | "openai" | "deepseek");
        let saved = self
            .auth_store
            .get(&pid)
            .filter(|_| !is_core && !builtin_owns_other && !catalog_owns_other)
            .map(|cred| (cred.base_url().map(str::to_owned), cred.protocol()));
        if let Some((saved_url, saved_proto)) = saved
            && let Err(err) =
                self.register_custom_model(&pid, &mid, saved_url.as_deref(), saved_proto)
        {
            tracing::warn!(%err, provider = %pid, model = %mid, "failed to persist custom model");
        }
        self.persist_active_default_model_best_effort();
    }

    pub(crate) async fn install_model_interactive<S: CommandSink>(
        &mut self,
        next_cfg: ResolvedConfig,
        renderer: &mut S,
    ) -> Result<bool, CliError> {
        self.select_model(next_cfg, renderer, true).await
    }

    async fn select_model<S: CommandSink>(
        &mut self,
        mut next_cfg: ResolvedConfig,
        renderer: &mut S,
        allow_placeholder: bool,
    ) -> Result<bool, CliError> {
        next_cfg.policy_mode = self.policy_mode;
        next_cfg.explicit_cli_model = false;
        next_cfg.explicit_cli_provider = false;
        let events =
            Box::pin(self.apply_runtime(next_cfg, ChangeKind::SelectModel, allow_placeholder))
                .await?;
        renderer.set_pricing(self.cfg.catalog_entry.pricing);
        for event in events {
            renderer.render_event(&event)?;
        }
        Ok(self.provider_ready)
    }

    /// 无感热重载底层运行时（凭据、自定义网关、沙箱、Token 上限、护栏与步数等）；若模型未变则不污染 DAG。
    pub async fn reconfigure_live(&mut self, next_cfg: ResolvedConfig) -> Result<(), CliError> {
        Box::pin(self.reconfigure_live_with_options(next_cfg, true)).await
    }

    /// 同 [`Self::reconfigure_live`]，允许指定是否写入 `ModelChanged`/`PolicyModeChanged` 审计节点
    /// （例如 `/fork` 或 `/rewind` 同步 Provider 时应传入 `record_audit_entries = false`）。
    pub async fn reconfigure_live_with_options(
        &mut self,
        next_cfg: ResolvedConfig,
        record_audit_entries: bool,
    ) -> Result<(), CliError> {
        let kind = if record_audit_entries {
            ChangeKind::Reload
        } else {
            ChangeKind::RestoreBranch
        };
        let opts = self.wiring_options();
        Box::pin(self.apply_runtime_with_options(next_cfg, kind, true, opts))
            .await
            .map(drop)
    }

    pub(super) async fn reconfigure_live_with_wiring(
        &mut self,
        next_cfg: ResolvedConfig,
        opts: SessionWiringOptions,
    ) -> Result<(), CliError> {
        Box::pin(self.apply_runtime_with_options(next_cfg, ChangeKind::Reload, true, opts))
            .await
            .map(drop)
    }

    async fn apply_runtime(
        &mut self,
        next_cfg: ResolvedConfig,
        kind: ChangeKind,
        allow_placeholder: bool,
    ) -> Result<Vec<AgentEvent>, CliError> {
        let opts = self.wiring_options();
        Box::pin(self.apply_runtime_with_options(next_cfg, kind, allow_placeholder, opts)).await
    }

    async fn apply_runtime_with_options(
        &mut self,
        next_cfg: ResolvedConfig,
        kind: ChangeKind,
        allow_placeholder: bool,
        opts: SessionWiringOptions,
    ) -> Result<Vec<AgentEvent>, CliError> {
        if self
            .cfg
            .security
            .sandbox
            .is_some_and(|locked| locked != next_cfg.sandbox_enabled)
        {
            return Err(CliError::Config("sandbox is locked by CLI options".into()));
        }
        let shared_client = self.reusable_http_client_for(&next_cfg);
        let (provider, ready) = if allow_placeholder {
            build_provider_for_interactive_with_shared(&next_cfg, shared_client)?
        } else {
            (
                build_provider_with_shared_client(&next_cfg, shared_client)?,
                true,
            )
        };
        self.commit_runtime_with_options(next_cfg, kind, provider, ready, opts)
            .await
    }

    pub(super) async fn commit_runtime(
        &mut self,
        next_cfg: ResolvedConfig,
        kind: ChangeKind,
        provider: Arc<dyn medal_core::ModelProvider>,
        ready: bool,
    ) -> Result<Vec<AgentEvent>, CliError> {
        let opts = self.wiring_options();
        self.commit_runtime_with_options(next_cfg, kind, provider, ready, opts)
            .await
    }

    async fn commit_runtime_with_options(
        &mut self,
        next_cfg: ResolvedConfig,
        kind: ChangeKind,
        provider: Arc<dyn medal_core::ModelProvider>,
        ready: bool,
        opts: SessionWiringOptions,
    ) -> Result<Vec<AgentEvent>, CliError> {
        let spill_path = self.wired.spill_dir_path();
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

        let prev_skill_records = self.wired.skill_store().list();
        self.wired.skill_store().set(next_skill_records);

        let commit_res: Result<Vec<AgentEvent>, CliError> = async {
            let should_update_reviewer = next_cfg.approval != self.cfg.approval
                || (next_cfg.approval.provider != "human"
                    && (kind == ChangeKind::Reload
                        || next_cfg.sandbox_prefs != self.cfg.sandbox_prefs
                        || next_cfg.read_only != self.cfg.read_only
                        || next_cfg.sandbox_enabled != self.cfg.sandbox_enabled));
            let reviewer = if should_update_reviewer {
                let catalog = opts.catalog.as_ref().unwrap_or(&self.catalog);
                Some(crate::reviewer::build(
                    &next_cfg,
                    Some(catalog),
                    &next_cfg.approval.provider,
                )?)
            } else {
                None
            };
            let sandbox = build_sandbox_with_spill(&next_cfg, spill_path)?;
            let policy = build_policy_engine(&next_cfg);
            let (registry, compactor) = self
                .wired
                .rebuild_registry_and_compactor(&next_cfg, &provider, &sandbox, &policy, &opts)
                .await?;

            let runtime = build_runtime_config(&next_cfg, spill_path, self.wired.is_interactive());
            let services = RuntimeServices {
                provider: Arc::clone(&provider),
                compactor,
                registry,
                sandbox,
                policy,
                reviewer,
            };
            Ok(services.apply(&self.wired.handle, &runtime, kind).await?)
        }
        .await;

        let events = match commit_res {
            Ok(events) => events,
            Err(err) => {
                // 运行时拒绝或重建失败时回滚共享 SkillStore，确保其始终与 live 沙箱/工具注册表一致。
                self.wired.skill_store().set(prev_skill_records);
                return Err(err);
            }
        };

        // Actor 拒绝变更时，当前工具和前端继续使用原配置。
        self.wired.set_provider(provider);
        self.wired
            .record_skill_runtime_state(next_external_skill_roots, next_load_skill_registered);
        self.wired
            .file_tracker()
            .set_require_read_before_edit(next_cfg.strict_read_before_edit);
        self.policy_mode = next_cfg.policy_mode;
        self.cfg = next_cfg;
        self.provider_ready = ready;
        self.refresh_completion_snapshot();
        Ok(events)
    }
}
