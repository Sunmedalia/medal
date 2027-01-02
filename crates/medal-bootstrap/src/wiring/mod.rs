//! 组合根依赖装配：将 6 个 Port Trait 的生产实现接入 [`AgentRuntime`]。

mod providers;
mod tools;
mod update;
pub(crate) use update::commit_runtime_at;
pub use update::{AppliedChange, ProviderUpdate, RuntimeChange, commit_runtime};

#[cfg(test)]
mod tests;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use medal_app::resume::{PreparedResume, PreparedSwitch};
use medal_core::{
    AgentRuntime, CompactionStrategy, ExecutionSandbox, HeuristicTokenEstimator, ModelProvider,
    PolicyEngine, RuntimeConfig, RuntimeDeps, SessionHandle, SessionStore, TokenEstimator,
    ToolRegistry,
};
use medal_protocol::{AgentEvent, EntryId, SessionId};
use medal_provider::{ModelCatalog, build_shared_http_client};
use medal_store::{JsonlSessionStore, MemorySessionStore};
use medal_tools::{BackgroundShellManager, FileReadTracker, SkillStore, TodoStore};
use tempfile::TempDir;
use tokio::sync::mpsc;

use crate::auth::AuthStore;
use crate::config::{FileConfig, ResolvedConfig, ResumePrompt};
use crate::error::CliError;

pub use medal_app::history::{resolve_entry_id_prefix, resolve_session_id_prefix};
pub use providers::{
    build_policy_engine, build_provider, build_provider_for_interactive,
    build_provider_for_interactive_with_shared, build_provider_with_shared_client, build_sandbox,
    build_sandbox_with_spill,
};
pub use tools::skill_records_from_skills;
pub use tools::{
    build_coding_registry_and_compactor, build_coding_registry_and_compactor_with_options,
    build_coding_registry_and_compactor_with_shared,
    build_coding_registry_and_compactor_with_spill, build_runtime_config,
};

/// 控制会话工具装配与交互能力的扩展选项（默认按非交互模式装配，保持无头调用安全）。
#[derive(Debug, Clone, Default)]
pub struct SessionWiringOptions {
    /// 是否为交互式 TUI / REPL 会话（开启时注册 `ask_user` 并允许向用户提问）。
    pub interactive: bool,
    /// 是否在新会话首条消息后后台异步调用 AI 生成简短会话标题（默认 `false`，避免干扰脚本测试）。
    pub auto_title: bool,
    /// 可选模型目录，用于子代理按 `model` 参数路由至轻快模型。
    pub catalog: Option<ModelCatalog>,
    /// 可选已保存凭据存储，用于子代理跨提供商安全解析密钥。
    pub auth_store: Option<AuthStore>,
    /// 可选全局配置层快照。
    pub global_cfg: Option<FileConfig>,
    /// 可选项目配置层快照。
    pub project_cfg: Option<FileConfig>,
}

