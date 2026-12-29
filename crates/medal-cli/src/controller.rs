//! 前端无关交互会话控制器：统一承载斜杠命令调度、模型热切换、会话切换与记忆重载。
//!
//! # 设计定位
//! Phase 1 的 `rustyline` REPL 与 Phase 2 规划的 `ratatui` 富终端 TUI 均只负责采集输入与渲染输出，
//! 所有会话状态演进、模型重装与命令分派全部收口在本模块，保持交互界面可无痛演进。

use std::sync::{Arc, RwLock};

use medal_core::{ModelSwitchSpec, SessionState, SessionStore};
use medal_protocol::{AgentEvent, EntryId, PolicyMode, SessionId, ThinkingConfig};
use medal_provider::{ModelCatalog, WireProtocol, gateway::discover_gateway_model};
use medal_store::JsonlSessionStore;

use crate::commands::builtin::drain_local_ack;
use crate::commands::{
    CommandAction, CommandExecContext, SlashCommandRegistry, discover_custom_commands,
};
use crate::config::{FileConfig, ResolvedConfig, resolve_model_override};
use crate::editor::{CompletionSnapshot, SharedCompletionState};
use crate::error::CliError;
use crate::memory::{compose_system_prompt, discover_memory_files};
use crate::render::CommandSink;
use crate::wiring::{
    WiredSession, build_coding_registry_and_compactor, build_policy_engine, build_provider,
    build_sandbox, spawn_wired_session,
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
    /// 统一切入并调度所有内建与自定义斜杠命令的注册表。
    pub registry: SlashCommandRegistry,
    /// 当前运行期实时策略模式。
    pub policy_mode: PolicyMode,
    /// 切入 `Plan` 前记住的非规划模式（便于 `/plan off` 精准恢复）。
    pub previous_non_plan_mode: Option<PolicyMode>,
    /// 与终端补全器共享的线程安全状态快照。
    pub completion: SharedCompletionState,
    /// 每次 `/new` 或 `/resume` 切换底层会话实例时递增的代际号（供 TUI 精确识别同 ID 重载）。
    pub session_generation: u64,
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
        let custom_commands = discover_custom_commands(&cfg.medal_home, &cfg.workspace_root);
        let registry = SlashCommandRegistry::build(custom_commands);
        let model_ids = collect_model_ids(&catalog);
        let completion = Arc::new(RwLock::new(CompletionSnapshot::build(
            &registry,
            model_ids,
            cfg.workspace_root.clone(),
        )));
        let policy_mode = cfg.policy_mode;
        let previous_non_plan_mode = (policy_mode != PolicyMode::Plan).then_some(policy_mode);

        Self {
            wired,
            cfg,
            global_cfg,
            project_cfg,
            catalog,
            registry,
            policy_mode,
            previous_non_plan_mode,
            completion,
            session_generation: 0,
        }
    }

    /// 返回绑定了共享补全状态的句柄，供 [`crate::editor::MedalHelper`] 使用。
    pub fn completion_state(&self) -> SharedCompletionState {
        Arc::clone(&self.completion)
    }

    /// 调度执行一条斜杠命令并在控制器内部处理 `SwitchModel` / `SwitchSession` / `NewSession` / `ReloadMemory`。
    pub async fn execute_slash<S: CommandSink>(
        &mut self,
        name: &str,
        args: &str,
        renderer: &mut S,
    ) -> Result<CommandAction, CliError> {
        let action = {
            let mut ctx = CommandExecContext {
                cfg: &mut self.cfg,
                catalog: &self.catalog,
                registry: &self.registry,
                handle: &self.wired.handle,
                events: &mut self.wired.events,
                renderer,
                session_id: self.wired.session_id,
                head_entry_id: &mut self.wired.head_entry_id,
                policy_mode: &mut self.policy_mode,
                previous_non_plan_mode: &mut self.previous_non_plan_mode,
            };
            self.registry.execute(name, args, &mut ctx).await?
        };

        match action {
            CommandAction::SwitchModel { model_spec } => {
                self.switch_model(&model_spec, renderer).await?;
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
                let count = self.reload_memory();
                renderer.write_notice(&format!(
                    "reloaded {count} memory file(s) and {} custom command(s) (applies to new sessions; /new to start one)",
                    self.registry.custom_command_count()
                ))?;
                Ok(CommandAction::Continue)
            }
            other => Ok(other),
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
        let mut next_cfg = resolve_model_override(
            &self.cfg,
            self.global_cfg.as_ref(),
            self.project_cfg.as_ref(),
            &self.catalog,
            model_spec,
            None,
            |k| std::env::var(k).ok(),
        )?;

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
            next_cfg = resolve_model_override(
                &self.cfg,
                self.global_cfg.as_ref(),
                self.project_cfg.as_ref(),
                &self.catalog,
                model_spec,
                None,
                |k| std::env::var(k).ok(),
            )?;
            self.catalog.insert(next_cfg.catalog_entry.clone());
        }

        Ok(next_cfg)
    }

    pub(crate) async fn install_model<S: CommandSink>(
        &mut self,
        mut next_cfg: ResolvedConfig,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        next_cfg.policy_mode = self.policy_mode;
        let provider = build_provider(&next_cfg)?;
        let sandbox = build_sandbox(&next_cfg)?;
        let mut policy = build_policy_engine(&next_cfg);
        policy.set_mode(self.policy_mode);
        let (registry, compactor) =
            build_coding_registry_and_compactor(&next_cfg, &provider, &sandbox, &policy).await?;

        self.wired
            .handle
            .switch_model(ModelSwitchSpec {
                model_id: next_cfg.catalog_entry.model_id.clone(),
                provider,
                compactor,
                budget: next_cfg.budget,
                max_tokens: next_cfg.max_tokens,
                thinking: next_cfg.thinking.clone(),
                cache_ttl: next_cfg.cache_ttl,
                registry: Some(registry),
            })
            .await?;

        drain_local_ack(&mut self.wired.events, renderer, |evt| match evt {
            AgentEvent::ModelChanged { .. } => Some(()),
            _ => None,
        })
        .await?
        .ok_or_else(|| CliError::Config("model was not changed".into()))?;

        renderer.set_pricing(next_cfg.catalog_entry.pricing);
        self.cfg = next_cfg;
        self.refresh_completion_snapshot();
        Ok(())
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
        let provider = build_provider(&next_cfg)?;

        let next = spawn_wired_session(&next_cfg, provider, None, None).await?;
        let _ = self.wired.handle.shutdown().await;
        self.wired = next;
        self.session_generation = self.session_generation.saturating_add(1);
        self.cfg = next_cfg;
        renderer.set_pricing(self.cfg.catalog_entry.pricing);
        self.refresh_completion_snapshot();
        renderer.write_notice(&format!(
            "started fresh session {} (model={})",
            self.wired.session_id, self.cfg.model_id
        ))?;
        Ok(())
    }

    /// 切换并恢复另一条历史会话（`/resume <id>`），自动对齐目标会话的最近模型。
    pub async fn switch_session<S: CommandSink>(
        &mut self,
        session_id: SessionId,
        fork_entry: Option<EntryId>,
        renderer: &mut S,
    ) -> Result<(), CliError> {
        let mut next_cfg = self.cfg.clone();
        if !self.cfg.ephemeral {
            let entries = JsonlSessionStore::new(&self.cfg.session_dir)
                .load_entries(&session_id)
                .await?;
            let state = SessionState::from_entries(session_id, entries)?;
            if let Some(session_model) = state.model()
                && session_model != self.cfg.model_id
            {
                next_cfg = self.resolve_live_model(session_model).await?;
            }
        }
        next_cfg.policy_mode = self.policy_mode;
        let provider = build_provider(&next_cfg)?;

        let next = spawn_wired_session(&next_cfg, provider, Some(session_id), fork_entry).await?;
        let _ = self.wired.handle.shutdown().await;
        self.wired = next;
        self.session_generation = self.session_generation.saturating_add(1);
        self.cfg = next_cfg;
        renderer.set_pricing(self.cfg.catalog_entry.pricing);
        self.refresh_completion_snapshot();
        renderer.write_notice(&format!(
            "resumed session {} (model={}, head={:?})",
            self.wired.session_id, self.cfg.model_id, self.wired.head_entry_id
        ))?;
        Ok(())
    }

    /// 从磁盘重新加载记忆文件与自定义 Markdown 命令，并返回最新加载的文件数量。
    pub fn reload_memory(&mut self) -> usize {
        if self.cfg.load_project_memory {
            self.cfg.memory_files =
                discover_memory_files(&self.cfg.medal_home, &self.cfg.workspace_root);
        } else {
            self.cfg.memory_files.clear();
        }
        self.cfg.system_prompt = compose_system_prompt(
            &self.cfg.base_system_prompt,
            self.cfg.append_system_prompt.as_deref(),
            &self.cfg.memory_files,
        );
        let custom_cmds = discover_custom_commands(&self.cfg.medal_home, &self.cfg.workspace_root);
        self.registry = SlashCommandRegistry::build(custom_cmds);
        self.refresh_completion_snapshot();
        self.cfg.memory_files.len()
    }

    fn refresh_completion_snapshot(&self) {
        let model_ids = collect_model_ids(&self.catalog);
        let next =
            CompletionSnapshot::build(&self.registry, model_ids, self.cfg.workspace_root.clone());
        if let Ok(mut guard) = self.completion.write() {
            *guard = next;
        }
    }
}

fn collect_model_ids(catalog: &ModelCatalog) -> Vec<String> {
    let mut ids: Vec<String> = catalog
        .list_entries(None)
        .into_iter()
        .map(|e| e.model_id.clone())
        .collect();
    ids.sort();
    ids.dedup();
    ids
}
