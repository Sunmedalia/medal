//! 会话权限、沙箱策略与设置项持久化 CLI 适配入口；共享逻辑委托给 `medal-bootstrap::settings`。
use super::{
    CliError, FileConfig, PolicyRule, SandboxPolicyUpdate, SessionController, ThinkingConfig,
    parse_bool_setting, parse_policy_mode, parse_thinking_spec,
    persist_tui_setting_show_live_thinking, resolve_live_target,
};
use crate::render::CommandSink;
use medal_bootstrap::settings::{
    ConfigStore, add_permission_rule, apply_sandbox_policy_update, remove_permission_rule,
    set_default_approver,
};
use medal_bootstrap::{
    config::ConfigEdit,
    wiring::{ProviderUpdate, RuntimeChange},
};

impl SessionController {
    fn publish_saved_config(&mut self, saved: FileConfig) {
        if self.cfg.explicit_config_path.is_some() {
            self.project_cfg = Some(saved);
        } else {
            self.global_cfg = Some(saved);
        }
    }

    async fn save_runtime_setting(
        &mut self,
        next: super::ResolvedConfig,
        edit: ConfigEdit,
        key: &str,
        glob: &FileConfig,
        revision: medal_core::RuntimeRevision,
    ) -> Result<(), CliError> {
        let (saved, write) = edit.field(key, None, glob)?;
        let change = RuntimeChange::new(
            next,
            medal_app::ChangeKind::Reload,
            ProviderUpdate::AllowPlaceholder,
        )
        .at_revision(revision)
        .with_write(write);
        Box::pin(self.apply_runtime(change, self.wiring_options())).await?;
        self.publish_saved_config(saved);
        Ok(())
    }

    pub(super) fn writable_global_config(&self) -> Result<FileConfig, CliError> {
        Ok(self.settings_edit()?.0)
    }

    fn settings_edit(&self) -> Result<(FileConfig, ConfigEdit), CliError> {
        let mut glob = None;
        let mut proj = None;
        let store = ConfigStore {
            global_config_path: &self.global_config_path,
            global_cfg: &mut glob,
            project_cfg: &mut proj,
            startup_issues: &self.startup_issues,
        };
        store.writable_edit(&self.cfg)
    }

    /// 持久化底部状态栏配置到 `[tui.status_bar]` 并同步更新运行期配置。
    pub fn save_status_bar_config(
        &mut self,
        sb: medal_tui::StatusBarConfig,
    ) -> Result<(), CliError> {
        let mut glob = self.writable_global_config()?;
        let tui_entry = glob.tui.get_or_insert_with(Default::default);
        tui_entry.status_bar = Some(sb.clone());
        self.save_setting("tui", Some("status_bar"), &glob)?;
        self.cfg.tui.status_bar = sb;
        Ok(())
    }

    /// 返回当前配置文件中已持久化的 `[tui].fullscreen` 偏好值。
    pub(crate) fn persisted_fullscreen(&self) -> Option<bool> {
        let cfg = if self.cfg.explicit_config_path.is_some() {
            self.project_cfg.as_ref()
        } else {
            self.global_cfg.as_ref()
        };
        cfg.and_then(|c| c.tui.as_ref()).and_then(|t| t.fullscreen)
    }

    /// 使用 `toml_edit` 无损持久化 `[tui].fullscreen` 并同步更新运行期配置。
    pub fn save_fullscreen(&mut self, enabled: bool) -> Result<(), CliError> {
        self.cfg.tui.fullscreen = enabled;
        if self.cfg.ephemeral {
            return Ok(());
        }
        let mut glob = self.writable_global_config()?;
        let tui_entry = glob.tui.get_or_insert_with(Default::default);
        tui_entry.fullscreen = Some(enabled);
        self.save_setting("tui", Some("fullscreen"), &glob)?;
        Ok(())
    }

    /// 使用 `toml_edit` 无损持久化 `[tui].show_live_thinking` 并同步更新运行期配置。
    pub fn save_show_live_thinking(&mut self, enabled: bool) -> Result<(), CliError> {
        let _ = self.writable_global_config()?;
        let saved = persist_tui_setting_show_live_thinking(self.settings_path(), enabled)?;
        if self.cfg.explicit_config_path.is_some() {
            self.project_cfg = Some(saved);
        } else {
            self.global_cfg = Some(saved);
        }
        self.cfg.tui.show_live_thinking = enabled;
        self.cfg.show_live_thinking = enabled;
        Ok(())
    }