/// 装配完毕、随时可接收交互指令的运行时会话句柄打包结构体。
pub struct WiredSession {
    /// 用于发送 `Prompt` / `Steer` / `Cancel` / `ApproveTool` 等协议指令的句柄。
    pub handle: SessionHandle,
    published_adapters: medal_core::RuntimeRevision,
    /// 下行无损事件流接收端。
    pub events: mpsc::Receiver<AgentEvent>,
    /// 当前会话唯一 ID。
    pub session_id: SessionId,
    /// 当前活跃分支头节点 ID（用于状态展示与 `--fork` 参考）。
    pub head_entry_id: Option<EntryId>,
    /// 会话专属截断输出落盘临时目录（随会话释放自动清理，不污染工作区）。
    spill_dir: Option<Arc<TempDir>>,
    /// 会话级后台沙箱 Shell 管理器（退出或切换会话时统一清理进程组）。
    bg_shells: Arc<BackgroundShellManager>,
    /// 会话级共享文件已读快照追踪器（跨 `/model`、沙箱重建与热重载持久化，防止静默重置）。
    file_tracker: Arc<FileReadTracker>,
    /// 会话级共享任务清单状态存储（跨热重载保持 `todo_write` / `todo_read` 一致）。
    todo_store: Arc<TodoStore>,
    /// 会话级共享 Skill 只读元数据存储（跨 `/skills reload` 与热重载保持 `load_skill` 一致）。
    skill_store: Arc<SkillStore>,
    /// 当前运行时沙箱中实际挂载的外部 Skill 只读根目录快照（仅在会话启动或 `commit_runtime` 成功后更新）。
    applied_external_skill_roots: Vec<PathBuf>,
    /// 当前运行时工具注册表中是否已实际注册 `load_skill` 工具。
    load_skill_registered: bool,
    /// 当前活跃会话绑定的模型提供者句柄（供仅变更沙箱/工具/提示词的轻量重载复用）。
    provider: Arc<dyn ModelProvider>,
    /// 可跨主 Provider 与子代理模型解析器复用的共享 HTTP 连接池。
    shared_http_client: Option<reqwest::Client>,
    /// 当前会话是否处于交互模式（用于 `/model`、`/new`、`/resume` 重装时保持一致）。
    interactive: bool,
    /// 是否在新建会话首条消息后开启 AI 异步标题生成（供 `/new` 继承）。
    auto_title: bool,
}

impl WiredSession {
    /// 返回当前会话的工具截断落盘目录路径（如已创建）。
    pub fn spill_dir(&self) -> Option<&Path> {
        self.spill_dir_path()
    }

    /// 返回当前会话的工具截断落盘目录路径（如已创建）。
    pub fn spill_dir_path(&self) -> Option<&Path> {
        self.spill_dir.as_deref().map(TempDir::path)
    }

    /// 返回当前会话共享的后台 Shell 管理器句柄。
    pub fn bg_shells(&self) -> Arc<BackgroundShellManager> {
        Arc::clone(&self.bg_shells)
    }

    /// 返回当前会话共享的后台 Shell 管理器句柄（语义别名，便于上层统一调用）。
    pub fn bg_shell_manager(&self) -> Arc<BackgroundShellManager> {
        Arc::clone(&self.bg_shells)
    }

    /// 返回当前会话共享的 [`FileReadTracker`] 句柄。
    pub fn file_tracker(&self) -> Arc<FileReadTracker> {
        Arc::clone(&self.file_tracker)
    }

    /// 清空当前会话的文件已读快照（适用于 `/rewind` 或 `/compact` 之后重置快照基线）。
    pub fn clear_file_tracker(&self) {
        self.file_tracker.clear();
    }

    /// 返回当前会话共享的 [`TodoStore`] 句柄。
    pub fn todo_store(&self) -> Arc<TodoStore> {
        Arc::clone(&self.todo_store)
    }

    /// 当前工具注册表的技能快照。技能重载后重新获取以读取新一代记录。
    pub fn skill_store(&self) -> Arc<SkillStore> {
        Arc::clone(&self.skill_store)
    }

    /// 返回当前运行时沙箱实际应用的外部 Skill 只读根目录列表。
    pub fn applied_external_skill_roots(&self) -> &[PathBuf] {
        &self.applied_external_skill_roots
    }

    /// 返回当前运行时工具注册表是否已实际注册 `load_skill` 工具。
    pub const fn has_load_skill_tool(&self) -> bool {
        self.load_skill_registered
    }

    pub fn record_skill_runtime_state(
        &mut self,
        external_roots: Vec<PathBuf>,
        load_skill_registered: bool,
    ) {
        self.applied_external_skill_roots = external_roots;
        self.load_skill_registered = load_skill_registered;
    }

    /// 返回当前活跃会话绑定的 [`ModelProvider`] 句柄。
    pub fn provider(&self) -> Arc<dyn ModelProvider> {
        Arc::clone(&self.provider)
    }

    pub fn set_provider(&mut self, provider: Arc<dyn ModelProvider>) {
        self.provider = provider;
    }

