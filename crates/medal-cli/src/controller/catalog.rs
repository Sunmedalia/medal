use super::{
    ApiKeySource, CliError, ModelCatalog, SessionController, StartupIssue, ThinkingConfig,
    load_merged_catalog, resolve_live_target,
};

impl SessionController {
    /// 返回指定提供商当前的防陈旧发现世代号 `(全局世代, 提供商世代)`。
    pub(crate) fn discovery_generation(&self, provider_id: &str) -> (u64, u64) {
        self.discovery_versions.current(provider_id)
    }

    pub(super) fn bump_discovery_generation(&mut self, provider_id: &str) {
        self.discovery_versions.invalidate(provider_id);
    }

    pub(super) fn prune_stale_discoveries(&mut self) {
        let active = (self.cfg.api_key.is_some()
            || matches!(self.cfg.api_key_source, ApiKeySource::KeylessLocalGateway))
        .then_some((
            self.cfg.catalog_entry.provider_id.as_str(),
            self.cfg.base_url.as_deref(),
            self.cfg.catalog_entry.protocol,
        ));
        let stale: Vec<String> = self
            .discoveries
            .iter()
            .filter(|(pid, probe)| {
                let first = probe
                    .discovered_models
                    .first()
                    .map(|m| (m.base_url.as_deref(), m.protocol));
                let default_base =
                    crate::models::catalog_default_base_for_provider(&self.catalog, pid);
                medal_app::discovery::is_stale(
                    &self.auth_store,
                    pid,
                    active,
                    default_base.as_deref(),
                    first,
                )
            })
            .map(|(pid, _)| pid.clone())
            .collect();
        if !stale.is_empty() {
            for pid in stale {
                self.discoveries.remove(&pid);
            }
            self.reload_catalog_from_cache();
        }
    }

    pub(super) fn build_candidate_catalog(
        discoveries: &std::collections::BTreeMap<String, medal_provider::ProbeResult>,
        next_cfg: &crate::config::ResolvedConfig,
        next_auth: &crate::auth::AuthStore,
    ) -> ModelCatalog {
        let active = (next_cfg.api_key.is_some()
            || matches!(next_cfg.api_key_source, ApiKeySource::KeylessLocalGateway))
        .then_some((
            next_cfg.catalog_entry.provider_id.as_str(),
            next_cfg.base_url.as_deref(),
            next_cfg.catalog_entry.protocol,
        ));
        let mut catalog = if next_cfg.cache_path.is_absolute() {
            load_merged_catalog(&next_cfg.cache_path)
        } else {
            ModelCatalog::builtin()
        };
        for (pid, probe) in discoveries {
            let first = probe
                .discovered_models
                .first()
                .map(|m| (m.base_url.as_deref(), m.protocol));
            let default_base = crate::models::catalog_default_base_for_provider(&catalog, pid);
            if !medal_app::discovery::is_stale(
                next_auth,
                pid,
                active,
                default_base.as_deref(),
                first,
            ) {
                for entry in probe.models_with_defaults(&catalog) {
                    catalog.insert(entry);
                }
            }
        }
        catalog
    }

    /// 仅保存已绑定网关的发现结果。模型列表更新时替换同一网关上次返回的条目。
    pub(crate) fn record_discovery(
        &mut self,
        provider: String,
        result: medal_provider::ProbeResult,
    ) {
        if self.discoveries.contains_key(&provider) {
            self.discoveries.insert(provider, result);
            self.reload_catalog_from_cache();
        } else {
            for entry in result.models_with_defaults(&self.catalog) {
                self.catalog.insert(entry);
            }
            self.discoveries.insert(provider, result);
            self.refresh_completion_snapshot();
        }
    }

    /// 在 `/models sync` 完成后从磁盘缓存重新加载模型目录。
    pub fn reload_catalog_from_cache(&mut self) -> usize {
        let catalog = if self.cfg.cache_path.is_absolute() {
            load_merged_catalog(&self.cfg.cache_path)
        } else {
            ModelCatalog::builtin()
        };
        self.replace_catalog(catalog)
    }

    pub(crate) fn replace_catalog(&mut self, catalog: ModelCatalog) -> usize {
        self.catalog = catalog;
        let models: Vec<_> = self
            .discoveries
            .values()
            .flat_map(|result| result.models_with_defaults(&self.catalog))
            .collect();
        for entry in models {
            self.catalog.insert(entry);
        }
        self.startup_issues
            .retain(|i| !matches!(i, StartupIssue::CorruptedCatalogCache { .. }));
        self.refresh_completion_snapshot();
        self.catalog.len()
    }

    /// 若先选了网关模型、后收到目录更新，只刷新模型能力，不变更已选路由或密钥。
    pub(crate) async fn refresh_gateway_defaults(&mut self) -> Result<(), CliError> {
        let active = &self.cfg.catalog_entry;
        if !self
            .discoveries
            .get(&active.provider_id)
            .is_some_and(|result| {
                result
                    .discovered_models
                    .iter()
                    .any(|m| m.model_id == active.model_id)
            })
        {
            return Ok(());
        }
        let updated = resolve_live_target(
            &self.cfg,
            self.global_cfg.as_ref(),
            self.project_cfg.as_ref(),
            &self.catalog,
            Some(&active.provider_id),
            &active.model_id,
            None,
            &self.auth_store,
            |k| std::env::var(k).ok(),
        )?;
        let mut next = self.cfg.clone();
        next.catalog_entry.capabilities = updated.catalog_entry.capabilities;
        next.catalog_entry.pricing = updated.catalog_entry.pricing;
        next.catalog_entry.supports_temperature = updated.catalog_entry.supports_temperature;
        next.catalog_entry.preserve_reasoning_content =
            updated.catalog_entry.preserve_reasoning_content;
        next.catalog_entry.max_compaction_trigger_tokens =
            updated.catalog_entry.max_compaction_trigger_tokens;
        if next.catalog_entry == *active {
            return Ok(());
        }
        next.budget = updated.budget;
        next.max_tokens = updated.max_tokens;
        if !next.catalog_entry.capabilities.supports_thinking {
            next.thinking = ThinkingConfig::disabled();
        }
        self.reconfigure_live(next).await
    }
}
