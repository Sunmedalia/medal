//! REPL 与 TUI 共享会话控制器。业务提交交给 medal-app，适配器和终端由 CLI 装配。

use medal_app::permissions::{select_rule, unique_rule_id};
mod accounts;
mod catalog;
mod lifecycle;
mod reconfigure;
mod reload;
mod settings;

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use medal_core::{CoreError, PolicyRule};
use medal_protocol::{PolicyMode, SessionId, ThinkingConfig};
use medal_provider::{CatalogModelEntry, ModelCatalog, UnconfiguredProvider, WireProtocol};
use medal_store::JsonlSessionStore;

use crate::auth::{
    AuthStore, StoredCredential, default_auth_path, load_auth_store_lenient, normalize_provider_id,
    save_auth_store,
};
use crate::catalog_cache::{load_merged_catalog, sync_models_dev_cache};
use crate::commands::builtin::collect_doctor_report_async;
use crate::commands::{
    CommandAction, CommandExecContext, SandboxPolicyUpdate, SlashCommandRegistry, YoloCommand,
    discover_custom_commands,
};
use crate::config::{
    ApiKeySource, CustomModelConfig, FileConfig, ResolvedConfig, ResumeConfig, SandboxPreferences,
    TuiPreferences, default_trusted_projects_path, edit_config_field, edit_config_fields,
    load_project_config_with_trust, load_toml_file, load_toml_file_lenient, parse_policy_mode,
    parse_thinking_spec, persist_tui_setting_show_live_thinking, record_project_config_trust_at,
    resolve_live_target, revoke_project_config_trust_at,
};
use crate::doctor::{StartupIssue, collect_diagnostics_async, execute_local_repair};
use crate::editor::{CompletionSnapshot, SharedCompletionState};
use crate::error::CliError;
use crate::memory::{compose_system_prompt_with_skills, discover_memory_files};
use crate::prompt::compose_default_base_prompt_with_prefs;
use crate::render::{CommandSink, format_policy_mode};
use crate::skills::discover_skills;
use crate::wiring::{WiredSession, build_provider_with_shared_client, skill_records_from_skills};

/// 交互会话的统一前端无关控制器。
pub struct SessionController {
    /// 活跃会话运行句柄与下行事件流。
    pub wired: WiredSession,
    /// 当前解析后的生效配置（随 `/model`、`/memory` 动态同步）。
    pub cfg: ResolvedConfig,
    /// 全局配置文件快照（供运行中切换模型时重新解析端点与密钥）。
    pub global_cfg: Option<FileConfig>,
    /// 项目配置文件快照。
    pub project_cfg: Option<FileConfig>,
    /// 合并后的模型目录。
    pub catalog: ModelCatalog,
    /// 当前会话的网关目录。刷新 models.dev 后按原始字段重新应用。
    discoveries: std::collections::BTreeMap<String, medal_provider::ProbeResult>,
    /// 按提供商递增的模型发现防陈旧世代号（每次变更/注销凭据或重载配置时递增）。
    discovery_versions: medal_app::discovery::DiscoveryVersions,
    /// 统一切入并调度所有内建与自定义斜杠命令的注册表。
    pub registry: SlashCommandRegistry,
    /// 当前运行期实时策略模式。
    pub policy_mode: PolicyMode,
    /// 切入 `Plan` 前记住的非规划模式（便于 `/plan off` 精准恢复）。
    pub previous_non_plan_mode: Option<PolicyMode>,
    /// 本会话是否已完成首次开启真 YOLO 模式的显式确认（CLI `--yolo` 启动默认已确认）。
    pub yolo_confirmed: bool,
    /// 进入真 YOLO 模式前的 OS 沙箱开关状态（退出 YOLO 时恢复）。
    sandbox_before_yolo: Option<bool>,
    /// 进入真 YOLO 模式前的策略模式（`/yolo off` 或再次 `/yolo` 时恢复）。
    mode_before_yolo: Option<PolicyMode>,
    /// 启动或最近一次 `/reload` 解析的基线策略模式（切换至未记录模式的旧会话时作为干净回退）。
    baseline_policy_mode: PolicyMode,
    /// 启动或最近一次 `/reload` 解析的基线思考配置（切换至未记录思考的旧会话时作为干净回退）。
    baseline_thinking: ThinkingConfig,
    /// 与终端补全器共享的线程安全状态快照。
    pub completion: SharedCompletionState,
    /// 每次 `/new` 或 `/resume` 切换底层会话实例时递增的代际号（供 TUI 精确识别同 ID 重载）。
    pub session_generation: u64,
    /// `~/.medal/auth.json` 持久化凭据存储快照。
    pub auth_store: AuthStore,
    /// `auth.json` 磁盘路径。
    pub auth_path: PathBuf,
    /// 全局 `config.toml` 磁盘路径。
    pub global_config_path: PathBuf,
    /// 当前活跃模型的 Provider 凭据与端点是否已就绪（无密钥启动 TUI 时为 `false`）。
    pub provider_ready: bool,
    /// 启动期检测到的配置文件/缓存异常列表（供 `/doctor` 展示与一键修复）。
    pub startup_issues: Vec<StartupIssue>,
}