    /// 返回当前会话缓存的共享 [`reqwest::Client`] 连接池（如有）。
    pub fn shared_http_client(&self) -> Option<reqwest::Client> {
        self.shared_http_client.clone()
    }

    /// Reuse the pool only for compatible network and trust settings.
    pub fn reusable_http_client_for(
        &self,
        base: &ResolvedConfig,
        target: &ResolvedConfig,
    ) -> Option<reqwest::Client> {
        providers::can_reuse_http_pool(base, target)
            .then(|| self.shared_http_client())
            .flatten()
    }

    /// 在模型切换、沙箱切换或配置热重载时重建工具注册表与压缩器，同时完整保留本会话共享的
    /// [`FileReadTracker`]、[`TodoStore`]、[`BackgroundShellManager`] 与 HTTP 连接池。
    pub async fn rebuild_registry_and_compactor(
        &self,
        cfg: &ResolvedConfig,
        provider: &Arc<dyn ModelProvider>,
        sandbox: &Arc<dyn ExecutionSandbox>,
        policy: &PolicyEngine,
        opts: &SessionWiringOptions,
    ) -> Result<(Arc<ToolRegistry>, Arc<dyn CompactionStrategy>), CliError> {
        build_coding_registry_and_compactor_with_shared(
            cfg,
            provider,
            sandbox,
            policy,
            self.spill_dir_path(),
            Arc::clone(&self.bg_shells),
            Arc::clone(&self.file_tracker),
            Arc::clone(&self.todo_store),
            Arc::clone(&self.skill_store),
            self.shared_http_client.clone(),
            opts,
        )
        .await
    }

    /// 当前会话是否启用了交互式能力（如 `ask_user`）。
    pub const fn is_interactive(&self) -> bool {
        self.interactive
    }

    /// 当前会话是否启用了 AI 异步会话标题生成。
    pub const fn is_auto_title_enabled(&self) -> bool {
        self.auto_title
    }

    /// 优雅终止所有后台沙箱进程组并关闭运行时 Actor。
    pub async fn shutdown(&self) {
        self.bg_shells.stop_all().await;
        let _ = self.handle.shutdown().await;
    }
}

impl fmt::Debug for WiredSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WiredSession")
            .field("session_id", &self.session_id)
            .field("head_entry_id", &self.head_entry_id)
            .finish_non_exhaustive()
    }
}

/// 注入外部 [`ModelProvider`] 并装配完整的 [`AgentRuntime`]，支持新建、恢复与分叉会话（默认非交互模式）。
pub async fn spawn_wired_session(
    cfg: &ResolvedConfig,
    provider: Arc<dyn ModelProvider>,
    resume: Option<SessionId>,
    fork: Option<EntryId>,
) -> Result<WiredSession, CliError> {
    spawn_wired_session_with_options(
        cfg,
        provider,
        resume,
        fork,
        &SessionWiringOptions::default(),
    )
    .await
}

/// 同 [`spawn_wired_session`]，额外接收 [`SessionWiringOptions`]（交互模式与子代理模型目录路由）。
pub async fn spawn_wired_session_with_options(
    cfg: &ResolvedConfig,
    provider: Arc<dyn ModelProvider>,
    resume: Option<SessionId>,
    fork: Option<EntryId>,
    opts: &SessionWiringOptions,
) -> Result<WiredSession, CliError> {
    if fork.is_some() && resume.is_none() {
        return Err(CliError::Config(
            "--fork requires --resume <session_id>".to_owned(),
        ));
    }
    let start = match resume {
        Some(session_id) => SessionStartMode::ResumeId { session_id, fork },
        None => SessionStartMode::New,
    };
    spawn_wired_session_inner(cfg, provider, start, opts).await
}

/// 在单次读盘/回放产出的 [`PreparedResume`] 上直接装配并启动运行时，避免重复读取与回放 JSONL。
pub async fn spawn_wired_session_prepared(
    cfg: &ResolvedConfig,
    provider: Arc<dyn ModelProvider>,
    prepared: PreparedResume,
    opts: &SessionWiringOptions,
) -> Result<WiredSession, CliError> {
    spawn_wired_session_inner(
        cfg,
        provider,
        SessionStartMode::Prepared(Box::new(prepared)),
        opts,
    )
    .await
}