    /// 添加一条用户权限规则、使用 `toml_edit` 持久化到 `config.toml` 并立即热更新运行时策略引擎。
    pub async fn add_permission_rule(&mut self, rule: PolicyRule) -> Result<String, CliError> {
        let opts = self.wiring_options();
        let mut store = ConfigStore {
            global_config_path: &self.global_config_path,
            global_cfg: &mut self.global_cfg,
            project_cfg: &mut self.project_cfg,
            startup_issues: &self.startup_issues,
        };
        let msg = Box::pin(add_permission_rule(
            &mut self.wired,
            &mut self.cfg,
            self.policy_mode,
            rule,
            &mut store,
            &opts,
        ))
        .await?;
        self.policy_mode = self.cfg.policy_mode;
        self.refresh_completion_snapshot();
        Ok(msg)
    }

    /// 按 1-based 序号或规则 ID 移除一条用户权限规则、持久化到 `config.toml` 并立即热更新策略引擎。
    pub async fn remove_permission_rule(&mut self, selector: &str) -> Result<String, CliError> {
        let opts = self.wiring_options();
        let mut store = ConfigStore {
            global_config_path: &self.global_config_path,
            global_cfg: &mut self.global_cfg,
            project_cfg: &mut self.project_cfg,
            startup_issues: &self.startup_issues,
        };
        let msg = Box::pin(remove_permission_rule(
            &mut self.wired,
            &mut self.cfg,
            self.policy_mode,
            selector,
            &mut store,
            &opts,
        ))
        .await?;
        self.policy_mode = self.cfg.policy_mode;
        self.refresh_completion_snapshot();
        Ok(msg)
    }

    /// 在当前会话内实时更新 OS 沙箱细粒度策略（`/sandbox ...`），不静默削弱全局 `config.toml`。
    pub async fn apply_sandbox_policy_update(
        &mut self,
        update: SandboxPolicyUpdate,
    ) -> Result<String, CliError> {
        let opts = self.wiring_options();
        let msg = Box::pin(apply_sandbox_policy_update(
            &mut self.wired,
            &mut self.cfg,
            self.policy_mode,
            update,
            self.global_cfg.as_ref(),
            self.project_cfg.as_ref(),
            &opts,
        ))
        .await?;
        self.policy_mode = self.cfg.policy_mode;
        self.refresh_completion_snapshot();
        Ok(msg)
    }

    /// 修改单条设置项并持久化到 `--config` 指定文件或全局配置，同时实时同步到运行时。
    pub async fn apply_and_save_setting<S: CommandSink>(
        &mut self,
        key: &str,
        value: &str,
        sink: &mut S,
    ) -> Result<String, CliError> {
        if key == "trust_project_config" {
            let trust = parse_bool_setting(value)?;
            return self.reload_from_disk(Some(trust)).await;
        }
        if key == "theme" {
            return self.apply_theme_setting(value.trim());
        }
        if matches!(key, "fullscreen" | "mouse_scroll" | "markdown_line_numbers") {
            return self.apply_tui_setting(key, value.trim());
        }

        let revision = self.wired.sync_live_settings(&mut self.cfg).await?;
        self.policy_mode = self.cfg.policy_mode;
        let (mut glob, edit) = self.settings_edit()?;
        let trimmed = value.trim();
        let msg = match key {
            "effort" => {
                let thinking = parse_thinking_spec(trimmed)?;
                let normalized = trimmed.to_ascii_lowercase();
                glob.effort = Some(normalized.clone());
                let (saved, write) = edit.field(key, None, &glob)?;
                let event = medal_app::settings::apply_thinking_checked(
                    &self.wired.handle,
                    thinking.clone(),
                    &mut self.cfg.thinking,
                    Some(write),
                    Some(revision),
                )
                .await?;
                self.publish_saved_config(saved);
                self.baseline_thinking = thinking;
                sink.render_event(&event)?;
                format!("Saved effort = {normalized}")
            }
            "policy_mode" => {
                if self.cfg.read_only {
                    return Err(CliError::Config(
                        "cannot change policy_mode under --sandbox read-only".to_owned(),
                    ));
                }
                let mode = parse_policy_mode(trimmed)?;
                let normalized = trimmed.to_ascii_lowercase().replace('_', "-");
                glob.policy_mode = Some(normalized.clone());
                let (saved, write) = edit.field(key, None, &glob)?;
                let events = Box::pin(self.commit_policy_mode(mode, Some(write), revision)).await?;
                self.publish_saved_config(saved);
                self.baseline_policy_mode = mode;
                for event in events {
                    sink.render_event(&event)?;
                }
                format!("Saved policy_mode = {normalized}")
            }
            "cache_ttl" => {
                let ttl = match trimmed.to_ascii_lowercase().as_str() {
                    "standard" => medal_core::CacheTtl::Standard,
                    "extended" => medal_core::CacheTtl::Extended,
                    other => {
                        return Err(CliError::Parse(format!(
                            "unknown cache_ttl '{other}'; expected standard or extended"
                        )));
                    }
                };
                let mut next = self.cfg.clone();
                next.cache_ttl = ttl;
                glob.cache_ttl = Some(ttl);
                Box::pin(self.save_runtime_setting(next, edit, key, &glob, revision)).await?;
                format!("Saved cache_ttl = {ttl:?}")
            }
            "sandbox" => {
                if self.cfg.read_only {
                    return Err(CliError::Config(
                        "cannot modify sandbox under --sandbox read-only".to_owned(),
                    ));
                }
                let enabled = parse_bool_setting(trimmed)?;
                if self.policy_mode == medal_protocol::PolicyMode::Yolo && enabled {
                    return Err(CliError::Config(
                        "cannot enable OS sandbox while in YOLO mode — run /yolo off first"
                            .to_owned(),
                    ));
                }
                let mut next = self.cfg.clone();
                next.sandbox_enabled = enabled;
                glob.sandbox = Some(enabled);
                Box::pin(self.save_runtime_setting(next, edit, key, &glob, revision)).await?;
                format!("Saved sandbox = {enabled}")
            }
            "load_project_memory" => {
                return Box::pin(self.save_memory_setting(trimmed, glob, edit, revision)).await;
            }
            other => {
                return self
                    .apply_numeric_or_endpoint_setting(other, trimmed, &mut glob, edit, revision)
                    .await;
            }
        };
        Ok(msg)
    }

