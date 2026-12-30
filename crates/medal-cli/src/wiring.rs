//! 组合根依赖装配：将 6 个 Port Trait 的生产实现接入 [`AgentRuntime`]。

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use medal_core::{
    AgentRuntime, CompactionStrategy, CoreError, ExecutionSandbox, HeuristicTokenEstimator,
    ModelCompactor, ModelProvider, PolicyConfig, PolicyEngine, ProjectionConfig,
    ProtectedPathPolicy, RulePolicy, RuntimeConfig, RuntimeDeps, SessionHandle, SessionStore,
    ShellPrefixPolicy, SubagentModelResolver, SubagentResolvedModel, SubagentSpawner,
    TokenEstimator, ToolRegistry, TruncationConfig, subagent::DEFAULT_SUBAGENT_MAX_CONCURRENCY,
};
use medal_protocol::{AgentEvent, EntryId, SessionEntry, SessionId, SessionMeta};
use medal_provider::{
    ModelCatalog, UnconfiguredProvider, build_provider_from_catalog_entry_with_keyless,
};
use medal_sandbox::{
    NoopSandbox, SandboxEnvPolicy, SandboxOptions, default_sandbox_for_platform_with_options,
};
use medal_store::{JsonlSessionStore, MemorySessionStore};
use medal_tools::{BackgroundShellManager, CodingToolpack};
use tempfile::TempDir;
use tokio::sync::mpsc;

use crate::auth::AuthStore;
use crate::config::{
    ApiKeySource, FileConfig, ResolvedConfig, ResumePrompt, resolve_model_override_with_auth,
};
use crate::error::CliError;

/// 控制会话工具装配与交互能力的扩展选项（默认按非交互模式装配，保持无头调用安全）。
#[derive(Debug, Clone, Default)]
pub struct SessionWiringOptions {
    /// 是否为交互式 TUI / REPL 会话（开启时注册 `ask_user` 并允许向用户提问）。
    pub interactive: bool,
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
    /// 当前会话是否处于交互模式（用于 `/model`、`/new`、`/resume` 重装时保持一致）。
    interactive: bool,
}

impl WiredSession {
    /// 返回当前会话的工具截断落盘目录路径（如已创建）。
    pub fn spill_dir_path(&self) -> Option<&Path> {
        self.spill_dir.as_deref().map(TempDir::path)
    }

    /// 返回当前会话共享的后台 Shell 管理器句柄。
    pub fn bg_shells(&self) -> Arc<BackgroundShellManager> {
        Arc::clone(&self.bg_shells)
    }