/// Start a prepared switch. A reload consumes its previous actor via handoff.
/// The caller shuts down a different previous session after this succeeds.
pub async fn spawn_session_switch(
    cfg: &ResolvedConfig,
    provider: Arc<dyn ModelProvider>,
    current: Option<&WiredSession>,
    switch: PreparedSwitch,
    opts: &SessionWiringOptions,
) -> Result<WiredSession, CliError> {
    match switch {
        PreparedSwitch::Resume(prepared) => {
            spawn_wired_session_inner(cfg, provider, SessionStartMode::Prepared(prepared), opts)
                .await
        }
        PreparedSwitch::Reload {
            state,
            settings,
            fork,
        } => {
            let current = current
                .ok_or_else(|| CliError::Config("reload requires an active session".into()))?;
            reload_wired_session(cfg, provider, current, &state, *settings, fork, opts).await
        }
    }
}

/// Resolve adapters before taking over the existing actor's lease.
pub async fn reload_wired_session(
    cfg: &ResolvedConfig,
    provider: Arc<dyn ModelProvider>,
    current: &WiredSession,
    state: &medal_core::SessionState,
    settings: medal_app::resume::ResumedSessionSettings,
    fork: Option<EntryId>,
    opts: &SessionWiringOptions,
) -> Result<WiredSession, CliError> {
    if current.session_id != state.session_id() {
        return Err(CliError::Config("reload session mismatch".into()));
    }
    if let Some(target) = fork
        && state.get(target).is_none()
    {
        return Err(CliError::Config(format!(
            "fork target entry '{target}' not found in session '{}'",
            state.session_id()
        )));
    }
    spawn_wired_session_inner(
        cfg,
        provider,
        SessionStartMode::Reload {
            handle: current.handle.clone(),
            shells: current.bg_shells(),
            revision: state.revision(),
            settings: Box::new(settings),
            fork,
        },
        opts,
    )
    .await
}
enum SessionStartMode {
    Reload {
        handle: SessionHandle,
        shells: Arc<BackgroundShellManager>,
        revision: medal_core::SessionRevision,
        settings: Box<medal_app::resume::ResumedSessionSettings>,
        fork: Option<EntryId>,
    },
    New,
    ResumeId {
        session_id: SessionId,
        fork: Option<EntryId>,
    },
    Prepared(Box<PreparedResume>),
}

