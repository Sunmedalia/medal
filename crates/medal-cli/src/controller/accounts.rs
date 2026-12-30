use super::{
    AuthStore, CatalogModelEntry, CliError, CustomModelConfig, FileConfig, Path, SessionController,
    StartupIssue, StoredCredential, ThinkingConfig, WireProtocol, edit_config_field,
    edit_config_fields, load_auth_store_lenient, load_toml_file, normalize_provider_id,
    pick_default_model_for_provider, resolve_live_target, save_auth_store,
};

impl SessionController {
    pub(super) fn auth_for_edit(&self) -> Result<AuthStore, CliError> {
        if !self.auth_path.is_absolute() {
            return Err(CliError::Config(
                "editing credentials requires an absolute HOME".into(),
            ));
        }
        let (store, error) = load_auth_store_lenient(&self.auth_path);
        if let Some(error) = error {
            return Err(CliError::Config(format!(
                "cannot edit auth.json: {error}; run /doctor fix first"
            )));
        }
        Ok(store)
    }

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
        let pid = normalize_provider_id(&provider_id);
        if pid.is_empty() {
            return Err(CliError::Parse("provider id must not be empty".to_owned()));
        }

        let cleaned_url = base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(ref url) = cleaned_url
            && !url.starts_with("http://")
            && !url.starts_with("https://")
        {
            return Err(CliError::Parse(
                "base_url must start with http:// or https://".to_owned(),
            ));
        }

        let mut auth = self.auth_for_edit()?;
        let final_key =
            auth.key_for_update(&pid, api_key.as_deref(), cleaned_url.as_deref(), is_custom)?;

        let existing = auth.get(&pid);
        let changed_endpoint =
            existing.and_then(StoredCredential::base_url) != cleaned_url.as_deref();
        let next_protocol = protocol.or_else(|| existing.and_then(StoredCredential::protocol));
        let changed_protocol = existing.and_then(StoredCredential::protocol) != next_protocol;
        auth.insert(
            &pid,
            StoredCredential::ApiKey {
                key: final_key,
                base_url: cleaned_url.clone(),
                protocol: next_protocol,
            },
        );
        save_auth_store(&self.auth_path, &auth)?;
        self.auth_store = auth;
        self.bump_discovery_generation(&pid);
        if (changed_endpoint || changed_protocol) && self.discoveries.remove(&pid).is_some() {
            self.reload_catalog_from_cache();
        }
        self.startup_issues
            .retain(|i| !matches!(i, StartupIssue::InvalidAuthFile { .. }));

        let custom_model_id = default_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        if is_custom && let Some(ref mid) = custom_model_id {
            self.register_custom_model(&pid, mid, cleaned_url.as_deref(), protocol)?;
        }

        let target_model = custom_model_id.or_else(|| {
            if !self.provider_ready && self.cfg.catalog_entry.provider_id != pid {
                pick_default_model_for_provider(&self.catalog, &pid)
            } else {
                None
            }
        });
        let (provider, spec) = target_model.as_deref().map_or(
            (
                self.cfg.catalog_entry.provider_id.as_str(),
                self.cfg.catalog_entry.model_id.as_str(),
            ),
            |id| (pid.as_str(), id),
        );
        let preserved_effort = self.cfg.thinking.effort;
        let mut next_cfg = resolve_live_target(
            &self.cfg,
            self.global_cfg.as_ref(),
            self.project_cfg.as_ref(),
            &self.catalog,
            Some(provider),
            spec,
            preserved_effort,
            &self.auth_store,
            |k| std::env::var(k).ok(),
        )?;
        if self.cfg.thinking.mode == medal_core::ThinkingMode::Disabled && target_model.is_none() {
            next_cfg.thinking = ThinkingConfig::disabled();
        }
        let was_ready = self.provider_ready;
        self.reconfigure_live(next_cfg).await?;
        if self.provider_ready
            && (!was_ready || target_model.is_some() || self.cfg.catalog_entry.provider_id == pid)
        {
            self.persist_active_default_model_best_effort();
        }

