use super::{
    AuthStore, CliError, FileConfig, ModelCatalog, PolicyMode, ResumeConfig, SandboxPreferences,
    SessionController, StartupIssue, ThinkingConfig, TuiPreferences, default_trusted_projects_path,
    load_auth_store_lenient, load_project_config_with_trust, load_toml_file_lenient,
    parse_thinking_spec, record_project_config_trust_at, resolve_live_target,
    revoke_project_config_trust_at,
};
use crate::wiring::{ProviderUpdate, RuntimeChange, SessionWiringOptions};

impl SessionController {
    /// 从磁盘重新加载全局配置、`auth.json`、（可选）信任的 `.medal.toml`、记忆与自定义命令。
    #[allow(clippy::too_many_lines)]
    pub async fn reload_from_disk(
        &mut self,
        trust_project: Option<bool>,
    ) -> Result<String, CliError> {
        let mut issues = Vec::new();
        let (glob, glob_err) =
            if self.cfg.explicit_config_path.is_none() && self.global_config_path.is_absolute() {
                load_toml_file_lenient(&self.global_config_path)
            } else {
                (None, None)
            };
        let has_glob_err = glob_err.is_some();
        if let Some(err) = glob_err {
            issues.push(StartupIssue::InvalidGlobalConfig {
                path: self.global_config_path.clone(),
                error: err,
            });
        }
        let (auth, auth_err) = load_auth_store_lenient(&self.auth_path);
        if let Some(err) = auth_err {
            issues.push(StartupIssue::InvalidAuthFile {
                path: self.auth_path.clone(),
                error: err,
            });
        }
        if self.cfg.cache_path.is_absolute()
            && self.cfg.cache_path.is_file()
            && std::fs::read_to_string(&self.cfg.cache_path)
                .ok()
                .and_then(|raw| ModelCatalog::from_models_dev_json(&raw).ok())
                .is_none()
        {
            issues.push(StartupIssue::CorruptedCatalogCache {
                path: self.cfg.cache_path.clone(),
                error: "invalid models.dev cache JSON".to_owned(),
            });
        }

        let mut next_explicit_cli_trust = self.cfg.explicit_cli_trust_project_config;
        let mut pending_trust_bytes: Option<Vec<u8>> = None;
        let mut pending_revoke_trust = false;
        let (next_proj, next_trust) = if self.cfg.explicit_config_path.is_some() {
            if trust_project == Some(true) || self.cfg.trust_project_config {
                return Err(CliError::Config(
                    "cannot trust workspace config with --config".into(),
                ));
            }
            (Some(self.config_for_edit()?), false)
        } else {
            match trust_project {
                Some(true) => {
                    // 先解析与校验，待运行时确认提交后再落盘 trusted_projects.json。
                    let proj_path = self.cfg.workspace_root.join(".medal.toml");
                    pending_trust_bytes = std::fs::read(&proj_path).ok();
                    load_project_config_with_trust(
                        &self.cfg.workspace_root,
                        &self.cfg.medal_home,
                        true,
                        false,
                    )?
                }
                Some(false) => {
                    next_explicit_cli_trust = false;
                    pending_revoke_trust = true;
                    (None, false)
                }
                None => {
                    let allow_explicit = self.cfg.explicit_cli_trust_project_config;
                    load_project_config_with_trust(
                        &self.cfg.workspace_root,
                        &self.cfg.medal_home,
                        allow_explicit,
                        false,
                    )?
                }
            }
        };

        // 先构造并安装完整快照。若沙箱或配置校验失败，界面不能提前显示为已撤销信任。
        let mut current = self.cfg.clone();
        current.trust_project_config = next_trust;
        current.explicit_cli_trust_project_config = next_explicit_cli_trust;
        let mut next_cfg = resolve_live_target(
            &current,
            glob.as_ref(),
            next_proj.as_ref(),
            &self.catalog,
            Some(&current.catalog_entry.provider_id),
            &current.catalog_entry.model_id,
            current.thinking.effort,
            &auth,
            |k| std::env::var(k).ok(),
        )?;
        if current.thinking.mode == medal_core::ThinkingMode::Disabled {
            next_cfg.thinking = ThinkingConfig::disabled();
        }
        let empty = FileConfig::default();
        let g = glob.as_ref().unwrap_or(&empty);
        let p = next_proj.as_ref().unwrap_or(&empty);
        let (mode, rules) = current.security.policy(p, g)?;
        next_cfg.policy_rules = rules;
        let trust_changed = next_trust != self.cfg.trust_project_config;
        if trust_changed {
            if mode == PolicyMode::Yolo && !self.yolo_confirmed {
                // 信任 `.medal.toml` 时绝不静默跳过首次 YOLO 确认并关闭 OS 沙箱
                next_cfg.policy_mode = PolicyMode::Standard;
                next_cfg.config_warnings.push(
                    "project config requests policy_mode = \"yolo\", which was clamped to 'standard' (run /yolo to confirm disabling the OS sandbox)"
                        .to_owned(),
                );
            } else if mode == PolicyMode::Yolo && current.security.sandbox == Some(true) {
                next_cfg.policy_mode = PolicyMode::Standard;
                next_cfg.config_warnings.push(
                    "project config requests policy_mode = \"yolo\", which conflicts with CLI --sandbox/--full-auto and was clamped to 'standard'"
                        .to_owned(),
                );
            } else {
                next_cfg.policy_mode = mode;
            }
        }
        next_cfg.sandbox_enabled = if next_cfg.policy_mode == PolicyMode::Yolo && !current.read_only
        {
            false
        } else {
            current.security.sandbox_enabled(p, g)
        };
        if let Some(ttl) = p.cache_ttl.or(g.cache_ttl) {
            next_cfg.cache_ttl = ttl;
        }
        next_cfg.max_turn_steps = current.security.max_turn_steps(p, g);
        next_cfg.max_subagent_steps = p
            .max_subagent_steps
            .or(g.max_subagent_steps)
            .filter(|&n| n > 0);
        next_cfg.max_turn_duration_secs = p
            .max_turn_duration_secs
            .or(g.max_turn_duration_secs)
            .filter(|&n| n > 0);
        next_cfg.subagent_timeout_secs = match p.subagent_timeout_secs.or(g.subagent_timeout_secs) {
            Some(0) => None,
            Some(secs) => Some(secs),
            None => Some(600),
        };
        next_cfg.max_provider_retries = p
            .max_provider_retries
            .or(g.max_provider_retries)
            .unwrap_or(5);
        next_cfg.max_token_continuations = p
            .max_token_continuations
            .or(g.max_token_continuations)
            .unwrap_or(3);
        next_cfg.max_todo_closure_nudges = p
            .max_todo_closure_nudges
            .or(g.max_todo_closure_nudges)
            .unwrap_or(2);
        next_cfg.doom_loop_warn_threshold = p
            .doom_loop_warn_threshold
            .or(g.doom_loop_warn_threshold)
            .unwrap_or(3);
        next_cfg.doom_loop_break_threshold = p
            .doom_loop_break_threshold
            .or(g.doom_loop_break_threshold)
            .unwrap_or(5);
        next_cfg.max_consecutive_error_steps = p
            .max_consecutive_error_steps
            .or(g.max_consecutive_error_steps)
            .unwrap_or(8);
        next_cfg.synthesize_on_max_steps = p
            .synthesize_on_max_steps
            .or(g.synthesize_on_max_steps)
            .unwrap_or(true);
        next_cfg.strict_read_before_edit = p
            .strict_read_before_edit
            .or(g.strict_read_before_edit)
            .unwrap_or(true);
        next_cfg.load_skills =
            !current.security.no_skills && p.load_skills.or(g.load_skills).unwrap_or(true);
        next_cfg.resume = ResumeConfig::merge(p.resume.as_ref(), g.resume.as_ref());
        next_cfg.sandbox_prefs = SandboxPreferences::merge(
            current.read_only,
            p.sandbox_policy.as_ref(),
            g.sandbox_policy.as_ref(),
        );
        next_cfg.tui =
            TuiPreferences::merge(current.security.fullscreen, p.tui.as_ref(), g.tui.as_ref());
        next_cfg.tui_theme = next_cfg.tui.theme.clone();
        next_cfg.tui_expand = next_cfg.tui.expand.clone();
        next_cfg.show_live_thinking = next_cfg.tui.show_live_thinking;
        let reloaded_baseline_thinking = if current.explicit_cli_effort {
            self.baseline_thinking.clone()
        } else if let Some(raw) = p.effort.as_deref().or(g.effort.as_deref()) {
            parse_thinking_spec(raw)?
        } else if !next_cfg.catalog_entry.capabilities.supports_thinking {
            ThinkingConfig::disabled()
        } else {
            let default_effort = if next_cfg.catalog_entry.model_id == "claude-opus-5-6" {
                medal_core::ReasoningEffort::High
            } else {
                medal_core::ReasoningEffort::Medium
            };
            ThinkingConfig::adaptive(default_effort)
        };
        let mut config_warnings = glob
            .as_ref()
            .map(|cfg_g| cfg_g.unknown_key_warnings.clone())
            .unwrap_or_default();
        if let Some(cfg_p) = next_proj.as_ref() {
            config_warnings.extend(cfg_p.unknown_key_warnings.iter().cloned());
        }
        next_cfg.config_warnings = config_warnings;
        let candidate_catalog = self.candidate_catalog_for_reload(&next_cfg, &auth);
        if self.cfg.explicit_config_path.is_none() && has_glob_err {
            next_cfg.approval = self.cfg.approval.clone();
            next_cfg.config_warnings.push(
                "kept active approval configuration because global config.toml could not be parsed"
                    .to_owned(),
            );
        } else {
            let trusted_for_approval = if self.cfg.explicit_config_path.is_some() {
                p
            } else {
                g
            };
            let mut next_approval = trusted_for_approval.approval.clone().unwrap_or_default();
            if let Some(ref cli_approver) = self.cfg.explicit_cli_approver {
                next_approval.provider.clone_from(cli_approver);
            }
            if next_approval.provider != "human"
                && (!next_cfg.sandbox_enabled
                    || matches!(
                        next_cfg.policy_mode,
                        PolicyMode::Yolo | PolicyMode::BypassApprovals
                    ))
            {
                if self.cfg.approval.provider == "human" {
                    next_cfg.config_warnings.push(format!(
                        "reloaded default approver '{}' conflicts with current mode/sandbox and remains disabled (human)",
                        next_approval.provider
                    ));
                    next_approval.provider = "human".into();
                } else {
                    return Err(CliError::Config(
                        "switch to /approver human before disabling isolation or approvals".into(),
                    ));
                }
            }
            next_cfg.approval = next_approval;
        }
        let candidate_opts = SessionWiringOptions {
            interactive: self.wired.is_interactive(),
            auto_title: self.wired.is_auto_title_enabled(),
            catalog: Some(candidate_catalog),
            auth_store: Some(auth.clone()),
            global_cfg: glob.clone(),
            project_cfg: next_proj.clone(),
        };
        if let Some(enabled) = self.pending_memory_reload {
            next_cfg.load_project_memory = enabled;
        }
        medal_bootstrap::prompt::refresh_context(&mut next_cfg);
        let change = RuntimeChange::new(
            next_cfg,
            medal_app::ChangeKind::Reload,
            ProviderUpdate::AllowPlaceholder,
        )
        .with_prompt_refresh();
        Box::pin(self.apply_runtime(change, candidate_opts)).await?;
        if !self.cfg.ephemeral && self.cfg.medal_home.is_absolute() {
            let store_path = default_trusted_projects_path(&self.cfg.medal_home);
            if let Some(raw_bytes) = pending_trust_bytes
                && let Err(err) = record_project_config_trust_at(
                    &store_path,
                    &self.cfg.workspace_root,
                    &raw_bytes,
                )
            {
                tracing::warn!(%err, path = %store_path.display(), "failed to persist project config trust");
            } else if pending_revoke_trust
                && let Err(err) =
                    revoke_project_config_trust_at(&store_path, &self.cfg.workspace_root)
            {
                tracing::warn!(%err, path = %store_path.display(), "failed to revoke project config trust");
            }
        }
        self.baseline_policy_mode = mode;
        self.baseline_thinking = reloaded_baseline_thinking;
        if trust_changed {
            self.previous_non_plan_mode = (mode != PolicyMode::Plan).then_some(mode);
        }
        self.apply_reloaded_disk_state(glob, next_proj, auth, issues);
        self.publish_commands();
        let mem_count = self.cfg.memory_files.len();
        Ok(format!(
            "reloaded config, auth, {mem_count} memory file(s), and {} skill(s) (trust_project={next_trust})",
            self.cfg.skills.len()
        ))
    }

    fn apply_reloaded_disk_state(
        &mut self,
        glob: Option<FileConfig>,
        next_proj: Option<FileConfig>,
        auth: AuthStore,
        issues: Vec<StartupIssue>,
    ) {
        self.global_cfg = glob;
        self.project_cfg = next_proj;
        self.auth_store = auth;
        self.startup_issues = issues;
        self.discovery_versions.invalidate_all();
        self.prune_stale_discoveries();
        self.refresh_completion_snapshot();
    }
}
