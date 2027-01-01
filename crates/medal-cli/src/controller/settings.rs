use super::{
    CliError, FileConfig, PolicyRule, SandboxPolicyUpdate, SandboxPreferences, SessionController,
    StartupIssue, ThinkingConfig, parse_bool_setting, parse_policy_mode, parse_thinking_spec,
    persist_tui_setting_show_live_thinking, resolve_live_target, select_rule, unique_rule_id,
};
use crate::render::CommandSink;

impl SessionController {
    pub(super) fn writable_global_config(&self) -> Result<FileConfig, CliError> {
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
        self.config_for_edit()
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
    pub async fn add_permission_rule(&mut self, mut rule: PolicyRule) -> Result<String, CliError> {
        if self.cfg.ephemeral {
            rule.id = unique_rule_id(&rule.id, &self.cfg.policy_rules);
            let rule_id = rule.id.clone();
            let mut next_cfg = self.cfg.clone();
            next_cfg.policy_mode = self.policy_mode;
            next_cfg.policy_rules.push(rule);
            self.reconfigure_live(next_cfg).await?;
            return Ok(format!(
                "added permission rule '{rule_id}' live (--ephemeral: not written to config.toml)"
            ));
        }

        let mut target_cfg = self.writable_global_config()?;
        let mut existing_ids: Vec<PolicyRule> = target_cfg.policy_rules.clone();
        existing_ids.extend(self.cfg.policy_rules.iter().cloned());
        rule.id = unique_rule_id(&rule.id, &existing_ids);
        let rule_id = rule.id.clone();
        target_cfg.policy_rules.push(rule);

        let mut next_cfg = self.cfg.clone();
        next_cfg.policy_mode = self.policy_mode;
        next_cfg.policy_rules = self.merged_policy_rules_with(&target_cfg);
        self.reconfigure_live(next_cfg).await?;
        self.save_setting("policy_rules", None, &target_cfg)?;
        Ok(format!(
            "added permission rule '{rule_id}' and saved to {}",
            self.settings_path().display()
        ))
    }

    /// 按 1-based 序号或规则 ID 移除一条用户权限规则、持久化到 `config.toml` 并立即热更新策略引擎。
    pub async fn remove_permission_rule(&mut self, selector: &str) -> Result<String, CliError> {
        let target_rule = select_rule(&self.cfg.policy_rules, selector)?;
        if self.cfg.ephemeral {
            let mut next_cfg = self.cfg.clone();
            next_cfg.policy_mode = self.policy_mode;
            if let Some(pos) = next_cfg
                .policy_rules
                .iter()
                .position(|r| r.id == target_rule.id)
            {
                next_cfg.policy_rules.remove(pos);
            }
            self.reconfigure_live(next_cfg).await?;
            return Ok(format!(
                "removed permission rule '{}' live (--ephemeral: config.toml unchanged)",
                target_rule.id
            ));
        }

        let mut target_cfg = self.writable_global_config()?;
        let Some(pos) = target_cfg
            .policy_rules
            .iter()
            .position(|r| r.id == target_rule.id)
        else {
            return Err(CliError::Config(format!(
                "permission rule '{}' is defined in project .medal.toml, not in {}",
                target_rule.id,
                self.settings_path().display()
            )));
        };
        target_cfg.policy_rules.remove(pos);

        let mut next_cfg = self.cfg.clone();
        next_cfg.policy_mode = self.policy_mode;
        next_cfg.policy_rules = self.merged_policy_rules_with(&target_cfg);
        self.reconfigure_live(next_cfg).await?;
        self.save_setting("policy_rules", None, &target_cfg)?;
        Ok(format!(
            "removed permission rule '{}' and updated {}",
            target_rule.id,
            self.settings_path().display()
        ))
    }

    /// 在当前会话内实时更新 OS 沙箱细粒度策略（`/sandbox ...`），不静默削弱全局 `config.toml`。
    #[allow(clippy::too_many_lines)]
    pub async fn apply_sandbox_policy_update(
        &mut self,
        update: SandboxPolicyUpdate,
    ) -> Result<String, CliError> {
        let mut next = self.cfg.clone();
        next.policy_mode = self.policy_mode;
        let msg = match update {
            SandboxPolicyUpdate::SetGitWrite(enabled) => {
                if self.cfg.read_only && enabled {
                    return Err(CliError::Config(
                        "cannot enable .git writes under --sandbox read-only".to_owned(),
                    ));
                }
                next.sandbox_prefs.allow_git_write = enabled;
                if enabled {
                    "enabled .git writes for this session (hooks/config remain locked; configure [sandbox_policy].allow_git_write to persist)".to_owned()
                } else {
                    "locked .git read-only for this session".to_owned()
                }
            }
            SandboxPolicyUpdate::AllowWrite(raw_path) => {
                if self.cfg.read_only {
                    return Err(CliError::Config(
                        "cannot add writable paths under --sandbox read-only".to_owned(),
                    ));
                }
                let normalized = medal_sandbox::normalize_extra_writable_path(
                    &raw_path,
                    &self.cfg.workspace_root,
                )
                .ok_or_else(|| {
                    CliError::Config(format!(
                        "refusing unsafe writable path '{}' (must not be '/', $HOME, or an ancestor of $HOME)",
                        raw_path.display()
                    ))
                })?;
                if crate::reviewer::exposes_active_reviewer(&self.cfg, &normalized) {
                    return Err(CliError::Config(format!(
                        "refusing to allow sandbox writes to '{}' while active approver '{}' resides under it (switch to /approver human first)",
                        normalized.display(),
                        self.cfg.approval.provider
                    )));
                }
                if !self.cfg.ephemeral {
                    let sess_canon = self
                        .cfg
                        .session_dir
                        .canonicalize()
                        .unwrap_or_else(|_| self.cfg.session_dir.clone());
                    let norm_canon = normalized
                        .canonicalize()
                        .unwrap_or_else(|_| normalized.clone());
                    if sess_canon.starts_with(&norm_canon)
                        || self.cfg.session_dir.starts_with(&normalized)
                    {
                        return Err(CliError::Config(format!(
                            "refusing to allow sandbox writes to '{}' because it contains session storage '{}'",
                            normalized.display(),
                            self.cfg.session_dir.display()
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
                format!(
                    "allowed sandbox writes to '{}' for this session (add to [sandbox_policy].extra_writable_paths to persist)",
                    normalized.display()
                )
            }
            SandboxPolicyUpdate::AllowRead(raw_path) => {
                let expanded =
                    medal_sandbox::expand_allow_read_paths(&raw_path, &self.cfg.workspace_root);
                let Some(primary) = expanded.into_iter().next() else {
                    return Err(CliError::Config(format!(
                        "refusing unsafe allow-read path '{}' (must not be '/', $HOME, or an ancestor of $HOME)",
                        raw_path.display()
                    )));
                };
                if !next.sandbox_prefs.allow_read_paths.contains(&primary) {
                    next.sandbox_prefs.allow_read_paths.push(primary.clone());
                }
                format!(
                    "exempted '{}' from sandbox secret read-deny for this session (add to [sandbox_policy].allow_read_paths to persist)",
                    primary.display()
                )
            }
            SandboxPolicyUpdate::AllowSocket(raw_path) => {
                if self.cfg.read_only {
                    return Err(CliError::Config(
                        "cannot allow host Unix sockets under --sandbox read-only".to_owned(),
                    ));
                }
                let expanded =
                    medal_sandbox::expand_host_socket_paths(&raw_path, &self.cfg.workspace_root);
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
                format!(
                    "warning: allowed host Unix socket '{display_path}' for this session (host daemons like docker.sock can bypass sandbox boundaries; add to [sandbox_policy].allow_unix_sockets to persist)"
                )
            }
            SandboxPolicyUpdate::Reset => {
                let trusted_proj = (self.cfg.trust_project_config
                    || self.cfg.explicit_config_path.is_some())
                .then_some(self.project_cfg.as_ref())
                .flatten()
                .and_then(|p| p.sandbox_policy.as_ref());
                let glob = self
                    .global_cfg
                    .as_ref()
                    .and_then(|g| g.sandbox_policy.as_ref());
                next.sandbox_prefs =
                    SandboxPreferences::merge(self.cfg.read_only, trusted_proj, glob);
                "reset session sandbox policy overrides back to config defaults".to_owned()
            }
        };

        self.reconfigure_live(next).await?;
        self.refresh_default_prompt_live().await;
        Ok(msg)
    }

    fn merged_policy_rules_with(&self, edited: &FileConfig) -> Vec<PolicyRule> {
        let (glob, proj) = if self.cfg.explicit_config_path.is_some() {
            (self.global_cfg.as_ref(), Some(edited))
        } else {
            (Some(edited), self.project_cfg.as_ref())
        };
        let mut rules = glob.map(|g| g.policy_rules.clone()).unwrap_or_default();
        if (self.cfg.trust_project_config || self.cfg.explicit_config_path.is_some())
            && let Some(proj) = proj
        {
            rules.extend(proj.policy_rules.iter().cloned());
        }
        rules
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

        let mut glob = self.writable_global_config()?;
        let trimmed = value.trim();
        let msg = match key {
            "effort" => {
                let thinking = parse_thinking_spec(trimmed)?;
                self.set_thinking_live(thinking.clone(), sink).await?;
                let normalized = trimmed.to_ascii_lowercase();
                glob.effort = Some(normalized.clone());
                self.save_setting(key, None, &glob)?;
                self.baseline_thinking = thinking;
                format!("Saved effort = {normalized}")
            }
            "policy_mode" => {
                if self.cfg.read_only {
                    return Err(CliError::Config(
                        "cannot change policy_mode under --sandbox read-only".to_owned(),
                    ));
                }
                let mode = parse_policy_mode(trimmed)?;
                self.set_policy_mode_live(mode, sink).await?;
                let normalized = trimmed.to_ascii_lowercase().replace('_', "-");
                glob.policy_mode = Some(normalized.clone());
                self.save_setting(key, None, &glob)?;
                self.baseline_policy_mode = mode;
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
                self.reconfigure_live(next).await?;
                glob.cache_ttl = Some(ttl);
                self.save_setting(key, None, &glob)?;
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
                self.reconfigure_live(next).await?;
                glob.sandbox = Some(enabled);
                self.save_setting(key, None, &glob)?;
                self.refresh_default_prompt_live().await;
                format!("Saved sandbox = {enabled}")
            }
            "load_project_memory" => {
                let enabled = parse_bool_setting(trimmed)?;
                glob.load_project_memory = Some(enabled);
                self.save_setting(key, None, &glob)?;
                self.cfg.load_project_memory = enabled;
                let (count, _) = self.reload_memory().await;
                format!("Saved load_project_memory = {enabled} ({count} file(s))")
            }
            other => {
                return self
                    .apply_numeric_or_endpoint_setting(other, trimmed, &mut glob)
                    .await;
            }
        };
        Ok(msg)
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
                self.reconfigure_live(next).await?;
                glob.max_tokens = Some(clamped);
                self.save_setting(key, None, glob)?;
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
                self.reconfigure_live(next).await?;
                glob.max_turn_steps = Some(effective.unwrap_or(0));
                self.save_setting(key, None, glob)?;
                match effective {
                    Some(limit) => format!("Saved max_turn_steps = {limit}"),
                    None => "Saved max_turn_steps = unlimited (0)".to_owned(),
                }
            }
            "base_url" => {
                let new_url = (!trimmed.is_empty()).then(|| trimmed.to_owned());
                if let Some(ref u) = new_url
                    && !u.starts_with("http://")
                    && !u.starts_with("https://")
                {
                    return Err(CliError::Parse(
                        "base_url must start with http:// or https://".to_owned(),
                    ));
                }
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
                self.reconfigure_live(next).await?;
                self.save_setting(key, None, glob)?;
                format!(
                    "Saved base_url = {}",
                    new_url.as_deref().unwrap_or("(default)")
                )
            }
            other => return Err(CliError::Parse(format!("unknown setting '{other}'"))),
        };
        Ok(msg)
    }
}

impl SessionController {
    pub(crate) async fn set_default_approver(
        &mut self,
        name: &str,
        profile: Option<crate::reviewer::Reviewer>,
    ) -> Result<(), CliError> {
        let mut next = self.cfg.clone();
        name.clone_into(&mut next.approval.provider);
        if let Some(choice) = &profile {
            next.approval.providers.insert(name.into(), choice.clone());
        }
        let router = crate::reviewer::build(&next, Some(&self.catalog), name)?;
        if !next.ephemeral {
            self.writable_global_config()?;
        }
        self.wired.handle.set_reviewer(router).await?;
        self.cfg.approval = next.approval;
        self.cfg.explicit_cli_approver = None;
        if next.ephemeral {
            return Ok(());
        }
        let saved = crate::config::save_approver(self.settings_path(), name, profile.as_ref())
            .map_err(|e| {
                CliError::Config(format!(
                    "Approver {name} active for this session, but saving failed: {e}"
                ))
            })?;
        if self.cfg.explicit_config_path.is_some() {
            self.project_cfg = Some(saved);
        } else {
            self.global_cfg = Some(saved);
        }
        Ok(())
    }
}