impl std::fmt::Debug for SessionController {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionController")
            .field("session_id", &self.wired.session_id)
            .field("model_id", &self.cfg.model_id)
            .field("policy_mode", &self.policy_mode)
            .finish_non_exhaustive()
    }
}

impl SessionController {
    /// 使用启动完毕的 [`WiredSession`] 与解析配置构建会话控制器。
    pub fn new(
        wired: WiredSession,
        cfg: ResolvedConfig,
        global_cfg: Option<FileConfig>,
        project_cfg: Option<FileConfig>,
        catalog: ModelCatalog,
    ) -> Self {
        let auth_path = default_auth_path(&cfg.medal_home);
        let (auth_store, _) = load_auth_store_lenient(&auth_path);
        let provider_ready = cfg.api_key.is_some()
            || matches!(cfg.api_key_source, ApiKeySource::KeylessLocalGateway);
        Self::with_auth_and_issues(
            wired,
            cfg,
            global_cfg,
            project_cfg,
            catalog,
            auth_store,
            provider_ready,
            Vec::new(),
        )
    }

    /// 携带 `~/.medal/auth.json`、凭据就绪标记与启动诊断问题构建交互控制器（供 TUI 使用）。
    #[allow(clippy::too_many_arguments)]
    pub fn with_auth_and_issues(
        wired: WiredSession,
        cfg: ResolvedConfig,
        global_cfg: Option<FileConfig>,
        project_cfg: Option<FileConfig>,
        catalog: ModelCatalog,
        auth_store: AuthStore,
        provider_ready: bool,
        startup_issues: Vec<StartupIssue>,
    ) -> Self {
        let custom_commands = discover_custom_commands(&cfg.medal_home, &cfg.workspace_root);
        let registry = SlashCommandRegistry::build_with_skills(custom_commands, cfg.skills.clone());
        let (model_ids, qualified_model_ids) = collect_ready_model_ids(
            &cfg,
            &catalog,
            &auth_store,
            global_cfg.as_ref(),
            project_cfg.as_ref(),
        );
        let provider_ids = crate::models::collect_provider_ids_from_parts(
            &catalog,
            &auth_store,
            global_cfg.as_ref(),
            project_cfg
                .as_ref()
                .filter(|_| cfg.trust_project_config || cfg.explicit_config_path.is_some()),
        );
        let completion = Arc::new(RwLock::new(
            CompletionSnapshot::build(&registry, model_ids, cfg.workspace_root.clone())
                .with_dynamic_metadata(provider_ids, qualified_model_ids),
        ));
        let policy_mode = cfg.policy_mode;
        let previous_non_plan_mode = (policy_mode != PolicyMode::Plan).then_some(policy_mode);
        let yolo_confirmed = policy_mode == PolicyMode::Yolo;
        let baseline_policy_mode = policy_mode;
        let baseline_thinking = cfg.thinking.clone();
        let auth_path = default_auth_path(&cfg.medal_home);
        let global_config_path = cfg.medal_home.join("config.toml");

        Self {
            wired,
            cfg,
            global_cfg,
            project_cfg,
            catalog,
            discoveries: std::collections::BTreeMap::new(),
            discovery_versions: medal_app::discovery::DiscoveryVersions::default(),
            registry,
            policy_mode,
            previous_non_plan_mode,
            yolo_confirmed,
            sandbox_before_yolo: None,
            mode_before_yolo: None,
            baseline_policy_mode,
            baseline_thinking,
            completion,
            session_generation: 0,
            auth_store,
            auth_path,
            global_config_path,
            provider_ready,
            startup_issues,
        }
    }