#[allow(clippy::too_many_lines)]
async fn spawn_wired_session_inner(
    cfg: &ResolvedConfig,
    provider: Arc<dyn ModelProvider>,
    start: SessionStartMode,
    opts: &SessionWiringOptions,
) -> Result<WiredSession, CliError> {
    let reviewer = crate::reviewer::build(cfg, opts.catalog.as_ref(), &cfg.approval.provider)?;
    let is_resume = !matches!(start, SessionStartMode::New);
    let active_provider = Arc::clone(&provider);
    let RuntimeBundle {
        mut runtime_cfg,
        deps,
        spill_dir,
        bg_shells,
        file_tracker,
        todo_store,
        skill_store,
        shared_http_client,
    } = build_runtime_bundle(cfg, provider, opts).await?;
    runtime_cfg.sandbox_locked_on = cfg.security.sandbox == Some(true);
    if is_resume {
        match cfg.resume_prompt {
            ResumePrompt::Saved => {}
            ResumePrompt::Replace => {
                runtime_cfg.projection.system_prompt_override = Some(cfg.system_prompt.clone());
            }
            ResumePrompt::Append => {
                runtime_cfg
                    .projection
                    .system_prompt_suffix
                    .clone_from(&cfg.append_system_prompt);
            }
        }
    } else {
        // 新建会话启动时的 `--model` / `--effort` / `--mode` 仅代表初始值，不应锁死会话内后续 `/rewind`；
        // `read_only_locked` 与 `restore_bypass_modes_on_fork` 仍始终受安全策略强制约束。
        runtime_cfg.restore_mode_on_fork = cfg.resume.restore_mode;
        runtime_cfg.lock_model_on_fork = !cfg.resume.restore_model;
        runtime_cfg.lock_thinking_on_fork = !cfg.resume.restore_effort;
        // 首次打开新对话或 `/new` 不立即创建磁盘会话文件，待用户发出首条消息后再落盘。
        runtime_cfg.defer_session_persistence = !cfg.ephemeral;
        // 交互式持久化会话在首条消息后异步由 AI 总结生成简短会话标题（不干扰脚本/无头测试）。
        runtime_cfg.auto_title = opts.auto_title && !cfg.ephemeral;
    }

    // Pre-validate reviewer/sandbox compatibility before taking over an existing actor's lease.
    if reviewer.is_some()
        && (runtime_cfg.is_subagent
            || !runtime_cfg.sandbox_enabled
            || !deps.sandbox.is_os_sandboxed()
            || matches!(
                deps.policy.mode(),
                medal_protocol::PolicyMode::Yolo | medal_protocol::PolicyMode::BypassApprovals
            ))
    {
        return Err(CliError::Config(
            "delegated approval requires OS isolation and standard, auto-edit or plan mode".into(),
        ));
    }
    let is_reload = matches!(start, SessionStartMode::Reload { .. });
    let wrap_reload_err = |err: CliError| {
        if is_reload {
            CliError::Config(format!(
                "previous session closed during reload; resume this session: {err}"
            ))
        } else {
            err
        }
    };

    let (fork, prehydrated_todos, (handle, mut events)) = match start {
        SessionStartMode::New => (
            None,
            None,
            AgentRuntime::spawn_new(runtime_cfg, deps).await?,
        ),
        SessionStartMode::ResumeId { session_id, fork } => (
            fork,
            None,
            AgentRuntime::resume(session_id, runtime_cfg, deps).await?,
        ),
        SessionStartMode::Reload {
            handle,
            shells,
            revision,
            settings,
            fork,
        } => {
            let prepared = handle.handoff_if_current(revision).await?;
            shells.stop_all().await;
            (
                fork,
                Some(settings.todos),
                AgentRuntime::resume_prepared(prepared, runtime_cfg, deps)
                    .await
                    .map_err(|e| wrap_reload_err(e.into()))?,
            )
        }
        SessionStartMode::Prepared(prepared) => {
            let PreparedResume {
                session,
                fork_entry,
                settings,
            } = *prepared;
            let spawned = AgentRuntime::resume_prepared(session, runtime_cfg, deps).await?;
            (fork_entry, Some(settings.todos), spawned)
        }
    };

    if reviewer.is_some()
        && let Err(err) = handle.set_reviewer(reviewer).await
    {
        let _ = handle.shutdown().await;
        return Err(wrap_reload_err(err.into()));
    }
    let session_id = handle.session_id();
    let mut head_entry_id = match events.recv().await {
        Some(AgentEvent::SessionReady { head_entry_id, .. }) => head_entry_id,
        other => {
            bg_shells.stop_all().await;
            let _ = handle.shutdown().await;
            return Err(wrap_reload_err(CliError::Config(format!(
                "expected SessionReady event on startup, got {other:?}"
            ))));
        }
    };

    if let Some(target_entry) = fork {
        head_entry_id = apply_initial_fork(&handle, session_id, target_entry)
            .await
            .map_err(wrap_reload_err)?;
    }

    if let Some(todos) = prehydrated_todos {
        todo_store.set(todos);
    } else if is_resume {
        match handle.status().await {
            Ok(snap) => {
                todo_store.set(snap.todos);
            }
            Err(err) => {
                tracing::warn!(%err, "failed to hydrate TodoStore from resumed session snapshot");
            }
        }
    }

    let applied_external_skill_roots = cfg.external_skill_roots();
    let load_skill_registered = cfg.load_skills && skill_store.has_model_skills();
    Ok(WiredSession {
        published_adapters: handle.runtime_state().adapters,
        handle,
        events,
        session_id,
        head_entry_id,
        spill_dir,
        bg_shells,
        file_tracker,
        todo_store,
        skill_store,
        applied_external_skill_roots,
        load_skill_registered,
        provider: active_provider,
        shared_http_client,
        interactive: opts.interactive,
        auto_title: opts.auto_title,
    })
}

