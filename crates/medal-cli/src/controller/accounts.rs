//! 账号凭据与配置文件读写 CLI 适配入口；核心逻辑委托给 `medal-bootstrap`。
use super::{
    CliError, FileConfig, ModelCatalog, Path, SessionController, StartupIssue, WireProtocol,
    load_merged_catalog,
};
use medal_bootstrap::{
    accounts::{
        AuthContext, AuthProviderPolicy, ProviderAuthUpdate, remove_provider_auth,
        save_provider_auth,
    },
    settings::{ConfigStore, persist_active_default_model_best_effort, register_custom_model},
};

fn rebuild_catalog_with_discoveries(
    cache_path: &Path,
    discoveries: &std::collections::BTreeMap<String, medal_provider::ProbeResult>,
    catalog: &mut ModelCatalog,
) {
    *catalog = if cache_path.is_absolute() {
        load_merged_catalog(cache_path)
    } else {
        ModelCatalog::builtin()
    };
    let models: Vec<_> = discoveries
        .values()
        .flat_map(|result| result.models_with_defaults(catalog))
        .collect();
    for entry in models {
        catalog.insert(entry);
    }
}

impl SessionController {
    /// 保存提供商密钥或自定义网关至 `~/.medal/auth.json`（`0600`）并热重载当前会话运行时。
    pub async fn save_provider_auth(
        &mut self,
        provider_id: String,
        api_key: Option<String>,
        base_url: Option<String>,
        protocol: Option<WireProtocol>,
        default_model: Option<String>,
        is_custom: bool,
    ) -> Result<String, CliError> {
        let update = ProviderAuthUpdate {
            provider_id,
            api_key,
            base_url,
            protocol,
            default_model,
            is_custom,
        };
        let cache_path = self.cfg.cache_path.clone();
        let discovery_versions = &mut self.discovery_versions;
        let discoveries = &mut self.discoveries;
        let mut ctx = AuthContext {
            wired: &mut self.wired,
            cfg: &mut self.cfg,
            policy_mode: self.policy_mode,
            provider_ready: self.provider_ready,
            auth_path: &self.auth_path,
            auth_store: &mut self.auth_store,
            catalog: &mut self.catalog,
            store: ConfigStore {
                global_config_path: &self.global_config_path,
                global_cfg: &mut self.global_cfg,
                project_cfg: &mut self.project_cfg,
                startup_issues: &self.startup_issues,
            },
            provider_policy: AuthProviderPolicy::AllowPlaceholder,
        };
        let change = Box::pin(save_provider_auth(
            &mut ctx,
            update,
            |pid, changed, catalog| {
                discovery_versions.invalidate(pid);
                if changed && discoveries.remove(pid).is_some() {
                    rebuild_catalog_with_discoveries(&cache_path, discoveries, catalog);
                }
            },
        ))
        .await?;

        self.startup_issues
            .retain(|i| !matches!(i, StartupIssue::InvalidAuthFile { .. }));
        self.policy_mode = self.cfg.policy_mode;
        if let Some(ready) = change.provider_ready {
            self.provider_ready = ready;
        }
        self.refresh_completion_snapshot();
        Ok(change.message)
    }

    pub(super) fn persist_active_default_model_best_effort(&mut self) {
        let mut store = ConfigStore {
            global_config_path: &self.global_config_path,
            global_cfg: &mut self.global_cfg,
            project_cfg: &mut self.project_cfg,
            startup_issues: &self.startup_issues,
        };
        persist_active_default_model_best_effort(&self.cfg, &mut store);
    }

    pub(crate) fn settings_path(&self) -> &Path {
        self.cfg
            .explicit_config_path
            .as_deref()
            .unwrap_or(&self.global_config_path)
    }

    pub(super) fn save_setting(
        &mut self,
        key: &str,
        subkey: Option<&str>,
        cfg: &FileConfig,
    ) -> Result<(), CliError> {
        let mut store = ConfigStore {
            global_config_path: &self.global_config_path,
            global_cfg: &mut self.global_cfg,
            project_cfg: &mut self.project_cfg,
            startup_issues: &self.startup_issues,
        };
        store.save_field(&self.cfg, key, subkey, cfg)
    }

    pub(super) fn register_custom_model(
        &mut self,
        provider_id: &str,
        model_id: &str,
        base_url: Option<&str>,
        protocol: Option<WireProtocol>,
    ) -> Result<(), CliError> {
        let mut store = ConfigStore {
            global_config_path: &self.global_config_path,
            global_cfg: &mut self.global_cfg,
            project_cfg: &mut self.project_cfg,
            startup_issues: &self.startup_issues,
        };
        register_custom_model(
            &self.cfg,
            &mut store,
            &mut self.catalog,
            provider_id,
            model_id,
            base_url,
            protocol,
        )?;
        self.refresh_completion_snapshot();
        Ok(())
    }

    /// 移除指定提供商在 `~/.medal/auth.json` 中的凭据并热更新运行时。
    pub async fn remove_provider_auth(&mut self, provider_id: &str) -> Result<bool, CliError> {
        let cache_path = self.cfg.cache_path.clone();
        let discovery_versions = &mut self.discovery_versions;
        let discoveries = &mut self.discoveries;
        let mut ctx = AuthContext {
            wired: &mut self.wired,
            cfg: &mut self.cfg,
            policy_mode: self.policy_mode,
            provider_ready: self.provider_ready,
            auth_path: &self.auth_path,
            auth_store: &mut self.auth_store,
            catalog: &mut self.catalog,
            store: ConfigStore {
                global_config_path: &self.global_config_path,
                global_cfg: &mut self.global_cfg,
                project_cfg: &mut self.project_cfg,
                startup_issues: &self.startup_issues,
            },
            provider_policy: AuthProviderPolicy::AllowPlaceholder,
        };
        let Some(change) = Box::pin(remove_provider_auth(
            &mut ctx,
            provider_id,
            |pid, catalog| {
                discovery_versions.invalidate(pid);
                if discoveries.remove(pid).is_some() {
                    rebuild_catalog_with_discoveries(&cache_path, discoveries, catalog);
                }
            },
        ))
        .await?
        else {
            return Ok(false);
        };
        self.policy_mode = self.cfg.policy_mode;
        if let Some(ready) = change.provider_ready {
            self.provider_ready = ready;
        }
        self.refresh_completion_snapshot();
        Ok(true)
    }
}