        Ok(format!(
            "saved credentials for '{}' (active model: {})",
            pid, self.cfg.model_id
        ))
    }

    pub(super) fn persist_active_default_model_best_effort(&mut self) {
        if self.cfg.ephemeral || self.cfg.explicit_config_path.is_some() {
            return;
        }
        let Ok(mut cfg) = self.writable_global_config() else {
            return;
        };
        cfg.provider = Some(self.cfg.catalog_entry.provider_id.clone());
        cfg.model = Some(self.cfg.model_id.clone());
        if let Err(err) = self.save_settings(&[("provider", None), ("model", None)], &cfg) {
            tracing::warn!(%err, "failed to persist active provider/model defaults");
        }
    }

    pub(crate) fn settings_path(&self) -> &Path {
        self.cfg
            .explicit_config_path
            .as_deref()
            .unwrap_or(&self.global_config_path)
    }

    pub(super) fn config_for_edit(&self) -> Result<FileConfig, CliError> {
        if self.cfg.explicit_config_path.is_none() && !self.global_config_path.is_absolute() {
            return Err(CliError::Config(
                "editing global settings requires an absolute HOME".into(),
            ));
        }
        match load_toml_file(self.settings_path())? {
            Some(config) => Ok(config),
            None if self.cfg.explicit_config_path.is_some() => Err(CliError::Config(format!(
                "explicit config '{}' is missing",
                self.settings_path().display()
            ))),
            None => Ok(FileConfig::default()),
        }
    }

    pub(super) fn save_setting(
        &mut self,
        key: &str,
        subkey: Option<&str>,
        cfg: &FileConfig,
    ) -> Result<(), CliError> {
        let saved = edit_config_field(self.settings_path(), key, subkey, cfg)?;
        if self.cfg.explicit_config_path.is_some() {
            self.project_cfg = Some(saved);
        } else {
            self.global_cfg = Some(saved);
        }
        Ok(())
    }

    pub(super) fn save_settings(
        &mut self,
        edits: &[(&str, Option<&str>)],
        cfg: &FileConfig,
    ) -> Result<(), CliError> {
        let saved = edit_config_fields(self.settings_path(), edits, cfg)?;
        if self.cfg.explicit_config_path.is_some() {
            self.project_cfg = Some(saved);
        } else {
            self.global_cfg = Some(saved);
        }
        Ok(())
    }

    pub(super) fn register_custom_model(
        &mut self,
        provider_id: &str,
        model_id: &str,
        base_url: Option<&str>,
        protocol: Option<WireProtocol>,
    ) -> Result<(), CliError> {
        let mut glob = self.config_for_edit()?;
        let proto = protocol.unwrap_or(WireProtocol::OpenAiChat);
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
            self.save_setting("models", Some(model_id), &glob)?;
        }
        if self.catalog.lookup(Some(provider_id), model_id).is_none() {
            let template = self.catalog.lookup(None, model_id);
            self.catalog.insert(CatalogModelEntry {
                provider_id: provider_id.to_owned(),
                model_id: model_id.to_owned(),
                display_name: model_id.to_owned(),
                protocol: proto,
                base_url: base_url.map(str::to_owned),
                env_vars: Vec::new(),
                capabilities: template.map(|e| e.capabilities.clone()).unwrap_or_default(),
                preserve_reasoning_content: provider_id == "deepseek"
                    || template.is_some_and(|e| e.preserve_reasoning_content),
                supports_temperature: template.map_or(proto == WireProtocol::OpenAiChat, |e| {
                    e.supports_temperature
                }),
                pricing: template.and_then(|e| e.pricing),
                max_compaction_trigger_tokens: template
                    .and_then(|e| e.max_compaction_trigger_tokens),
            });
        }
        self.refresh_completion_snapshot();
        Ok(())
    }

    /// 移除指定提供商在 `~/.medal/auth.json` 中的凭据并热更新运行时。
    pub async fn remove_provider_auth(&mut self, provider_id: &str) -> Result<bool, CliError> {
        let pid = normalize_provider_id(provider_id);
        let mut auth = self.auth_for_edit()?;
        let removed = auth.remove(&pid);
        if !removed {
            return Ok(false);
        }
        save_auth_store(&self.auth_path, &auth)?;
        self.auth_store = auth;
        self.bump_discovery_generation(&pid);
        if self.discoveries.remove(&pid).is_some() {
            self.reload_catalog_from_cache();
        }

        let preserved_effort = self.cfg.thinking.effort;
        let mut next_cfg = resolve_live_target(
            &self.cfg,
            self.global_cfg.as_ref(),
            self.project_cfg.as_ref(),
            &self.catalog,
            Some(&self.cfg.catalog_entry.provider_id),
            &self.cfg.catalog_entry.model_id,
            preserved_effort,
            &self.auth_store,
            |k| std::env::var(k).ok(),
        )?;
        if self.cfg.thinking.mode == medal_core::ThinkingMode::Disabled {
            next_cfg.thinking = ThinkingConfig::disabled();
        }
        self.reconfigure_live(next_cfg).await?;
        if !self.cfg.ephemeral
            && self.cfg.explicit_config_path.is_none()
            && !self.provider_ready
            && self
                .global_cfg
                .as_ref()
                .and_then(|g| g.provider.as_deref())
                .map(normalize_provider_id)
                .as_deref()
                == Some(pid.as_str())
            && let Ok(mut cfg) = self.writable_global_config()
        {
            cfg.provider = None;
            cfg.model = None;
            if let Err(err) = self.save_settings(&[("provider", None), ("model", None)], &cfg) {
                tracing::warn!(%err, provider = %pid, "failed to clear logged-out default provider");
            }
        }
        Ok(true)
    }
}