    /// 返回绑定了共享补全状态的句柄，供 [`crate::editor::MedalHelper`] 使用。
    pub fn completion_state(&self) -> SharedCompletionState {
        Arc::clone(&self.completion)
    }

    /// 调度执行一条斜杠命令并在控制器内部处理 `SwitchModel` / `SwitchSession` / `NewSession` / `ReloadMemory`。
    #[allow(clippy::too_many_lines)]
    pub async fn execute_slash<S: CommandSink>(
        &mut self,
        name: &str,
        args: &str,
        renderer: &mut S,
    ) -> Result<CommandAction, CliError> {
        let prev_head = self.wired.head_entry_id;
        let bg_shells = self.wired.bg_shell_manager();
        let file_tracker = self.wired.file_tracker();
        let ready_models = self.ready_model_specs();
        let action = {
            let mut ctx = CommandExecContext {
                cfg: &mut self.cfg,
                catalog: &self.catalog,
                ready_models,
                registry: &self.registry,
                handle: &self.wired.handle,
                renderer,
                session_id: self.wired.session_id,
                head_entry_id: &mut self.wired.head_entry_id,
                policy_mode: &mut self.policy_mode,
                previous_non_plan_mode: &mut self.previous_non_plan_mode,
                bg_shells,
                file_tracker,
            };
            self.registry.execute(name, args, &mut ctx).await?
        };
        if self.wired.head_entry_id != prev_head
            && matches!(
                action,
                CommandAction::Continue | CommandAction::Rewound { .. }
            )
        {
            match self.sync_after_fork_with_warnings().await {
                Ok((_, warnings)) => {
                    renderer.set_pricing(self.cfg.catalog_entry.pricing);
                    for warn in warnings {
                        renderer.write_notice(&warn)?;
                    }
                }
                Err(err) => {
                    renderer.write_notice(&format!(
                        "warning: failed to sync session state after fork: {err}"
                    ))?;
                }
            }
        }

        match action {
            CommandAction::SwitchModel { model_spec } => {
                self.switch_model(&model_spec, renderer).await?;
                self.persist_selected_model();
                Ok(CommandAction::Continue)
            }
            CommandAction::SwitchSession {
                session_id,
                fork_entry,
            } => {
                self.switch_session(session_id, fork_entry, renderer)
                    .await?;
                Ok(CommandAction::Continue)
            }
            CommandAction::NewSession { model_override } => {
                self.new_session(model_override.as_deref(), renderer)
                    .await?;
                Ok(CommandAction::Continue)
            }
            CommandAction::ReloadMemory => {
                let (count, applied_live) = self.reload_memory().await;
                let suffix = if applied_live {
                    "applied to current session"
                } else {
                    "will apply to new sessions; /new to start one"
                };
                renderer.write_notice(&format!(
                    "reloaded {count} memory file(s), {} skill(s), and {} custom command(s) ({suffix})",
                    self.cfg.skills.len(),
                    self.registry.custom_command_count()
                ))?;
                Ok(CommandAction::Continue)
            }
            CommandAction::ReloadSkills => {
                let (mem_count, applied_live) = self.reload_memory().await;
                let suffix = if applied_live {
                    "applied to current session"
                } else {
                    "will apply to new sessions; /new to start one"
                };
                renderer.write_notice(&format!(
                    "reloaded {} skill(s), {mem_count} memory file(s), and {} custom command(s) ({suffix})",
                    self.cfg.skills.len(),
                    self.registry.custom_command_count()
                ))?;
                Ok(CommandAction::Continue)
            }
            CommandAction::LogoutProvider { provider_id } => {
                let target =
                    provider_id.unwrap_or_else(|| self.cfg.catalog_entry.provider_id.clone());
                let removed = self.remove_provider_auth(&target).await?;
                if removed {
                    renderer.write_notice(&format!(
                        "removed saved credentials for '{target}' from {}",
                        self.auth_path.display()
                    ))?;
                } else {
                    renderer.write_notice(&format!(
                        "no saved credentials for '{target}' in {}",
                        self.auth_path.display()
                    ))?;
                }
                Ok(CommandAction::Continue)
            }
            CommandAction::SyncModelsCatalog => {
                let count = sync_models_dev_cache(&self.cfg.cache_path).await?;
                let total = self.reload_catalog_from_cache();
                renderer.write_notice(&format!(
                    "synced {count} model entries from models.dev ({total} total in catalog)"
                ))?;
                Ok(CommandAction::Continue)
            }
            CommandAction::ReloadConfig => {
                let summary = self.reload_from_disk(None).await?;
                renderer.write_notice(&summary)?;
                Ok(CommandAction::Continue)
            }
            CommandAction::AddPermissionRule(rule) => {
                let summary = self.add_permission_rule(rule).await?;
                renderer.write_notice(&summary)?;
                Ok(CommandAction::Continue)
            }
            CommandAction::RemovePermissionRule(selector) => {
                let summary = self.remove_permission_rule(&selector).await?;
                renderer.write_notice(&summary)?;
                Ok(CommandAction::Continue)
            }
            CommandAction::UpdateSandboxPolicy(update) => {
                let summary = self.apply_sandbox_policy_update(update).await?;
                renderer.write_notice(&summary)?;
                Ok(CommandAction::Continue)
            }
            CommandAction::SetPolicyMode(target) => {
                if target == PolicyMode::Yolo && !self.yolo_confirmed {
                    self.validate_can_enable_yolo()?;
                    return Ok(CommandAction::ConfirmAndEnableYolo);
                }
                self.set_policy_mode_live(target, renderer).await?;
                Ok(CommandAction::Continue)
            }
            CommandAction::Yolo(cmd) => self.handle_yolo_action(cmd, renderer).await,
            CommandAction::SubmitPrompt {
                prompt,
                label,
                temporary_mode,
                temporary_thinking,
                temporary_model,
            } => {
                // `/plan <task>` 经由 set_policy_mode_live 切入 Plan，确保从 YOLO 切换时同步热恢复 OS 沙箱
                if label.as_deref() == Some("plan") && self.policy_mode != PolicyMode::Plan {
                    self.set_policy_mode_live(PolicyMode::Plan, renderer)
                        .await?;
                }
                Ok(CommandAction::SubmitPrompt {
                    prompt,
                    label,
                    temporary_mode,
                    temporary_thinking,
                    temporary_model,
                })
            }
            CommandAction::OpenDoctor { auto_fix: true } => {
                let summary = self.run_safe_repairs_cli().await?;
                renderer.write_notice(&summary)?;
                let report =
                    collect_doctor_report_async(&self.cfg, self.registry.custom_command_count())
                        .await;
                renderer.write_plain(&report)?;
                Ok(CommandAction::Continue)
            }
            CommandAction::OpenAuth { .. }
            | CommandAction::OpenSettings
            | CommandAction::SetFullscreen(_)
            | CommandAction::OpenStatusBar
            | CommandAction::OpenDoctor { auto_fix: false } => {
                self.report_tui_only_or_doctor(&action, renderer).await?;
                Ok(CommandAction::Continue)
            }
            other => Ok(other),
        }
    }

