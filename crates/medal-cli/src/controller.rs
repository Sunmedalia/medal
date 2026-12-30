//! 前端无关交互会话控制器：统一承载斜杠命令调度、模型热切换、会话切换与记忆重载。
//!
//! # 设计定位
//! Phase 1 的 `rustyline` REPL 与 Phase 2 规划的 `ratatui` 富终端 TUI 均只负责采集输入与渲染输出，
//! 所有会话状态演进、模型重装与命令分派全部收口在本模块，保持交互界面可无痛演进。

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use medal_core::{CoreError, PolicyRule, RuntimeReconfigSpec, SessionState, SessionStore};
use medal_protocol::{AgentEvent, EntryId, PolicyMode, SessionId, ThinkingConfig};
use medal_provider::{
    CatalogModelEntry, ModelCatalog, UnconfiguredProvider, WireProtocol,
    gateway::discover_gateway_model, is_loopback_base_url,
};
use medal_store::JsonlSessionStore;

use crate::auth::{
    AuthStore, StoredCredential, default_auth_path, load_auth_store_lenient, normalize_provider_id,
    save_auth_store,
};
use crate::catalog_cache::{load_merged_catalog, sync_models_dev_cache};
use crate::commands::builtin::{
    collect_doctor_report_async, drain_local_ack, render_export_content,
};
use crate::commands::{
    CommandAction, CommandExecContext, SlashCommandRegistry, discover_custom_commands,
};
use crate::config::{
    ApiKeySource, CustomModelConfig, FileConfig, ResolvedConfig, ResumeCliOverrides, ResumeConfig,
    SandboxPreferences, TuiPreferences, default_trusted_projects_path, edit_config_field,
    edit_config_fields, load_project_config_with_trust, load_toml_file, load_toml_file_lenient,
    parse_policy_mode, parse_thinking_spec, persist_tui_setting_show_live_thinking,
    resolve_live_target, resolve_model_override_with_auth, resolve_resumed_session_settings,
    revoke_project_config_trust_at,
};
use crate::doctor::{StartupIssue, collect_diagnostics_async, execute_local_repair};
use crate::editor::{CompletionSnapshot, SharedCompletionState};
use crate::error::CliError;
use crate::memory::{compose_system_prompt, discover_memory_files};
use crate::output::write_last_message_file;
use crate::prompt::compose_default_base_prompt;
use crate::render::{CommandSink, format_policy_mode};
use crate::wiring::{
    SessionWiringOptions, WiredSession, build_policy_engine, build_provider,
    build_provider_for_interactive, build_provider_with_shared_client, build_runtime_config,
    build_sandbox_with_spill, spawn_wired_session_with_options,
};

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
    discovery_generations: std::collections::BTreeMap<String, u64>,
    /// 全局发现世代号（磁盘配置重载时递增）。
    global_discovery_generation: u64,
    /// 统一切入并调度所有内建与自定义斜杠命令的注册表。
    pub registry: SlashCommandRegistry,
    /// 当前运行期实时策略模式。
    pub policy_mode: PolicyMode,
    /// 切入 `Plan` 前记住的非规划模式（便于 `/plan off` 精准恢复）。
    pub previous_non_plan_mode: Option<PolicyMode>,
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
        let registry = SlashCommandRegistry::build(custom_commands);
        let (model_ids, qualified_model_ids) = collect_ready_model_ids(
            &cfg,
            &catalog,
            &auth_store,
            global_cfg.as_ref(),
            project_cfg.as_ref(),
        );
        let provider_ids = crate::tui_ops::collect_provider_ids_from_parts(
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
            discovery_generations: std::collections::BTreeMap::new(),
            global_discovery_generation: 0,
            registry,
            policy_mode,
            previous_non_plan_mode,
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
                events: &mut self.wired.events,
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
        if self.wired.head_entry_id != prev_head && matches!(action, CommandAction::Continue) {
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
                    "reloaded {count} memory file(s) and {} custom command(s) ({suffix})",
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

    /// 在运行期空闲时热切换模型与 `ModelProvider`，并同步更新价格、工具子代理与补全目录。
    pub async fn switch_model<S: CommandSink>(
        &mut self,
        model_spec: &str,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        let next_cfg = self.resolve_live_model(model_spec).await?;
        self.install_model(next_cfg, renderer).await
    }

    async fn resolve_live_model(&mut self, model_spec: &str) -> Result<ResolvedConfig, CliError> {
        self.resolve_live_model_with_provider(None, model_spec)
            .await
    }

    async fn resolve_live_model_with_provider(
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

    fn wiring_options(&self) -> SessionWiringOptions {
        SessionWiringOptions {
            interactive: self.wired.is_interactive(),
            catalog: Some(self.catalog.clone()),
            auth_store: Some(self.auth_store.clone()),
            global_cfg: self.global_cfg.clone(),
            project_cfg: self.project_cfg.clone(),
        }
    }

    fn reusable_http_client_for(&self, next_cfg: &ResolvedConfig) -> Option<reqwest::Client> {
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
        mut next_cfg: ResolvedConfig,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        next_cfg.policy_mode = self.policy_mode;
        next_cfg.explicit_cli_model = false;
        next_cfg.explicit_cli_provider = false;
        let spill_path = self.wired.spill_dir_path();
        let opts = self.wiring_options();
        let shared_client = self.reusable_http_client_for(&next_cfg);
        let provider = build_provider_with_shared_client(&next_cfg, shared_client)?;
        let sandbox = build_sandbox_with_spill(&next_cfg, spill_path)?;
        let policy = build_policy_engine(&next_cfg);
        let (registry, compactor) = self
            .wired
            .rebuild_registry_and_compactor(&next_cfg, &provider, &sandbox, &policy, &opts)
            .await?;

        let model_changed = next_cfg.catalog_entry.model_id != self.cfg.model_id;
        self.wired
            .file_tracker()
            .set_require_read_before_edit(next_cfg.strict_read_before_edit);
        let spec = build_reconfig_spec(
            &next_cfg,
            spill_path,
            self.wired.is_interactive(),
            provider,
            compactor,
            registry,
            sandbox,
            policy,
            true,
        );
        self.wired.handle.reconfigure(spec).await?;

        if model_changed {
            drain_local_ack(&mut self.wired.events, renderer, |evt| match evt {
                AgentEvent::ModelChanged { .. } => Some(()),
                _ => None,
            })
            .await?
            .ok_or_else(|| CliError::Config("model was not changed".into()))?;
        }

        renderer.set_pricing(next_cfg.catalog_entry.pricing);
        self.cfg = next_cfg;
        self.provider_ready = true;
        self.refresh_completion_snapshot();
        Ok(())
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
    fn persist_selected_model(&mut self) {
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
        mut next_cfg: ResolvedConfig,
        renderer: &mut S,
    ) -> Result<bool, CliError> {
        next_cfg.policy_mode = self.policy_mode;
        next_cfg.explicit_cli_model = false;
        next_cfg.explicit_cli_provider = false;
        let spill_path = self.wired.spill_dir_path();
        let opts = self.wiring_options();
        let shared_client = self.reusable_http_client_for(&next_cfg);
        let (provider, ready) =
            build_provider_for_interactive_with_shared(&next_cfg, shared_client)?;
        let sandbox = build_sandbox_with_spill(&next_cfg, spill_path)?;
        let policy = build_policy_engine(&next_cfg);
        let (registry, compactor) = self
            .wired
            .rebuild_registry_and_compactor(&next_cfg, &provider, &sandbox, &policy, &opts)
            .await?;

        let model_changed = next_cfg.catalog_entry.model_id != self.cfg.model_id;
        self.wired
            .file_tracker()
            .set_require_read_before_edit(next_cfg.strict_read_before_edit);
        let spec = build_reconfig_spec(
            &next_cfg,
            spill_path,
            self.wired.is_interactive(),
            provider,
            compactor,
            registry,
            sandbox,
            policy,
            true,
        );
        self.wired.handle.reconfigure(spec).await?;

        if model_changed {
            let _ = drain_local_ack(&mut self.wired.events, renderer, |evt| match evt {
                AgentEvent::ModelChanged { .. } => Some(()),
                _ => None,
            })
            .await?;
        }

        renderer.set_pricing(next_cfg.catalog_entry.pricing);
        self.cfg = next_cfg;
        self.provider_ready = ready;
        self.refresh_completion_snapshot();
        Ok(ready)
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
        Box::pin(self.reconfigure_live_inner(next_cfg, record_audit_entries)).await
    }

    async fn reconfigure_live_inner(
        &mut self,
        next_cfg: ResolvedConfig,
        record_audit_entries: bool,
    ) -> Result<(), CliError> {
        if self
            .cfg
            .security
            .sandbox
            .is_some_and(|locked| locked != next_cfg.sandbox_enabled)
        {
            return Err(CliError::Config("sandbox is locked by CLI options".into()));
        }
        let spill_path = self.wired.spill_dir_path();
        let opts = self.wiring_options();
        let shared_client = self.reusable_http_client_for(&next_cfg);
        let (provider, ready) =
            build_provider_for_interactive_with_shared(&next_cfg, shared_client)?;
        let sandbox = build_sandbox_with_spill(&next_cfg, spill_path)?;
        let policy = build_policy_engine(&next_cfg);
        let (registry, compactor) = self
            .wired
            .rebuild_registry_and_compactor(&next_cfg, &provider, &sandbox, &policy, &opts)
            .await?;

        self.wired
            .file_tracker()
            .set_require_read_before_edit(next_cfg.strict_read_before_edit);
        let spec = build_reconfig_spec(
            &next_cfg,
            spill_path,
            self.wired.is_interactive(),
            provider,
            compactor,
            registry,
            sandbox,
            policy,
            record_audit_entries,
        );
        self.wired.handle.reconfigure(spec).await?;

        self.policy_mode = next_cfg.policy_mode;
        self.cfg = next_cfg;
        self.provider_ready = ready;
        self.refresh_completion_snapshot();
        Ok(())
    }

    fn auth_for_edit(&self) -> Result<AuthStore, CliError> {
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

    fn persist_active_default_model_best_effort(&mut self) {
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

    fn config_for_edit(&self) -> Result<FileConfig, CliError> {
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

    fn save_setting(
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

    fn save_settings(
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

    fn register_custom_model(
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

    fn writable_global_config(&self) -> Result<FileConfig, CliError> {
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
        self.save_setting("policy_rules", None, &target_cfg)?;

        let mut next_cfg = self.cfg.clone();
        next_cfg.policy_mode = self.policy_mode;
        next_cfg.policy_rules = self.merged_policy_rules();
        self.reconfigure_live(next_cfg).await?;
        Ok(format!(
            "added permission rule '{rule_id}' and saved to {}",
            self.settings_path().display()
        ))
    }

    /// 按 1-based 序号或规则 ID 移除一条用户权限规则、持久化到 `config.toml` 并立即热更新策略引擎。
    pub async fn remove_permission_rule(&mut self, selector: &str) -> Result<String, CliError> {
        let trimmed = selector.trim();
        let target_rule = if let Ok(one_based) = trimmed.parse::<usize>() {
            if one_based == 0 || one_based > self.cfg.policy_rules.len() {
                return Err(CliError::Parse(format!(
                    "rule index {one_based} out of range (1..={})",
                    self.cfg.policy_rules.len()
                )));
            }
            self.cfg.policy_rules[one_based - 1].clone()
        } else {
            self.cfg
                .policy_rules
                .iter()
                .find(|r| r.id == trimmed)
                .cloned()
                .ok_or_else(|| CliError::Parse(format!("permission rule '{trimmed}' not found")))?
        };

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
        self.save_setting("policy_rules", None, &target_cfg)?;

        let mut next_cfg = self.cfg.clone();
        next_cfg.policy_mode = self.policy_mode;
        next_cfg.policy_rules = self.merged_policy_rules();
        self.reconfigure_live(next_cfg).await?;
        Ok(format!(
            "removed permission rule '{}' and updated {}",
            target_rule.id,
            self.settings_path().display()
        ))
    }

    fn merged_policy_rules(&self) -> Vec<PolicyRule> {
        let mut rules = self
            .global_cfg
            .as_ref()
            .map(|g| g.policy_rules.clone())
            .unwrap_or_default();
        if (self.cfg.trust_project_config || self.cfg.explicit_config_path.is_some())
            && let Some(proj) = self.project_cfg.as_ref()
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
                glob.cache_ttl = Some(ttl);
                self.save_setting(key, None, &glob)?;
                let mut next = self.cfg.clone();
                next.cache_ttl = ttl;
                self.reconfigure_live(next).await?;
                format!("Saved cache_ttl = {ttl:?}")
            }
            "sandbox" => {
                if self.cfg.read_only {
                    return Err(CliError::Config(
                        "cannot modify sandbox under --sandbox read-only".to_owned(),
                    ));
                }
                let enabled = parse_bool_setting(trimmed)?;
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
            "fullscreen" | "mouse_scroll" | "markdown_line_numbers" => {
                return self.apply_tui_setting(key, trimmed, &mut glob);
            }
            other => {
                return self
                    .apply_numeric_or_endpoint_setting(other, trimmed, &mut glob)
                    .await;
            }
        };
        Ok(msg)
    }

    fn apply_tui_setting(
        &mut self,
        key: &str,
        trimmed: &str,
        glob: &mut FileConfig,
    ) -> Result<String, CliError> {
        let enabled = parse_bool_setting(trimmed)?;
        let tui_entry = glob.tui.get_or_insert_with(Default::default);
        match key {
            "fullscreen" => tui_entry.fullscreen = Some(enabled),
            "mouse_scroll" => tui_entry.mouse_scroll = Some(enabled),
            "markdown_line_numbers" => tui_entry.markdown_line_numbers = Some(enabled),
            other => return Err(CliError::Parse(format!("unknown setting '{other}'"))),
        }
        self.save_setting("tui", Some(key), glob)?;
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
                glob.max_tokens = Some(clamped);
                self.save_setting(key, None, glob)?;
                let mut next = self.cfg.clone();
                next.max_tokens = clamped;
                self.reconfigure_live(next).await?;
                format!("Saved max_tokens = {clamped}")
            }
            "max_turn_steps" => {
                let raw_val = trimmed.parse::<usize>().map_err(|_| {
                    CliError::Parse(
                        "max_turn_steps must be a non-negative integer (0 = unlimited)".to_owned(),
                    )
                })?;
                let effective = (raw_val > 0).then(|| raw_val.clamp(1, 256));
                glob.max_turn_steps = Some(effective.unwrap_or(0));
                self.save_setting(key, None, glob)?;
                let mut next = self.cfg.clone();
                next.max_turn_steps = effective;
                self.reconfigure_live(next).await?;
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
                self.save_setting(key, None, glob)?;
                let preserved_effort = self.cfg.thinking.effort;
                let mut next = resolve_live_target(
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
                    next.thinking = ThinkingConfig::disabled();
                }
                self.reconfigure_live(next).await?;
                format!(
                    "Saved base_url = {}",
                    new_url.as_deref().unwrap_or("(default)")
                )
            }
            other => return Err(CliError::Parse(format!("unknown setting '{other}'"))),
        };
        Ok(msg)
    }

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
        let (next_proj, next_trust) = if self.cfg.explicit_config_path.is_some() {
            if trust_project == Some(true) || self.cfg.trust_project_config {
                return Err(CliError::Config(
                    "cannot trust workspace config with --config".into(),
                ));
            }
            (Some(self.config_for_edit()?), false)
        } else {
            match trust_project {
                Some(true) => load_project_config_with_trust(
                    &self.cfg.workspace_root,
                    &self.cfg.medal_home,
                    true,
                    true,
                )?,
                Some(false) => {
                    next_explicit_cli_trust = false;
                    if self.cfg.medal_home.is_absolute() {
                        let store_path = default_trusted_projects_path(&self.cfg.medal_home);
                        if let Err(err) =
                            revoke_project_config_trust_at(&store_path, &self.cfg.workspace_root)
                        {
                            tracing::warn!(%err, path = %store_path.display(), "failed to revoke project config trust");
                        }
                    }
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
        next_cfg.sandbox_enabled = current.security.sandbox_enabled(p, g);
        let (mode, rules) = current.security.policy(p, g)?;
        next_cfg.policy_rules = rules;
        let trust_changed = next_trust != self.cfg.trust_project_config;
        if trust_changed {
            next_cfg.policy_mode = mode;
        }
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
        self.reconfigure_live(next_cfg).await?;
        self.baseline_policy_mode = mode;
        self.baseline_thinking = reloaded_baseline_thinking;
        if trust_changed {
            self.previous_non_plan_mode = (mode != PolicyMode::Plan).then_some(mode);
        }
        self.apply_reloaded_disk_state(glob, next_proj, auth, issues);
        let (mem_count, _) = self.reload_memory().await;
        Ok(format!(
            "reloaded config, auth, and {mem_count} memory file(s) (trust_project={next_trust})"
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
        self.global_discovery_generation = self.global_discovery_generation.wrapping_add(1);
        self.prune_stale_discoveries();
        self.refresh_completion_snapshot();
    }

    /// 返回指定提供商当前的防陈旧发现世代号 `(全局世代, 提供商世代)`。
    pub(crate) fn discovery_generation(&self, provider_id: &str) -> (u64, u64) {
        let norm = normalize_provider_id(provider_id);
        let p_gen = self.discovery_generations.get(&norm).copied().unwrap_or(0);
        (self.global_discovery_generation, p_gen)
    }

    fn bump_discovery_generation(&mut self, provider_id: &str) {
        let norm = normalize_provider_id(provider_id);
        let entry = self.discovery_generations.entry(norm).or_insert(0);
        *entry = entry.wrapping_add(1);
    }

    fn prune_stale_discoveries(&mut self) {
        let stale: Vec<String> = self
            .discoveries
            .iter()
            .filter(|(pid, probe)| {
                let norm = normalize_provider_id(pid);
                let saved = self.auth_store.get(&norm);
                let is_active = normalize_provider_id(&self.cfg.catalog_entry.provider_id) == norm
                    && (self.cfg.api_key.is_some()
                        || matches!(self.cfg.api_key_source, ApiKeySource::KeylessLocalGateway));
                let Some(cred) = saved else {
                    return !is_active;
                };
                if let Some(first) = probe.discovered_models.first() {
                    if let Some(saved_url) = cred.base_url()
                        && first.base_url.as_deref().is_some_and(|u| {
                            u.trim_end_matches('/') != saved_url.trim_end_matches('/')
                        })
                    {
                        return true;
                    }
                    if let Some(saved_proto) = cred.protocol()
                        && (cred.base_url().is_some()
                            || !matches!(norm.as_str(), "anthropic" | "openai" | "deepseek"))
                        && first.protocol != saved_proto
                    {
                        return true;
                    }
                }
                false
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

    /// 删除指定持久化历史会话（禁止删除当前活跃会话）。
    pub fn delete_saved_session(&self, sid: SessionId) -> Result<(), CliError> {
        if self.cfg.ephemeral {
            return Err(CliError::Config(
                "cannot delete sessions in --ephemeral mode".to_owned(),
            ));
        }
        if sid == self.wired.session_id {
            return Err(CliError::Config(
                "cannot delete the active session; switch to another session first".to_owned(),
            ));
        }
        let path = self.cfg.session_dir.join(format!("{sid}.jsonl"));
        std::fs::remove_file(&path)?;
        Ok(())
    }

    /// 重命名任意持久化历史会话（当前活跃会话同步更新运行时标题）。
    pub async fn rename_any_session(&self, sid: SessionId, title: &str) -> Result<(), CliError> {
        let clean = title.trim();
        if clean.is_empty() {
            return Err(CliError::Parse(
                "session title must not be empty".to_owned(),
            ));
        }
        if sid == self.wired.session_id {
            self.wired.handle.rename_session(clean).await?;
            return Ok(());
        }
        if self.cfg.ephemeral {
            return Err(CliError::Config(
                "cannot rename non-active sessions in --ephemeral mode".to_owned(),
            ));
        }
        let store = JsonlSessionStore::new(&self.cfg.session_dir);
        let entries = store.load_entries(&sid).await?;
        let state = SessionState::from_entries(sid, entries)?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        let entry = medal_protocol::SessionEntry::new(
            state.head(),
            now,
            medal_protocol::EntryPayload::SessionRenamed {
                title: clean.to_owned(),
            },
        );
        store.append(&sid, &entry).await?;
        Ok(())
    }

    /// 将任意会话（含当前活跃 `--ephemeral` 会话）导出为工作区根目录下的 Markdown 文件并返回文件路径。
    pub async fn export_any_session(&self, sid: SessionId) -> Result<PathBuf, CliError> {
        let entries = if sid == self.wired.session_id {
            self.wired.handle.active_branch().await?
        } else {
            if self.cfg.ephemeral {
                return Err(CliError::Config(
                    "cannot export non-active sessions in --ephemeral mode".to_owned(),
                ));
            }
            JsonlSessionStore::new(&self.cfg.session_dir)
                .load_entries(&sid)
                .await?
        };
        let state = SessionState::from_entries(sid, entries)?;
        let branch = state.active_branch()?;
        let rendered = render_export_content(&state, &branch, false)?;
        let full = sid.to_string();
        let short = &full[..full.len().min(8)];
        let out_path = self
            .cfg
            .workspace_root
            .join(format!("medal-export-{short}.md"));
        write_last_message_file(&out_path, &rendered)?;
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

    /// 运行期动态切换策略模式（供工具审批快捷键 `[e] auto-edit` 与临时模式恢复复用）。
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
        self.wired.handle.set_policy_mode(target).await?;
        if let Some(mode) = drain_local_ack(&mut self.wired.events, renderer, |evt| match evt {
            AgentEvent::PolicyModeChanged { current, .. } => Some(*current),
            _ => None,
        })
        .await?
        {
            if mode != PolicyMode::Plan {
                self.previous_non_plan_mode = Some(mode);
            }
            self.policy_mode = mode;
            self.cfg.policy_mode = mode;
        } else {
            return Err(CliError::Config("permission mode was not changed".into()));
        }
        Ok(())
    }

    /// 运行期动态切换推理思考深度（供自定义命令 `effort` 临时切换与恢复使用）。
    pub async fn set_thinking_live<S: CommandSink>(
        &mut self,
        thinking: ThinkingConfig,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        self.wired.handle.set_thinking(thinking).await?;
        if let Some(updated) = drain_local_ack(&mut self.wired.events, renderer, |evt| match evt {
            AgentEvent::ThinkingChanged { thinking } => Some(thinking.clone()),
            _ => None,
        })
        .await?
        {
            self.cfg.thinking = updated;
        } else {
            return Err(CliError::Config("thinking setting was not changed".into()));
        }
        Ok(())
    }

    /// 开启一条全新空会话（`/new` / `/clear`）。
    pub async fn new_session<S: CommandSink>(
        &mut self,
        model_override: Option<&str>,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        let mut next_cfg = if let Some(spec) = model_override {
            self.resolve_live_model(spec).await?
        } else {
            self.cfg.clone()
        };
        next_cfg.policy_mode = self.policy_mode;
        next_cfg.explicit_cli_model = false;
        next_cfg.explicit_cli_provider = false;
        next_cfg.explicit_cli_effort = false;
        next_cfg.explicit_cli_mode = false;
        let (provider, ready) = build_provider_for_interactive(&next_cfg)?;
        let opts = self.wiring_options();

        let next = spawn_wired_session_with_options(&next_cfg, provider, None, None, &opts).await?;
        self.wired.shutdown().await;
        self.wired = next;
        self.session_generation = self.session_generation.saturating_add(1);
        self.cfg = next_cfg;
        self.provider_ready = ready;
        renderer.set_pricing(self.cfg.catalog_entry.pricing);
        self.refresh_completion_snapshot();
        renderer.write_notice(&format!(
            "started fresh session {} (model={})",
            self.wired.session_id, self.cfg.model_id
        ))?;
        Ok(())
    }

    /// 切换并恢复另一条历史会话（`/resume <id>`），按 `[resume]` 配置自动对齐目标分支的模型、Provider、思考深度、策略模式与任务清单。
    #[allow(clippy::too_many_lines)]
    pub async fn switch_session<S: CommandSink>(
        &mut self,
        session_id: SessionId,
        fork_entry: Option<EntryId>,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        let mut next_cfg = self.cfg.clone();
        let mut warnings = Vec::new();
        let mut target_policy_mode = self.baseline_policy_mode;
        let current_is_ready = self.provider_ready && build_provider(&self.cfg).is_ok();

        if !self.cfg.ephemeral {
            let entries = JsonlSessionStore::new(&self.cfg.session_dir)
                .load_entries(&session_id)
                .await?;
            let resumed = resolve_resumed_session_settings(
                session_id,
                entries,
                fork_entry,
                &self.cfg.resume,
                ResumeCliOverrides {
                    read_only: self.cfg.read_only,
                    sandbox_enabled: self.cfg.sandbox_enabled,
                    ..ResumeCliOverrides::default()
                },
            )?;
            warnings.extend(resumed.warnings);

            if let Some(ref saved_model) = resumed.model {
                // 当历史会话未记录 provider（legacy 日志）时，始终重新按规范提供商解析，
                // 避免当前活跃自定义网关（同名模型）错误泄漏到旧会话。
                let should_resolve = saved_model != &self.cfg.model_id
                    || resumed.provider.is_none()
                    || resumed.provider.as_deref().is_some_and(|p| {
                        normalize_provider_id(p)
                            != normalize_provider_id(&self.cfg.catalog_entry.provider_id)
                    });
                if should_resolve {
                    let target_label = resumed
                        .provider
                        .as_deref()
                        .map_or_else(|| saved_model.clone(), |p| format!("{p}/{saved_model}"));
                    match self
                        .resolve_live_model_with_provider(resumed.provider.as_deref(), saved_model)
                        .await
                    {
                        Ok(candidate) => {
                            if build_provider(&candidate).is_ok() || !current_is_ready {
                                next_cfg = candidate;
                            } else {
                                warnings.push(format!(
                                    "resumed session model '{target_label}' has no configured credentials; keeping active model '{}/{}' (run /login or /model to switch)",
                                    self.cfg.catalog_entry.provider_id, self.cfg.model_id
                                ));
                            }
                        }
                        Err(err) => {
                            warnings.push(format!(
                                "failed to resolve resumed session model '{target_label}' ({err}); keeping active model '{}/{}'",
                                self.cfg.catalog_entry.provider_id, self.cfg.model_id
                            ));
                        }
                    }
                }
            }

            let desired_thinking = resumed
                .thinking
                .unwrap_or_else(|| self.baseline_thinking.clone());
            if next_cfg.catalog_entry.capabilities.supports_thinking
                || !desired_thinking.is_enabled()
            {
                next_cfg.thinking = desired_thinking;
            } else {
                next_cfg.thinking = ThinkingConfig::disabled();
            }

            if let Some(saved_mode) = resumed.policy_mode {
                target_policy_mode = saved_mode;
            }
        }

        if self.cfg.read_only {
            target_policy_mode = PolicyMode::Plan;
        }
        next_cfg.policy_mode = target_policy_mode;
        next_cfg.explicit_cli_model = false;
        next_cfg.explicit_cli_provider = false;
        next_cfg.explicit_cli_effort = false;
        next_cfg.explicit_cli_mode = false;
        let (provider, ready) = build_provider_for_interactive_with_shared(
            &next_cfg,
            self.reusable_http_client_for(&next_cfg),
        )?;
        let opts = self.wiring_options();

        let next = spawn_wired_session_with_options(
            &next_cfg,
            provider,
            Some(session_id),
            fork_entry,
            &opts,
        )
        .await?;
        self.wired.shutdown().await;
        self.wired = next;
        self.session_generation = self.session_generation.saturating_add(1);
        self.policy_mode = next_cfg.policy_mode;
        self.previous_non_plan_mode =
            (self.policy_mode != PolicyMode::Plan).then_some(self.policy_mode);
        self.cfg = next_cfg;
        self.provider_ready = ready;
        renderer.set_pricing(self.cfg.catalog_entry.pricing);
        self.refresh_completion_snapshot();
        renderer.write_notice(&format!(
            "resumed session {} (model={}/{}, mode={}, head={:?})",
            self.wired.session_id,
            self.cfg.catalog_entry.provider_id,
            self.cfg.model_id,
            format_policy_mode(self.policy_mode),
            self.wired.head_entry_id
        ))?;
        for warn in warnings {
            renderer.write_notice(&warn)?;
        }
        Ok(())
    }

    /// 在 `/fork` 或 `/rewind` 切换活跃分支后，从运行时权威快照同步思考配置、策略模式、模型/Provider 与任务清单。
    pub async fn sync_after_fork(&mut self) -> Result<medal_core::SessionSnapshot, CliError> {
        self.sync_after_fork_with_warnings()
            .await
            .map(|(snap, _)| snap)
    }

    /// 同 [`Self::sync_after_fork`]，同时返回同步过程中产生的凭据或回退告警，供 REPL 与 TUI 呈现。
    pub async fn sync_after_fork_with_warnings(
        &mut self,
    ) -> Result<(medal_core::SessionSnapshot, Vec<String>), CliError> {
        Box::pin(self.sync_after_fork_inner()).await
    }

    async fn sync_after_fork_inner(
        &mut self,
    ) -> Result<(medal_core::SessionSnapshot, Vec<String>), CliError> {
        let snap = self.wired.handle.snapshot().await?;
        self.wired.head_entry_id = snap.head_entry_id;
        self.wired.todo_store().set(snap.todos.clone());
        self.cfg.thinking = snap.thinking.clone();
        self.cfg.policy_mode = snap.policy_mode;
        self.policy_mode = snap.policy_mode;
        self.previous_non_plan_mode =
            (snap.policy_mode != PolicyMode::Plan).then_some(snap.policy_mode);

        let mut warnings = Vec::new();
        let effective_provider = match self.wired.handle.active_branch().await {
            Ok(entries) => match SessionState::from_entries(snap.session_id, entries) {
                Ok(state) => state.provider().map(str::to_owned),
                Err(_) => snap.provider.clone(),
            },
            Err(_) => snap.provider.clone(),
        };
        let provider_changed = effective_provider.as_deref().is_some_and(|p| {
            normalize_provider_id(p) != normalize_provider_id(&self.cfg.catalog_entry.provider_id)
        });
        let model_changed = snap.model != self.cfg.model_id;
        if model_changed || provider_changed {
            match self
                .resolve_live_model_with_provider(effective_provider.as_deref(), &snap.model)
                .await
            {
                Ok(mut target_cfg) => {
                    target_cfg.thinking = snap.thinking.clone();
                    target_cfg.policy_mode = snap.policy_mode;
                    match self.reconfigure_live_with_options(target_cfg, false).await {
                        Ok(()) => {
                            if !self.provider_ready {
                                warnings.push(format!(
                                    "rewound to model '{}/{}' without configured credentials (run /login or /model to switch)",
                                    self.cfg.catalog_entry.provider_id, self.cfg.model_id
                                ));
                            }
                        }
                        Err(err) => {
                            let warn = self
                                .install_unconfigured_after_fork_failure(
                                    &snap,
                                    effective_provider.as_deref(),
                                    &err.to_string(),
                                )
                                .await;
                            warnings.push(warn);
                        }
                    }
                }
                Err(err) => {
                    let warn = self
                        .install_unconfigured_after_fork_failure(
                            &snap,
                            effective_provider.as_deref(),
                            &err.to_string(),
                        )
                        .await;
                    warnings.push(warn);
                }
            }
        }
        self.refresh_completion_snapshot();
        Ok((snap, warnings))
    }

    async fn install_unconfigured_after_fork_failure(
        &mut self,
        snap: &medal_core::SessionSnapshot,
        provider_hint: Option<&str>,
        detail: &str,
    ) -> String {
        let mut fallback_cfg = self.cfg.clone();
        let entry = crate::config::build_effective_catalog_entry(
            &self.catalog,
            provider_hint,
            &snap.model,
            None,
        );
        let provider_id = entry.provider_id.clone();
        fallback_cfg.model_id.clone_from(&snap.model);
        fallback_cfg.catalog_entry = entry;
        fallback_cfg.api_key = None;
        fallback_cfg.api_key_source = ApiKeySource::Missing;
        fallback_cfg.thinking = snap.thinking.clone();
        fallback_cfg.policy_mode = snap.policy_mode;

        let provider: Arc<dyn medal_core::ModelProvider> = Arc::new(UnconfiguredProvider::new(
            &provider_id,
            &snap.model,
            fallback_cfg.catalog_entry.capabilities.clone(),
            detail.to_owned(),
        ));
        let spill_path = self.wired.spill_dir_path();
        let opts = self.wiring_options();
        if let Ok(sandbox) = build_sandbox_with_spill(&fallback_cfg, spill_path) {
            let policy = build_policy_engine(&fallback_cfg);
            if let Ok((registry, compactor)) = self
                .wired
                .rebuild_registry_and_compactor(&fallback_cfg, &provider, &sandbox, &policy, &opts)
                .await
            {
                let spec = build_reconfig_spec(
                    &fallback_cfg,
                    spill_path,
                    self.wired.is_interactive(),
                    provider,
                    compactor,
                    registry,
                    sandbox,
                    policy,
                    false,
                );
                let _ = self.wired.handle.reconfigure(spec).await;
            }
        }
        self.cfg = fallback_cfg;
        self.provider_ready = false;
        format!(
            "rewound to model '{provider_id}/{}' but failed to initialize provider ({detail}); run /login or /model to reconfigure",
            snap.model
        )
    }

    /// 从磁盘重新加载记忆文件与自定义 Markdown 命令，并在会话空闲时立即热更新系统提示词。
    ///
    /// 返回 `(加载的记忆文件数, 是否已实时应用到当前会话)`。
    pub async fn reload_memory(&mut self) -> (usize, bool) {
        if self.cfg.load_project_memory {
            self.cfg.memory_files =
                discover_memory_files(&self.cfg.medal_home, &self.cfg.workspace_root);
        } else {
            self.cfg.memory_files.clear();
        }
        if self.cfg.using_default_system_prompt {
            self.cfg.base_system_prompt =
                compose_default_base_prompt(&self.cfg.workspace_root, self.cfg.sandbox_enabled);
        }
        self.cfg.system_prompt = compose_system_prompt(
            &self.cfg.base_system_prompt,
            self.cfg.append_system_prompt.as_deref(),
            &self.cfg.memory_files,
        );
        let applied_live = self
            .wired
            .handle
            .update_system_prompt(self.cfg.system_prompt.clone())
            .await
            .is_ok();
        let custom_cmds = discover_custom_commands(&self.cfg.medal_home, &self.cfg.workspace_root);
        self.registry = SlashCommandRegistry::build(custom_cmds);
        self.refresh_completion_snapshot();
        (self.cfg.memory_files.len(), applied_live)
    }

    /// 沙箱开关等环境元信息变更后，若仍在使用内置默认提示词则实时同步 `<workspace_context>`。
    async fn refresh_default_prompt_live(&mut self) {
        if !self.cfg.using_default_system_prompt {
            return;
        }
        self.cfg.base_system_prompt =
            compose_default_base_prompt(&self.cfg.workspace_root, self.cfg.sandbox_enabled);
        self.cfg.system_prompt = compose_system_prompt(
            &self.cfg.base_system_prompt,
            self.cfg.append_system_prompt.as_deref(),
            &self.cfg.memory_files,
        );
        let _ = self
            .wired
            .handle
            .update_system_prompt(self.cfg.system_prompt.clone())
            .await;
    }

    /// 返回已完成登录或凭据配置的可用模型列表（`<provider>/<model>`）。
    pub fn ready_model_specs(&self) -> Vec<String> {
        let mut specs: Vec<String> = crate::tui_ops::collect_model_options_with_auth(self)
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
        let provider_ids = crate::tui_ops::collect_provider_ids(self);
        let next =
            CompletionSnapshot::build(&self.registry, model_ids, self.cfg.workspace_root.clone())
                .with_dynamic_metadata(provider_ids, qualified_model_ids);
        if let Ok(mut guard) = self.completion.write() {
            *guard = next;
        }
    }
}

fn model_needs_provider_qualification(
    options: &[medal_tui::ModelOption],
    opt: &medal_tui::ModelOption,
) -> bool {
    let dup = options
        .iter()
        .filter(|other| other.model_id == opt.model_id)
        .count()
        > 1;
    if dup {
        return true;
    }
    if !matches!(
        opt.provider_id.as_str(),
        "anthropic" | "openai" | "deepseek"
    ) {
        return true;
    }
    let lower = opt.model_id.to_ascii_lowercase();
    let inferred = if lower.starts_with("claude-") {
        "anthropic"
    } else if lower.starts_with("gpt-")
        || lower.starts_with("o1")
        || lower.starts_with("o3")
        || lower.starts_with("o4")
        || lower.starts_with("chatgpt-")
    {
        "openai"
    } else if lower.starts_with("deepseek-") {
        "deepseek"
    } else {
        return false;
    };
    opt.provider_id != inferred
}

fn collect_ready_model_ids(
    cfg: &ResolvedConfig,
    catalog: &ModelCatalog,
    auth_store: &AuthStore,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
) -> (Vec<String>, Vec<String>) {
    let options = crate::tui_ops::collect_model_options_from_parts(
        cfg,
        catalog,
        auth_store,
        global_cfg,
        project_cfg,
    );
    let mut ids = Vec::new();
    let mut qualified = Vec::new();
    for m in options.iter().filter(|m| m.auth_ready) {
        let q = format!("{}/{}", m.provider_id, m.model_id);
        qualified.push(q.clone());
        if model_needs_provider_qualification(&options, m) {
            ids.push(q);
        } else {
            ids.push(m.model_id.clone());
        }
    }
    ids.sort();
    ids.dedup();
    qualified.sort();
    qualified.dedup();
    (ids, qualified)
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

fn unique_rule_id(base: &str, existing: &[PolicyRule]) -> String {
    let base_clean = if base.trim().is_empty() {
        "user-rule"
    } else {
        base.trim()
    };
    if !existing.iter().any(|r| r.id == base_clean) {
        return base_clean.to_owned();
    }
    let mut seq = 2usize;
    loop {
        let candidate = format!("{base_clean}-{seq}");
        if !existing.iter().any(|r| r.id == candidate) {
            return candidate;
        }
        seq = seq.saturating_add(1);
    }
}

#[allow(clippy::too_many_arguments)]
fn build_reconfig_spec(
    cfg: &ResolvedConfig,
    spill_path: Option<&Path>,
    interactive: bool,
    provider: Arc<dyn medal_core::ModelProvider>,
    compactor: Arc<dyn medal_core::CompactionStrategy>,
    registry: Arc<medal_core::ToolRegistry>,
    sandbox: Arc<dyn medal_core::ExecutionSandbox>,
    policy: medal_core::PolicyEngine,
    record_audit_entries: bool,
) -> RuntimeReconfigSpec {
    let rt_cfg = build_runtime_config(cfg, spill_path, interactive);
    RuntimeReconfigSpec {
        model_id: cfg.catalog_entry.model_id.clone(),
        provider_id: Some(cfg.catalog_entry.provider_id.clone()),
        provider,
        compactor,
        budget: cfg.budget,
        max_tokens: cfg.max_tokens,
        thinking: cfg.thinking.clone(),
        cache_ttl: cfg.cache_ttl,
        max_turn_steps: cfg.max_turn_steps,
        max_turn_duration: None,
        max_provider_retries: None,
        max_token_continuations: None,
        max_todo_closure_nudges: None,
        doom_loop_warn_threshold: None,
        doom_loop_break_threshold: None,
        no_progress_warn_threshold: None,
        no_progress_break_threshold: None,
        max_consecutive_error_steps: None,
        synthesize_on_max_steps: None,
        restore_mode_on_fork: None,
        restore_bypass_modes_on_fork: None,
        read_only_locked: None,
        lock_model_on_fork: None,
        lock_thinking_on_fork: None,
        record_audit_entries,
        registry: Some(registry),
        sandbox: Some((sandbox, cfg.sandbox_enabled)),
        policy: Some(policy),
    }
    .with_runtime_config(&rt_cfg)
    .with_record_audit_entries(record_audit_entries)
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
