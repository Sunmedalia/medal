//! 解析模型选择、装配适配器并在运行时确认后发布配置。
use super::SessionController;
use crate::config::ResolvedConfig;
use crate::error::CliError;
use crate::render::CommandSink;
use crate::wiring::SessionWiringOptions;
use medal_app::ChangeKind;
use medal_bootstrap::wiring::{ProviderUpdate, RuntimeChange};
use medal_protocol::AgentEvent;
use medal_provider::ModelCatalog;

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
        let revision = self.wired.sync_live_settings(&mut self.cfg).await?;
        self.policy_mode = self.cfg.policy_mode;
        let next = medal_bootstrap::client::resolve_model(
            &self.cfg,
            self.global_cfg.as_ref(),
            self.project_cfg.as_ref(),
            &mut self.catalog,
            &self.auth_store,
            explicit_provider,
            model_spec,
        )
        .await?;
        revision.check(self.wired.handle.runtime_state().revision)?;
        Ok(next)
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
        let live = self.wired.checked_runtime()?;
        next_cfg.policy_mode = live.policy_mode;
        let provider = if allow_placeholder {
            ProviderUpdate::AllowPlaceholder
        } else {
            ProviderUpdate::RequireConfigured
        };
        let change = RuntimeChange::new(next_cfg, ChangeKind::SelectModel, provider)
            .at_revision(live.revision);
        let events = Box::pin(self.apply_runtime(change, self.wiring_options())).await?;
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
        let change = RuntimeChange::new(next_cfg, kind, ProviderUpdate::AllowPlaceholder);
        Box::pin(self.apply_runtime(change, self.wiring_options()))
            .await
            .map(drop)
    }

    pub(super) async fn apply_runtime(
        &mut self,
        change: RuntimeChange,
        opts: SessionWiringOptions,
    ) -> Result<Vec<AgentEvent>, CliError> {
        let applied = Box::pin(change.apply(&mut self.wired, &mut self.cfg, &opts)).await?;
        self.policy_mode = self.cfg.policy_mode;
        if let Some(ready) = applied.provider_ready {
            self.provider_ready = ready;
        }
        self.refresh_completion_snapshot();
        Ok(applied.events)
    }
}