    async fn report_tui_only_or_doctor<S: CommandSink>(
        &self,
        action: &CommandAction,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        match action {
            CommandAction::OpenAuth { .. } => renderer.write_notice(
                "interactive /login overlay is available in TUI mode (launch medal without --no-tui)",
            ),
            CommandAction::OpenSettings => renderer.write_notice(
                "interactive /settings overlay is available in TUI mode (launch medal without --no-tui); use /config to inspect",
            ),
            CommandAction::SetFullscreen(_) | CommandAction::OpenStatusBar => renderer.write_notice(
                "this command is only available in rich interactive TUI mode (without --no-tui)",
            ),
            CommandAction::OpenDoctor { auto_fix: false } => {
                let report =
                    collect_doctor_report_async(&self.cfg, self.registry.custom_command_count())
                        .await;
                renderer.write_plain(&report)
            }
            _ => Ok(()),
        }
    }

    fn history(&self) -> medal_app::sessions::Sessions<'_> {
        medal_app::sessions::Sessions {
            active: &self.wired.handle,
            ephemeral: self.cfg.ephemeral,
        }
    }

    /// 删除非活跃的持久化会话（统一经由 `medal-app` 与存储层会话写锁校验）。
    pub async fn delete_saved_session(&self, sid: SessionId) -> Result<(), CliError> {
        self.history()
            .delete(&JsonlSessionStore::new(&self.cfg.session_dir), sid)
            .await
            .map_err(Into::into)
    }

    /// 通过运行时或会话存储更新标题。
    pub async fn rename_any_session(&self, sid: SessionId, title: &str) -> Result<(), CliError> {
        self.history()
            .rename(&JsonlSessionStore::new(&self.cfg.session_dir), sid, title)
            .await
            .map_err(Into::into)
    }

    /// 将所选分支写入工作区。
    pub async fn export_any_session(&self, sid: SessionId) -> Result<PathBuf, CliError> {
        let rendered = self
            .history()
            .export(&JsonlSessionStore::new(&self.cfg.session_dir), sid, false)
            .await?;
        let out_path =
            medal_app::sessions::export::default_export_path(&self.cfg.workspace_root, sid, false);
        medal_app::sessions::export::write_export_file(&out_path, &rendered)?;
        Ok(out_path)
    }

    async fn run_safe_repairs_cli(&mut self) -> Result<String, CliError> {
        let checks = collect_diagnostics_async(
            self.cfg.clone(),
            self.auth_path.clone(),
            self.global_config_path.clone(),
            self.registry.custom_command_count(),
            self.startup_issues.clone(),
        )
        .await;
        let mut repaired = 0usize;
        for c in &checks {
            if c.safe_auto_fix
                && let Some(action) = &c.repair
            {
                execute_local_repair(action, &self.cfg, &self.global_config_path, &self.auth_path)?;
                repaired += 1;
            }
        }
        let _ = self.reload_from_disk(None).await;
        Ok(format!("ran {repaired} safe diagnostic repair(s)"))
    }

    /// 保存进入临时工作流模式前的 YOLO 恢复上下文（避免 `/review` 等临时切入 Plan 后覆盖 `mode_before_yolo`）。
    pub(crate) const fn save_yolo_restore_state(&self) -> (Option<bool>, Option<PolicyMode>) {
        (self.sandbox_before_yolo, self.mode_before_yolo)
    }

    /// 恢复临时工作流结束前的 YOLO 恢复上下文。
    pub(crate) const fn restore_yolo_restore_state(
        &mut self,
        state: (Option<bool>, Option<PolicyMode>),
    ) {
        self.sandbox_before_yolo = state.0;
        self.mode_before_yolo = state.1;
    }

    /// 校验当前会话是否允许开启真 YOLO 模式（`--sandbox read-only`、CLI 锁定沙箱或启用委托审批时拒绝）。
    pub fn validate_can_enable_yolo(&self) -> Result<(), CliError> {
        if self.cfg.read_only {
            return Err(CliError::Config(
                "cannot enable YOLO mode under --sandbox read-only".to_owned(),
            ));
        }
        if self.cfg.security.sandbox == Some(true) {
            return Err(CliError::Config(
                "cannot enable YOLO mode because OS sandbox is locked by CLI (--sandbox / --full-auto)"
                    .to_owned(),
            ));
        }
        if self.cfg.approval.provider != "human" {
            return Err(CliError::Config(
                "switch to /approver human before enabling YOLO mode".to_owned(),
            ));
        }
        Ok(())
    }

    async fn handle_yolo_action<S: CommandSink>(
        &mut self,
        cmd: YoloCommand,
        renderer: &mut S,
    ) -> Result<CommandAction, CliError> {
        match cmd {
            YoloCommand::Status => {
                let state = if self.policy_mode == PolicyMode::Yolo {
                    "ON"
                } else {
                    "OFF"
                };
                let sbx = if self.cfg.sandbox_enabled {
                    "on"
                } else {
                    "off"
                };
                renderer.write_notice(&format!(
                    "YOLO mode: {state} (mode={}, OS sandbox={sbx})",
                    format_policy_mode(self.policy_mode)
                ))?;
                Ok(CommandAction::Continue)
            }
            YoloCommand::Off => {
                if self.policy_mode == PolicyMode::Yolo {
                    self.disable_yolo_live(renderer).await?;
                } else {
                    renderer.write_notice("YOLO mode is already off")?;
                }
                Ok(CommandAction::Continue)
            }
            YoloCommand::On => {
                if self.policy_mode == PolicyMode::Yolo {
                    renderer.write_notice("YOLO mode is already active (OS sandbox disabled)")?;
                    return Ok(CommandAction::Continue);
                }
                self.validate_can_enable_yolo()?;
                if !self.yolo_confirmed {
                    return Ok(CommandAction::ConfirmAndEnableYolo);
                }
                self.enable_yolo_live(renderer).await?;
                Ok(CommandAction::Continue)
            }
            YoloCommand::Toggle => {
                if self.policy_mode == PolicyMode::Yolo {
                    self.disable_yolo_live(renderer).await?;
                    return Ok(CommandAction::Continue);
                }
                self.validate_can_enable_yolo()?;
                if !self.yolo_confirmed {
                    return Ok(CommandAction::ConfirmAndEnableYolo);
                }
                self.enable_yolo_live(renderer).await?;
                Ok(CommandAction::Continue)
            }
        }
    }

    /// 确认后立即开启真 YOLO 模式（关闭 OS 沙箱并跳过审批与软拒绝）。
    pub async fn enable_yolo_live<S: CommandSink>(
        &mut self,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        self.validate_can_enable_yolo()?;
        self.yolo_confirmed = true;
        self.set_policy_mode_live(PolicyMode::Yolo, renderer)
            .await?;
        renderer.write_notice(
            "YOLO mode enabled: OS sandbox disabled, approvals & soft denies bypassed (run /yolo off to restore)",
        )
    }

    /// 退出真 YOLO 模式，恢复先前的权限策略模式与 OS 沙箱状态。
    pub async fn disable_yolo_live<S: CommandSink>(
        &mut self,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        let restore = self.mode_before_yolo.take().unwrap_or(PolicyMode::Standard);
        self.set_policy_mode_live(restore, renderer).await?;
        let sbx = if self.cfg.sandbox_enabled {
            "on"
        } else {
            "off"
        };
        renderer.write_notice(&format!(
            "YOLO mode disabled: restored '{}' (OS sandbox={sbx})",
            format_policy_mode(self.policy_mode)
        ))
    }

    /// 运行期动态切换策略模式（供工具审批快捷键 `[e] auto-edit`、`/mode`、`/yolo` 与临时模式恢复复用）。
    ///
    /// 进入 `PolicyMode::Yolo` 时同步热关闭 OS 进程沙箱（`NoopSandbox`）；退出 `PolicyMode::Yolo` 时
    /// 自动恢复先前的 OS 沙箱配置，并刷新默认系统提示词中的 `<workspace_context>`。
    pub async fn set_policy_mode_live<S: CommandSink>(
        &mut self,
        target: PolicyMode,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        if self.cfg.read_only && target != PolicyMode::Plan {
            return Err(CliError::Config(
                "cannot change mode under --sandbox read-only".into(),
            ));
        }
        if target == PolicyMode::Yolo {
            if self.policy_mode == PolicyMode::Yolo && !self.cfg.sandbox_enabled {
                let event = medal_app::apply_policy_mode(
                    &self.wired.handle,
                    target,
                    &mut self.cfg.policy_mode,
                    &mut self.policy_mode,
                    &mut self.previous_non_plan_mode,
                )
                .await?;
                return renderer.render_event(&event);
            }
            self.validate_can_enable_yolo()?;
            let prev_mode = self.policy_mode;
            let prev_sandbox = self.cfg.sandbox_enabled;
            let mut next = self.cfg.clone();
            next.policy_mode = PolicyMode::Yolo;
            next.sandbox_enabled = false;
            let live_provider = self.wired.provider();
            let events = Box::pin(self.commit_runtime(
                next,
                medal_app::ChangeKind::Reload,
                live_provider,
                self.provider_ready,
            ))
            .await?;
            self.sandbox_before_yolo = Some(prev_sandbox);
            self.mode_before_yolo = Some(prev_mode);
            self.previous_non_plan_mode = Some(PolicyMode::Yolo);
            self.refresh_default_prompt_live().await;
            for event in events {
                renderer.render_event(&event)?;
            }
            return Ok(());
        }
        if self.policy_mode == PolicyMode::Yolo {
            let restored_sandbox = self
                .sandbox_before_yolo
                .unwrap_or_else(|| self.cfg.security.sandbox != Some(false));
            let mut next = self.cfg.clone();
            next.policy_mode = target;
            next.sandbox_enabled = restored_sandbox;
            let live_provider = self.wired.provider();
            let events = Box::pin(self.commit_runtime(
                next,
                medal_app::ChangeKind::Reload,
                live_provider,
                self.provider_ready,
            ))
            .await?;
            self.sandbox_before_yolo = None;
            if target == PolicyMode::Plan {
                self.previous_non_plan_mode = Some(PolicyMode::Yolo);
            } else {
                self.previous_non_plan_mode = Some(target);
            }
            self.refresh_default_prompt_live().await;
            for event in events {
                renderer.render_event(&event)?;
            }
            return Ok(());
        }
        let event = medal_app::apply_policy_mode(
            &self.wired.handle,
            target,
            &mut self.cfg.policy_mode,
            &mut self.policy_mode,
            &mut self.previous_non_plan_mode,
        )
        .await?;
        renderer.render_event(&event)
    }

    /// 运行期动态切换推理思考深度（供自定义命令 `effort` 临时切换与恢复使用）。
    pub async fn set_thinking_live<S: CommandSink>(
        &mut self,
        thinking: ThinkingConfig,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        let event =
            medal_app::apply_thinking(&self.wired.handle, thinking, &mut self.cfg.thinking).await?;
        renderer.render_event(&event)
    }

    /// 从磁盘重新加载记忆文件、跨生态 Agent Skills 与自定义 Markdown 命令，并在会话空闲时立即热更新系统提示词
    /// （若外部 Skill 只读根或 `load_skill` 工具注册状态变化，同步热更新沙箱与工具注册表）。
    ///
    /// 返回 `(加载的记忆文件数, 是否已实时应用到当前会话)`。
    pub async fn reload_memory(&mut self) -> (usize, bool) {
        let next_memories = if self.cfg.load_project_memory {
            discover_memory_files(&self.cfg.medal_home, &self.cfg.workspace_root)
        } else {
            Vec::new()
        };
        let next_skills = if self.cfg.load_skills {
            discover_skills(&self.cfg.medal_home, &self.cfg.workspace_root)
        } else {
            Vec::new()
        };
        let next_base_prompt = if self.cfg.using_default_system_prompt {
            compose_default_base_prompt_with_prefs(
                &self.cfg.workspace_root,
                self.cfg.sandbox_enabled,
                &self.cfg.sandbox_prefs,
                self.cfg.read_only,
            )
        } else {
            self.cfg.base_system_prompt.clone()
        };
        let next_system_prompt = compose_system_prompt_with_skills(
            &next_base_prompt,
            self.cfg.append_system_prompt.as_deref(),
            &next_memories,
            &next_skills,
        );

        let mut next_cfg = self.cfg.clone();
        next_cfg.policy_mode = self.policy_mode;
        next_cfg.memory_files = next_memories;
        next_cfg.skills = next_skills;
        next_cfg.base_system_prompt = next_base_prompt;
        next_cfg.system_prompt = next_system_prompt;

        let next_external_roots = next_cfg.external_skill_roots();
        let next_records = if next_cfg.load_skills {
            skill_records_from_skills(&next_cfg.skills)
        } else {
            Vec::new()
        };
        let next_has_model_skills =
            next_cfg.load_skills && next_records.iter().any(|r| !r.disable_model_invocation);
        let needs_runtime_reconfigure = next_external_roots.as_slice()
            != self.wired.applied_external_skill_roots()
            || next_has_model_skills != self.wired.has_load_skill_tool();

        let applied_live = if needs_runtime_reconfigure {
            let live_provider = self.wired.provider();
            match Box::pin(self.commit_runtime(
                next_cfg.clone(),
                medal_app::ChangeKind::RestoreBranch,
                live_provider,
                self.provider_ready,
            ))
            .await
            {
                Ok(_) => self
                    .wired
                    .handle
                    .update_system_prompt(self.cfg.system_prompt.clone())
                    .await
                    .is_ok(),
                Err(err) => {
                    // `commit_runtime` 失败时已自动回滚共享 SkillStore，并保留 `wired` 已生效基线以便下次重试；
                    // 仅更新 `self.cfg` 供后续 `/new` 会话直接生效。
                    tracing::warn!(%err, "failed to reconfigure runtime after skill reload; keeping live sandbox/tools unchanged until retry or /new");
                    self.cfg = next_cfg;
                    false
                }
            }
        } else {
            self.cfg = next_cfg;
            let prompt_ok = self
                .wired
                .handle
                .update_system_prompt(self.cfg.system_prompt.clone())
                .await
                .is_ok();
            if prompt_ok {
                self.wired.skill_store().set(next_records);
            }
            prompt_ok
        };

        let custom_cmds = discover_custom_commands(&self.cfg.medal_home, &self.cfg.workspace_root);
        self.registry =
            SlashCommandRegistry::build_with_skills(custom_cmds, self.cfg.skills.clone());
        self.refresh_completion_snapshot();
        (self.cfg.memory_files.len(), applied_live)
    }

    /// 沙箱开关等环境元信息变更后，若仍在使用内置默认提示词则实时同步 `<workspace_context>`。
    async fn refresh_default_prompt_live(&mut self) {
        if !self.cfg.using_default_system_prompt {
            return;
        }
        self.cfg.base_system_prompt = compose_default_base_prompt_with_prefs(
            &self.cfg.workspace_root,
            self.cfg.sandbox_enabled,
            &self.cfg.sandbox_prefs,
            self.cfg.read_only,
        );
        self.cfg.system_prompt = compose_system_prompt_with_skills(
            &self.cfg.base_system_prompt,
            self.cfg.append_system_prompt.as_deref(),
            &self.cfg.memory_files,
            &self.cfg.skills,
        );
        let _ = self
            .wired
            .handle
            .update_system_prompt(self.cfg.system_prompt.clone())
            .await;
    }

    /// 返回已完成登录或凭据配置的可用模型列表（`<provider>/<model>`）。
    pub fn ready_model_specs(&self) -> Vec<String> {
        let mut specs: Vec<String> = crate::models::collect_model_options_with_auth(self)
            .into_iter()
            .filter(|m| m.auth_ready)
            .map(|m| format!("{}/{}", m.provider_id, m.model_id))
            .collect();
        specs.sort();
        specs.dedup();
        specs
    }

    fn refresh_completion_snapshot(&self) {
        let (model_ids, qualified_model_ids) = collect_ready_model_ids(
            &self.cfg,
            &self.catalog,
            &self.auth_store,
            self.global_cfg.as_ref(),
            self.project_cfg.as_ref(),
        );
        let provider_ids = crate::models::collect_provider_ids(self);
        let next =
            CompletionSnapshot::build(&self.registry, model_ids, self.cfg.workspace_root.clone())
                .with_dynamic_metadata(provider_ids, qualified_model_ids);
        if let Ok(mut guard) = self.completion.write() {
            *guard = next;
        }
    }
}