    async fn save_memory_setting(
        &mut self,
        trimmed: &str,
        mut glob: FileConfig,
        edit: ConfigEdit,
        revision: medal_core::RuntimeRevision,
    ) -> Result<String, CliError> {
        let key = "load_project_memory";
        let enabled = parse_bool_setting(trimmed)?;
        glob.load_project_memory = Some(enabled);
        let (saved, write) = edit.field(key, None, &glob)?;
        let next =
            medal_bootstrap::reload::prepare_context_refresh(&self.cfg, self.policy_mode, enabled);
        let count = next.memory_files.len();
        let change = RuntimeChange::new(
            next,
            medal_app::ChangeKind::RestoreBranch,
            ProviderUpdate::Keep,
        )
        .with_prompt_refresh()
        .at_revision(revision)
        .with_write(write);
        Box::pin(self.apply_runtime(change, self.wiring_options())).await?;
        self.publish_saved_config(saved);
        self.publish_commands();
        Ok(format!(
            "Saved load_project_memory = {enabled} ({count} file(s))"
        ))
    }

    fn apply_theme_setting(&mut self, trimmed: &str) -> Result<String, CliError> {
        let preset = medal_tui::ThemePreset::parse(trimmed).ok_or_else(|| {
            CliError::Parse(format!(
                "unknown theme preset '{trimmed}'; expected auto, dark, light, high_contrast, or truecolor"
            ))
        })?;
        if self.cfg.ephemeral {
            self.cfg.tui.theme.preset = preset;
            self.cfg.tui_theme.preset = preset;
            return Ok(format!(
                "Switched theme to {} (--ephemeral: config.toml unchanged)",
                preset.label()
            ));
        }
        let mut glob = self.writable_global_config()?;
        let tui_entry = glob.tui.get_or_insert_with(Default::default);
        let theme_entry = tui_entry.theme.get_or_insert_with(Default::default);
        theme_entry.preset = preset;
        self.save_setting("tui", Some("theme"), &glob)?;
        self.cfg.tui.theme.preset = preset;
        self.cfg.tui_theme.preset = preset;
        Ok(format!("Saved tui.theme.preset = {}", preset.label()))
    }

    fn apply_tui_setting(&mut self, key: &str, trimmed: &str) -> Result<String, CliError> {
        let enabled = parse_bool_setting(trimmed)?;
        if self.cfg.ephemeral {
            match key {
                "fullscreen" => self.cfg.tui.fullscreen = enabled,
                "mouse_scroll" => self.cfg.tui.mouse_scroll = enabled,
                "markdown_line_numbers" => self.cfg.tui.markdown_line_numbers = enabled,
                other => return Err(CliError::Parse(format!("unknown setting '{other}'"))),
            }
            return Ok(format!(
                "Set tui.{key} = {enabled} (--ephemeral: config.toml unchanged)"
            ));
        }
        let mut glob = self.writable_global_config()?;
        let tui_entry = glob.tui.get_or_insert_with(Default::default);
        match key {
            "fullscreen" => tui_entry.fullscreen = Some(enabled),
            "mouse_scroll" => tui_entry.mouse_scroll = Some(enabled),
            "markdown_line_numbers" => tui_entry.markdown_line_numbers = Some(enabled),
            other => return Err(CliError::Parse(format!("unknown setting '{other}'"))),
        }
        self.save_setting("tui", Some(key), &glob)?;
        match key {
            "fullscreen" => self.cfg.tui.fullscreen = enabled,
            "mouse_scroll" => self.cfg.tui.mouse_scroll = enabled,
            "markdown_line_numbers" => self.cfg.tui.markdown_line_numbers = enabled,
            _ => {}
        }
        Ok(format!("Saved tui.{key} = {enabled}"))
    }

