//! 磁盘配置与项目信任热重载的 CLI 适配入口；核心逻辑委托给 `medal-bootstrap::reload`。
use super::{AuthStore, CliError, FileConfig, PolicyMode, SessionController, StartupIssue};
use medal_bootstrap::reload::{ReloadProviderPolicy, ReloadRequest, reload_from_disk};

impl SessionController {
    /// 从磁盘重新加载全局配置、`auth.json`、（可选）信任的 `.medal.toml`、记忆与自定义命令。
    pub async fn reload_from_disk(
        &mut self,
        trust_project: Option<bool>,
    ) -> Result<String, CliError> {
        let live_thinking = self.cfg.thinking.clone();
        let request = ReloadRequest {
            global_config_path: &self.global_config_path,
            auth_path: &self.auth_path,
            trust_project,
            live_policy_mode: self.policy_mode,
            live_thinking: &live_thinking,
            yolo_confirmed: self.yolo_confirmed,
            baseline_thinking: &self.baseline_thinking,
            pending_memory_reload: self.pending_memory_reload,
            provider_policy: ReloadProviderPolicy::AllowPlaceholder,
        };
        let discoveries = &self.discoveries;
        let reloaded = Box::pin(reload_from_disk(
            &mut self.wired,
            &mut self.cfg,
            &self.catalog,
            request,
            |next_cfg, next_auth| Self::build_candidate_catalog(discoveries, next_cfg, next_auth),
        ))
        .await?;

        self.policy_mode = self.cfg.policy_mode;
        if let Some(ready) = reloaded.provider_ready {
            self.provider_ready = ready;
        }
        self.baseline_policy_mode = reloaded.baseline_policy_mode;
        self.baseline_thinking = reloaded.baseline_thinking;
        if reloaded.trust_changed {
            self.previous_non_plan_mode = (reloaded.baseline_policy_mode != PolicyMode::Plan)
                .then_some(reloaded.baseline_policy_mode);
        }
        self.apply_reloaded_disk_state(
            reloaded.global_cfg,
            reloaded.project_cfg,
            reloaded.auth_store,
            reloaded.report.issues,
        );
        self.publish_commands();
        Ok(format!(
            "reloaded config, auth, {} memory file(s), and {} skill(s) (trust_project={})",
            reloaded.report.memory_files, reloaded.report.skills, reloaded.report.trust_project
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