fn collect_ready_model_ids(
    cfg: &ResolvedConfig,
    catalog: &ModelCatalog,
    auth_store: &AuthStore,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
) -> (Vec<String>, Vec<String>) {
    let options = crate::models::collect_model_options_from_parts(
        cfg,
        catalog,
        auth_store,
        global_cfg,
        project_cfg,
    );
    medal_app::models::completion_ids(&options)
}

fn pick_default_model_for_provider(catalog: &ModelCatalog, provider_id: &str) -> Option<String> {
    match provider_id {
        "anthropic" => Some("claude-sonnet-5-6".to_owned()),
        "openai" => Some("gpt-6.3-astra".to_owned()),
        "deepseek" => Some("deepseek-flash".to_owned()),
        other => catalog
            .list_entries(Some(other))
            .into_iter()
            .next()
            .map(|e| e.model_id.clone()),
    }
}

fn build_provider_for_interactive_with_shared(
    cfg: &ResolvedConfig,
    shared_client: Option<reqwest::Client>,
) -> Result<(Arc<dyn medal_core::ModelProvider>, bool), CliError> {
    match build_provider_with_shared_client(cfg, shared_client) {
        Ok(provider) => Ok((provider, true)),
        Err(CliError::Core(CoreError::Config { message }))
            if cfg.api_key.is_none()
                || message.contains("requires an API key")
                || message.contains("requires an OpenAI API key")
                || message.contains("requires an explicit base_url") =>
        {
            Ok((
                Arc::new(UnconfiguredProvider::new(
                    &cfg.catalog_entry.provider_id,
                    &cfg.model_id,
                    cfg.catalog_entry.capabilities.clone(),
                    message,
                )),
                false,
            ))
        }
        Err(other) => Err(other),
    }
}

fn parse_bool_setting(raw: &str) -> Result<bool, CliError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "on" | "1" | "yes" => Ok(true),
        "false" | "off" | "0" | "no" => Ok(false),
        other => Err(CliError::Parse(format!(
            "invalid boolean '{other}'; expected true/on or false/off"
        ))),
    }
}