    async fn apply_numeric_or_endpoint_setting(
        &mut self,
        key: &str,
        trimmed: &str,
        glob: &mut FileConfig,
        edit: ConfigEdit,
        revision: medal_core::RuntimeRevision,
    ) -> Result<String, CliError> {
        let msg = match key {
            "max_tokens" => {
                let raw_val = trimmed.parse::<u32>().map_err(|_| {
                    CliError::Parse("max_tokens must be a positive integer".to_owned())
                })?;
                let cap_max_out = u32::try_from(
                    self.cfg
                        .catalog_entry
                        .capabilities
                        .max_output_tokens
                        .min(u64::from(u32::MAX)),
                )
                .unwrap_or(32_768);
                let clamped = raw_val.clamp(128, cap_max_out.max(128));
                let mut next = self.cfg.clone();
                next.max_tokens = clamped;
                glob.max_tokens = Some(clamped);
                Box::pin(self.save_runtime_setting(next, edit, key, glob, revision)).await?;
                format!("Saved max_tokens = {clamped}")
            }
            "max_turn_steps" => {
                let raw_val = trimmed.parse::<usize>().map_err(|_| {
                    CliError::Parse(
                        "max_turn_steps must be a non-negative integer (0 = unlimited)".to_owned(),
                    )
                })?;
                let effective = (raw_val > 0).then(|| raw_val.clamp(1, 256));
                let mut next = self.cfg.clone();
                next.max_turn_steps = effective;
                glob.max_turn_steps = Some(effective.unwrap_or(0));
                Box::pin(self.save_runtime_setting(next, edit, key, glob, revision)).await?;
                match effective {
                    Some(limit) => format!("Saved max_turn_steps = {limit}"),
                    None => "Saved max_turn_steps = unlimited (0)".to_owned(),
                }
            }
            "base_url" => {
                let new_url = medal_app::auth::validate_http_url(Some(trimmed))?;
                glob.base_url.clone_from(&new_url);
                let (next_glob, next_proj) = if self.cfg.explicit_config_path.is_some() {
                    (self.global_cfg.as_ref(), Some(&*glob))
                } else {
                    (Some(&*glob), self.project_cfg.as_ref())
                };
                let preserved_effort = self.cfg.thinking.effort;
                let mut next = resolve_live_target(
                    &self.cfg,
                    next_glob,
                    next_proj,
                    &self.catalog,
                    Some(&self.cfg.catalog_entry.provider_id),
                    &self.cfg.catalog_entry.model_id,
                    preserved_effort,
                    &self.auth_store,
                    |k| std::env::var(k).ok(),
                )?;
                if self.cfg.thinking.mode == medal_core::ThinkingMode::Disabled {
                    next.thinking = ThinkingConfig::disabled();
                }
                Box::pin(self.save_runtime_setting(next, edit, key, glob, revision)).await?;
                format!(
                    "Saved base_url = {}",
                    new_url.as_deref().unwrap_or("(default)")
                )
            }
            other => return Err(CliError::Parse(format!("unknown setting '{other}'"))),
        };
        Ok(msg)
    }

    pub(super) async fn session_approver<S: CommandSink>(
        &mut self,
        name: Option<&str>,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        if let Some(name) = name {
            medal_bootstrap::settings::set_session_approver(
                &mut self.wired,
                &mut self.cfg,
                &self.catalog,
                name,
            )
            .await?;
            self.policy_mode = self.cfg.policy_mode;
        }
        let settings = &self.cfg.approval;
        let names = std::iter::once("human")
            .chain(settings.providers.keys().map(String::as_str))
            .collect::<Vec<_>>()
            .join(", ");
        renderer.write_notice(&format!(
            "Approver: {} · timeout {}s · available: {names} (tip: /approver test <name>)",
            settings.provider, settings.timeout_secs
        ))?;
        Ok(())
    }

    pub(crate) async fn set_default_approver(
        &mut self,
        name: &str,
        profile: Option<crate::reviewer::Reviewer>,
    ) -> Result<(), CliError> {
        let mut store = ConfigStore {
            global_config_path: &self.global_config_path,
            global_cfg: &mut self.global_cfg,
            project_cfg: &mut self.project_cfg,
            startup_issues: &self.startup_issues,
        };
        set_default_approver(
            &mut self.wired,
            &mut self.cfg,
            &self.catalog,
            &mut store,
            name,
            profile,
        )
        .await?;
        self.policy_mode = self.cfg.policy_mode;
        Ok(())
    }
}