fn create_session_spill_dir() -> Option<Arc<TempDir>> {
    match tempfile::Builder::new().prefix("medal-spill-").tempdir() {
        Ok(dir) => Some(Arc::new(dir)),
        Err(err) => {
            tracing::warn!(error = %err, "failed to create session tool spill directory");
            None
        }
    }
}

struct RuntimeBundle {
    runtime_cfg: RuntimeConfig,
    deps: RuntimeDeps,
    spill_dir: Option<Arc<TempDir>>,
    bg_shells: Arc<BackgroundShellManager>,
    file_tracker: Arc<FileReadTracker>,
    todo_store: Arc<TodoStore>,
    skill_store: Arc<SkillStore>,
    shared_http_client: Option<reqwest::Client>,
}

async fn build_runtime_bundle(
    cfg: &ResolvedConfig,
    provider: Arc<dyn ModelProvider>,
    opts: &SessionWiringOptions,
) -> Result<RuntimeBundle, CliError> {
    let store: Arc<dyn SessionStore> = if cfg.ephemeral {
        Arc::new(MemorySessionStore::new())
    } else {
        Arc::new(JsonlSessionStore::new(&cfg.session_dir))
    };
    let spill_dir = create_session_spill_dir();
    let spill_path = spill_dir.as_deref().map(TempDir::path);
    let sandbox = build_sandbox_with_spill(cfg, spill_path)?;
    let policy = build_policy_engine(cfg);
    let estimator: Arc<dyn TokenEstimator> = Arc::new(HeuristicTokenEstimator);
    let bg_shells = Arc::new(BackgroundShellManager::new());
    let history = medal_store::snapshots::WorkspaceSnapshots::new(
        (!cfg.ephemeral).then(|| cfg.session_dir.clone()),
    );
    let file_tracker = Arc::new(
        (if cfg.strict_read_before_edit {
            FileReadTracker::strict()
        } else {
            FileReadTracker::new()
        })
        .with_history(Arc::new(history)),
    );
    let todo_store = Arc::new(TodoStore::new());
    let skill_store = Arc::new(SkillStore::with_records(skill_records_from_skills(
        &cfg.skills,
    )));
    let shared_http_client =
        build_shared_http_client(&cfg.http_client_config(), cfg.base_url.as_deref()).ok();
    let (registry, compactor) = build_coding_registry_and_compactor_with_shared(
        cfg,
        &provider,
        &sandbox,
        &policy,
        spill_path,
        Arc::clone(&bg_shells),
        Arc::clone(&file_tracker),
        Arc::clone(&todo_store),
        Arc::clone(&skill_store),
        shared_http_client.clone(),
        opts,
    )
    .await?;

    let runtime_cfg = build_runtime_config(cfg, spill_path, opts.interactive);

    let deps = RuntimeDeps {
        provider,
        store,
        sandbox,
        registry,
        policy,
        hooks: Vec::new(),
        compactor,
        estimator,
    };

    Ok(RuntimeBundle {
        runtime_cfg,
        deps,
        spill_dir,
        bg_shells,
        file_tracker,
        todo_store,
        skill_store,
        shared_http_client,
    })
}

async fn apply_initial_fork(
    handle: &SessionHandle,
    session_id: SessionId,
    target_entry: EntryId,
) -> Result<Option<EntryId>, CliError> {
    match handle.fork_confirmed(target_entry).await {
        Ok(head) => Ok(Some(head)),
        Err(err) => {
            let _ = handle.shutdown().await;
            Err(CliError::Config(format!(
                "failed to fork session '{session_id}' at '{target_entry}': {err}"
            )))
        }
    }
}