    /// 当前会话是否启用了交互式能力（如 `ask_user`）。
    pub const fn is_interactive(&self) -> bool {
        self.interactive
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

/// 根据 [`ResolvedConfig`] 与 `models.dev` / 内置目录条目构建具体的 [`ModelProvider`]。
pub fn build_provider(cfg: &ResolvedConfig) -> Result<Arc<dyn ModelProvider>, CliError> {
    let allow_keyless = matches!(cfg.api_key_source, ApiKeySource::KeylessLocalGateway);
    Ok(build_provider_from_catalog_entry_with_keyless(
        &cfg.catalog_entry,
        cfg.api_key.clone(),
        cfg.base_url.clone(),
        allow_keyless,
    )?)
}

/// 为交互式 TUI 构造 [`ModelProvider`]：缺密钥或未知提供商缺端点时返回占位实现并标记 `ready = false`。
pub fn build_provider_for_interactive(
    cfg: &ResolvedConfig,
) -> Result<(Arc<dyn ModelProvider>, bool), CliError> {
    match build_provider(cfg) {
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

/// 根据沙箱开关选择当前平台最优 [`ExecutionSandbox`]（macOS Seatbelt / Linux `bwrap` / `NoopSandbox`）。
pub fn build_sandbox(cfg: &ResolvedConfig) -> Result<Arc<dyn ExecutionSandbox>, CliError> {
    build_sandbox_with_spill(cfg, None)
}

/// 同 [`build_sandbox`]，可选将截断落盘目录注册为仅限只读的路径白名单。
pub fn build_sandbox_with_spill(
    cfg: &ResolvedConfig,
    spill_dir: Option<&Path>,
) -> Result<Arc<dyn ExecutionSandbox>, CliError> {
    let read_only_roots: Vec<PathBuf> = spill_dir.into_iter().map(Path::to_path_buf).collect();
    let mut extra_scrub = cfg.sandbox_prefs.extra_scrub_env.clone();
    if let ApiKeySource::EnvVar { var_name, .. } = &cfg.api_key_source
        && !extra_scrub.contains(var_name)
    {
        extra_scrub.push(var_name.clone());
    }
    let env_policy = SandboxEnvPolicy {
        scrub_secrets: cfg.sandbox_prefs.scrub_secrets,
        pass_through: cfg.sandbox_prefs.pass_env.clone(),
        extra_scrub,
    };

    if cfg.sandbox_enabled {
        let options = SandboxOptions {
            read_only_roots,
            extra_writable_paths: if cfg.read_only {
                Vec::new()
            } else {
                cfg.sandbox_prefs.extra_writable_paths.clone()
            },
            allow_git_write: cfg.sandbox_prefs.allow_git_write && !cfg.read_only,
            allow_loopback: cfg.sandbox_prefs.allow_loopback,
            include_dev_caches: cfg.sandbox_prefs.include_dev_caches && !cfg.read_only,
            env_policy,
            allowed_domains: cfg.sandbox_prefs.allowed_domains.clone(),
        };
        Ok(default_sandbox_for_platform_with_options(
            &cfg.workspace_root,
            options,
        )?)
    } else {
        Ok(Arc::new(
            NoopSandbox::with_read_only_roots(&cfg.workspace_root, read_only_roots)?
                .with_env_policy(env_policy),
        ))
    }
}

struct ReadOnlySandboxPolicy;

impl medal_core::Policy for ReadOnlySandboxPolicy {
    fn name(&self) -> &'static str {
        "read-only-sandbox"
    }

    fn evaluate(&self, ctx: &medal_core::PolicyContext<'_>) -> medal_core::PolicyVerdict {
        use medal_protocol::CapabilityKind;
        match ctx.spec.capability {
            CapabilityKind::Pure | CapabilityKind::FsRead => medal_core::PolicyVerdict::Abstain,
            _ => medal_core::PolicyVerdict::HardDeny {
                reason: "disabled by --sandbox read-only".to_owned(),
            },
        }
    }
}

/// 组装默认权限策略引擎：安全基线 + `.env`/私钥硬写保护 + 常见开发只读命令白名单 + 用户规则。
pub fn build_policy_engine(cfg: &ResolvedConfig) -> PolicyEngine {
    let mut engine = PolicyEngine::new(PolicyConfig::safe_defaults()).with_mode(cfg.policy_mode);
    let protected_paths = if cfg.sandbox_prefs.allow_git_write && !cfg.read_only {
        ProtectedPathPolicy::default_write_protection_allowing_git()
    } else {
        ProtectedPathPolicy::default_write_protection()
    };
    engine.prepend_policy(Arc::new(protected_paths));
    engine.prepend_policy(Arc::new(ShellPrefixPolicy::safe_dev_defaults()));
    // 显式 Ask / Allow 优先于内置白名单和能力默认值，Deny / HardDeny 仍全链路优先。
    engine.prepend_policy(Arc::new(RulePolicy::new(cfg.policy_rules.clone())));
    if cfg.read_only {
        engine.prepend_policy(Arc::new(ReadOnlySandboxPolicy));
    }
    engine
}

struct CatalogSubagentModelResolver {
    base_cfg: ResolvedConfig,
    base_provider: Arc<dyn ModelProvider>,
    catalog: ModelCatalog,
    auth_store: AuthStore,
    global_cfg: Option<FileConfig>,
    project_cfg: Option<FileConfig>,
}

impl SubagentModelResolver for CatalogSubagentModelResolver {
    fn resolve(&self, model_spec: &str) -> Result<Option<SubagentResolvedModel>, CoreError> {
        let Ok(target_cfg) = resolve_model_override_with_auth(
            &self.base_cfg,
            self.global_cfg.as_ref(),
            self.project_cfg.as_ref(),
            &self.catalog,
            model_spec,
            None,
            &self.auth_store,
            |k| std::env::var(k).ok(),
        ) else {
            return Ok(None);
        };

        let same_endpoint = target_cfg.catalog_entry.provider_id
            == self.base_cfg.catalog_entry.provider_id
            && target_cfg.base_url == self.base_cfg.base_url
            && target_cfg.api_key == self.base_cfg.api_key;
        let provider = if same_endpoint {
            Arc::clone(&self.base_provider)
        } else {
            build_provider(&target_cfg).map_err(|err| CoreError::Config {
                message: err.to_string(),
            })?
        };

        Ok(Some(SubagentResolvedModel {
            model_id: target_cfg.catalog_entry.model_id,
            provider,
            budget: target_cfg.budget,
            max_tokens: target_cfg.max_tokens,
        }))
    }
}

/// 为指定模型配置构造对应的 `CodingToolpack` 工具注册表与 `CompactionStrategy`（供启动与热切换共用）。
pub async fn build_coding_registry_and_compactor(
    cfg: &ResolvedConfig,
    provider: &Arc<dyn ModelProvider>,
    sandbox: &Arc<dyn ExecutionSandbox>,
    policy: &PolicyEngine,
) -> Result<(Arc<ToolRegistry>, Arc<dyn CompactionStrategy>), CliError> {
    build_coding_registry_and_compactor_with_spill(cfg, provider, sandbox, policy, None).await
}

/// 同 [`build_coding_registry_and_compactor`]，同时为子代理配置截断落盘目录。
pub async fn build_coding_registry_and_compactor_with_spill(
    cfg: &ResolvedConfig,
    provider: &Arc<dyn ModelProvider>,
    sandbox: &Arc<dyn ExecutionSandbox>,
    policy: &PolicyEngine,
    spill_dir: Option<&Path>,
) -> Result<(Arc<ToolRegistry>, Arc<dyn CompactionStrategy>), CliError> {
    let bg_shells = Arc::new(BackgroundShellManager::new());
    build_coding_registry_and_compactor_with_options(
        cfg,
        provider,
        sandbox,
        policy,
        spill_dir,
        bg_shells,
        &SessionWiringOptions::default(),
    )
    .await
}

/// 完整参数化构造工具注册表与压缩策略：支持子代理模型路由、后台 Shell 复用与交互式 `ask_user` 开关。
#[allow(clippy::too_many_arguments)]
pub async fn build_coding_registry_and_compactor_with_options(
    cfg: &ResolvedConfig,
    provider: &Arc<dyn ModelProvider>,
    sandbox: &Arc<dyn ExecutionSandbox>,
    policy: &PolicyEngine,
    spill_dir: Option<&Path>,
    bg_shells: Arc<BackgroundShellManager>,
    opts: &SessionWiringOptions,
) -> Result<(Arc<ToolRegistry>, Arc<dyn CompactionStrategy>), CliError> {
    let estimator: Arc<dyn TokenEstimator> = Arc::new(HeuristicTokenEstimator);
    let compactor: Arc<dyn CompactionStrategy> = Arc::new(ModelCompactor::new(
        Arc::clone(provider),
        Arc::clone(&estimator),
    ));

    // 子代理仅使用基础 8 工具并接入独立内存存储，杜绝历史污染、套娃派生、后台进程泄漏与交互挂起。
    let mut base_registry = ToolRegistry::new();
    base_registry
        .register_provider(&CodingToolpack::new())
        .await?;
    let subagent_store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let truncation = TruncationConfig {
        spill_dir: spill_dir.map(Path::to_path_buf),
        ..TruncationConfig::default()
    };
    let default_tool_timeout = Duration::from_secs(120);
    let projection = ProjectionConfig {
        model_override: Some(cfg.catalog_entry.model_id.clone()),
        max_tokens: cfg.max_tokens,
        thinking: cfg.thinking.clone(),
        cache_ttl: cfg.cache_ttl,
        ..ProjectionConfig::default()
    };

    let model_resolver = opts.catalog.as_ref().map(|catalog| {
        Arc::new(CatalogSubagentModelResolver {
            base_cfg: cfg.clone(),
            base_provider: Arc::clone(provider),
            catalog: catalog.clone(),
            auth_store: opts.auth_store.clone().unwrap_or_default(),
            global_cfg: opts.global_cfg.clone(),
            project_cfg: opts.project_cfg.clone(),
        }) as Arc<dyn SubagentModelResolver>
    });

    let spawner = SubagentSpawner {
        base_model: cfg.catalog_entry.model_id.clone(),
        workspace_root: cfg.workspace_root.clone(),
        provider: Arc::clone(provider),
        store: subagent_store,
        sandbox: Arc::clone(sandbox),
        registry: Arc::new(base_registry),
        policy: policy.clone(),
        hooks: Vec::new(),
        compactor: Arc::clone(&compactor),
        estimator,
        budget: cfg.budget,
        projection,
        default_tool_timeout,
        truncation,
        sandbox_enabled: cfg.sandbox_enabled,
        model_resolver,
        concurrency_limit: None,
    }
    .with_concurrency_limit(DEFAULT_SUBAGENT_MAX_CONCURRENCY);

    let parent_pack = CodingToolpack::new()
        .with_subagent_spawner(spawner)
        .with_todo_write(true)
        .with_ask_user(opts.interactive)
        .with_background_shell(bg_shells);

    let mut parent_registry = ToolRegistry::new();
    parent_registry.register_provider(&parent_pack).await?;
    Ok((Arc::new(parent_registry), compactor))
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

    let (mut runtime_cfg, deps, spill_dir, bg_shells) =
        build_runtime_bundle(cfg, provider, opts).await?;
    if resume.is_some() {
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
    }

    let (handle, mut events) = match resume {
        Some(sid) => AgentRuntime::resume(sid, runtime_cfg, deps).await?,
        None => AgentRuntime::spawn_new(runtime_cfg, deps).await?,
    };

    let session_id = handle.session_id();
    let mut head_entry_id = match events.recv().await {
        Some(AgentEvent::SessionReady { head_entry_id, .. }) => head_entry_id,
        other => {
            bg_shells.stop_all().await;
            let _ = handle.shutdown().await;
            return Err(CliError::Config(format!(
                "expected SessionReady event on startup, got {other:?}"
            )));
        }
    };

    if let Some(target_entry) = fork {
        head_entry_id = apply_initial_fork(&handle, &mut events, session_id, target_entry).await?;
    }

    Ok(WiredSession {
        handle,
        events,
        session_id,
        head_entry_id,
        spill_dir,
        bg_shells,
        interactive: opts.interactive,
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

async fn build_runtime_bundle(
    cfg: &ResolvedConfig,
    provider: Arc<dyn ModelProvider>,
    opts: &SessionWiringOptions,
) -> Result<
    (
        RuntimeConfig,
        RuntimeDeps,
        Option<Arc<TempDir>>,
        Arc<BackgroundShellManager>,
    ),
    CliError,
> {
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
    let (registry, compactor) = build_coding_registry_and_compactor_with_options(
        cfg,
        &provider,
        &sandbox,
        &policy,
        spill_path,
        Arc::clone(&bg_shells),
        opts,
    )
    .await?;

    let truncation = TruncationConfig {
        spill_dir: spill_path.map(Path::to_path_buf),
        ..TruncationConfig::default()
    };
    let default_tool_timeout = Duration::from_secs(120);
    let projection = ProjectionConfig {
        model_override: Some(cfg.catalog_entry.model_id.clone()),
        max_tokens: cfg.max_tokens,
        thinking: cfg.thinking.clone(),
        cache_ttl: cfg.cache_ttl,
        ..ProjectionConfig::default()
    };

    let runtime_cfg = RuntimeConfig {
        model: cfg.model_id.clone(),
        system_prompt: cfg.system_prompt.clone(),
        workspace_root: cfg.workspace_root.clone(),
        budget: cfg.budget,
        projection,
        truncation,
        default_tool_timeout,
        max_turn_steps: cfg.max_turn_steps,
        allow_user_questions: opts.interactive,
        sandbox_enabled: cfg.sandbox_enabled,
        ..RuntimeConfig::default()
    };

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

    Ok((runtime_cfg, deps, spill_dir, bg_shells))
}

async fn apply_initial_fork(
    handle: &SessionHandle,
    events: &mut mpsc::Receiver<AgentEvent>,
    session_id: SessionId,
    target_entry: EntryId,
) -> Result<Option<EntryId>, CliError> {
    handle.fork(target_entry).await?;
    loop {
        match events.recv().await {
            Some(AgentEvent::SessionForked { new_head_id, .. }) => return Ok(Some(new_head_id)),
            Some(AgentEvent::Error { message, .. }) => {
                let _ = handle.shutdown().await;
                return Err(CliError::Config(format!(
                    "failed to fork session '{session_id}' at '{target_entry}': {message}"
                )));
            }
            Some(_) => {}
            None => {
                return Err(CliError::Config(
                    "session runtime exited unexpectedly while forking".to_owned(),
                ));
            }
        }
    }
}

/// 按完整 UUID 或唯一字符串前缀解析历史会话 ID。
pub fn resolve_session_id_prefix(
    metas: &[SessionMeta],
    query: &str,
) -> Result<SessionId, CliError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(CliError::Parse("session id cannot be empty".into()));
    }
    if let Ok(exact) = trimmed.parse::<SessionId>() {
        return Ok(exact);
    }
    let needle = trimmed.to_ascii_lowercase();
    let matches: Vec<SessionId> = metas
        .iter()
        .filter(|m| m.id.to_string().to_ascii_lowercase().starts_with(&needle))
        .map(|m| m.id)
        .collect();

    match matches.as_slice() {
        [only] => Ok(*only),
        [] => Err(CliError::Parse(format!(
            "no session found matching '{trimmed}'"
        ))),
        many => Err(CliError::Parse(format!(
            "ambiguous session prefix '{trimmed}' matched {} sessions",
            many.len()
        ))),
    }
}

/// 按完整 UUID 或唯一字符串前缀解析当前活跃分支中的历史节点 [`EntryId`]。
pub fn resolve_entry_id_prefix(branch: &[&SessionEntry], query: &str) -> Result<EntryId, CliError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(CliError::Parse("entry id cannot be empty".into()));
    }
    if let Ok(exact) = trimmed.parse::<EntryId>() {
        return Ok(exact);
    }
    let needle = trimmed.to_ascii_lowercase();
    let matches: Vec<EntryId> = branch
        .iter()
        .filter(|e| e.id.to_string().to_ascii_lowercase().starts_with(&needle))
        .map(|e| e.id)
        .collect();

    match matches.as_slice() {
        [only] => Ok(*only),
        [] => Err(CliError::Parse(format!(
            "no entry found matching '{trimmed}' in active branch"
        ))),
        many => Err(CliError::Parse(format!(
            "ambiguous entry prefix '{trimmed}' matched {} entries",
            many.len()
        ))),
    }
}
