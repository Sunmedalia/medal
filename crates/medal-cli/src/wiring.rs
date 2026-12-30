//! 组合根依赖装配：将 6 个 Port Trait 的生产实现接入 [`AgentRuntime`]。

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    AgentRuntime, CompactionStrategy, CoreError, ExecutionSandbox, HeuristicTokenEstimator, Hook,
    ModelCompactor, ModelProvider, PolicyConfig, PolicyEngine, ProjectionConfig,
    ProtectedPathPolicy, RulePolicy, RuntimeConfig, RuntimeDeps, SessionHandle, SessionStore,
    ShellPrefixPolicy, SubagentModelResolver, SubagentResolvedModel, SubagentSpawner,
    TokenEstimator, ToolContext, ToolError, ToolOutput, ToolRegistry, TruncationConfig, TypedTool,
    subagent::DEFAULT_SUBAGENT_MAX_CONCURRENCY,
};
use medal_protocol::{
    AgentEvent, CapabilityKind, ConcurrencySafety, EntryId, SessionEntry, SessionId, SessionMeta,
    StopReason, TokenUsage, TurnId,
};
use medal_provider::{
    ModelCatalog, ProviderBuildOptions, UnconfiguredProvider,
    build_provider_from_catalog_entry_with_options, build_shared_http_client, is_loopback_base_url,
};
use medal_sandbox::{
    NoopSandbox, ResourceLimits, SandboxEnvPolicy, SandboxOptions,
    default_sandbox_for_platform_with_options,
};
use medal_store::{JsonlSessionStore, MemorySessionStore};
use medal_tools::{
    BackgroundShellManager, CodingToolpack, EditFileTool, FileReadTracker, GlobTool, GrepTool,
    ListDirTool, MultiEditTool, ReadFileTool, ShellExecTool, TodoStore, WriteFileTool,
};
use serde_json::Value;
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
    /// 会话级共享文件已读快照追踪器（跨 `/model`、沙箱重建与热重载持久化，防止静默重置）。
    file_tracker: Arc<FileReadTracker>,
    /// 会话级共享任务清单状态存储（跨热重载保持 `todo_write` / `todo_read` 一致）。
    todo_store: Arc<TodoStore>,
    /// 可跨主 Provider 与子代理模型解析器复用的共享 HTTP 连接池。
    shared_http_client: Option<reqwest::Client>,
    /// 当前会话是否处于交互模式（用于 `/model`、`/new`、`/resume` 重装时保持一致）。
    interactive: bool,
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

    /// 返回当前会话缓存的共享 [`reqwest::Client`] 连接池（如有）。
    pub fn shared_http_client(&self) -> Option<reqwest::Client> {
        self.shared_http_client.clone()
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
            self.shared_http_client.clone(),
            opts,
        )
        .await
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

/// 根据 [`ResolvedConfig`] 与 `models.dev` / 内置目录条目构建具体的 [`ModelProvider`]，
/// 自动应用企业网络配置（自定义 CA / 代理 / 额外请求头 / API 版本 / 超时）。
pub fn build_provider(cfg: &ResolvedConfig) -> Result<Arc<dyn ModelProvider>, CliError> {
    build_provider_with_shared_client(cfg, None)
}

/// 同 [`build_provider`]，允许注入共享 [`reqwest::Client`] 连接池以跨模型与子代理复用连接。
pub fn build_provider_with_shared_client(
    cfg: &ResolvedConfig,
    shared_client: Option<reqwest::Client>,
) -> Result<Arc<dyn ModelProvider>, CliError> {
    let allow_keyless = matches!(cfg.api_key_source, ApiKeySource::KeylessLocalGateway);
    let http = cfg.http_client_config();
    let client = match shared_client {
        Some(existing) => existing,
        None => build_shared_http_client(&http, cfg.base_url.as_deref())?,
    };
    let options = ProviderBuildOptions::new()
        .with_allow_keyless(allow_keyless)
        .with_http_config(http)
        .with_shared_client(client);
    Ok(build_provider_from_catalog_entry_with_options(
        &cfg.catalog_entry,
        cfg.api_key.clone(),
        cfg.base_url.clone(),
        options,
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
            read_only_workspace: cfg.read_only,
            resource_limits: ResourceLimits::default(),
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
                .with_env_policy(env_policy)
                .with_read_only_workspace(cfg.read_only)
                .with_resource_limits(ResourceLimits::default()),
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
    shared_http_client: Option<reqwest::Client>,
    catalog: ModelCatalog,
    auth_store: AuthStore,
    global_cfg: Option<FileConfig>,
    project_cfg: Option<FileConfig>,
}

fn can_reuse_http_pool(base: &ResolvedConfig, target: &ResolvedConfig) -> bool {
    let base_loopback = base.base_url.as_deref().is_some_and(is_loopback_base_url);
    let target_loopback = target.base_url.as_deref().is_some_and(is_loopback_base_url);
    base_loopback == target_loopback
        && base.ca_cert_path == target.ca_cert_path
        && base.proxy_url == target.proxy_url
        && base.connect_timeout_secs == target.connect_timeout_secs
        && base.idle_timeout_secs == target.idle_timeout_secs
        && base.request_timeout_secs == target.request_timeout_secs
}

impl SubagentModelResolver for CatalogSubagentModelResolver {
    fn resolve(&self, model_spec: &str) -> Result<Option<SubagentResolvedModel>, CoreError> {
        let trimmed = model_spec.trim();
        if trimmed.is_empty() {
            return Err(CoreError::Config {
                message: "subagent model override must not be empty".to_owned(),
            });
        }

        let target_cfg = resolve_model_override_with_auth(
            &self.base_cfg,
            self.global_cfg.as_ref(),
            self.project_cfg.as_ref(),
            &self.catalog,
            trimmed,
            None,
            &self.auth_store,
            |k| std::env::var(k).ok(),
        )
        .map_err(|err| CoreError::Config {
            message: format!("failed to resolve subagent model '{trimmed}': {err}"),
        })?;

        let same_endpoint = target_cfg.catalog_entry.provider_id
            == self.base_cfg.catalog_entry.provider_id
            && target_cfg.base_url == self.base_cfg.base_url
            && target_cfg.api_key == self.base_cfg.api_key
            && target_cfg.extra_headers == self.base_cfg.extra_headers
            && target_cfg.api_version == self.base_cfg.api_version
            && can_reuse_http_pool(&self.base_cfg, &target_cfg);
        let provider = if same_endpoint {
            Arc::clone(&self.base_provider)
        } else {
            let reusable_client = self
                .shared_http_client
                .as_ref()
                .filter(|_| can_reuse_http_pool(&self.base_cfg, &target_cfg))
                .cloned();
            build_provider_with_shared_client(&target_cfg, reusable_client).map_err(|err| {
                CoreError::Config {
                    message: format!(
                        "failed to initialize provider for subagent model '{trimmed}': {err}"
                    ),
                }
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
    let shared_http_client =
        build_shared_http_client(&cfg.http_client_config(), cfg.base_url.as_deref()).ok();
    let file_tracker = Arc::new(if cfg.strict_read_before_edit {
        FileReadTracker::strict()
    } else {
        FileReadTracker::new()
    });
    build_coding_registry_and_compactor_with_shared(
        cfg,
        provider,
        sandbox,
        policy,
        spill_dir,
        bg_shells,
        file_tracker,
        Arc::new(TodoStore::new()),
        shared_http_client,
        opts,
    )
    .await
}

/// 按子代理独立会话 ID 隔离 [`FileReadTracker`]，确保不同子代理之间互不污染且严格遵守 `strict_read_before_edit`。
struct SubagentFileTrackerPool {
    trackers: RwLock<HashMap<SessionId, Arc<FileReadTracker>>>,
    strict_read_before_edit: AtomicBool,
}

impl SubagentFileTrackerPool {
    fn new(strict_read_before_edit: bool) -> Self {
        Self {
            trackers: RwLock::new(HashMap::new()),
            strict_read_before_edit: AtomicBool::new(strict_read_before_edit),
        }
    }

    fn tracker_for(&self, session_id: SessionId) -> Arc<FileReadTracker> {
        if let Ok(guard) = self.trackers.read()
            && let Some(existing) = guard.get(&session_id)
        {
            return Arc::clone(existing);
        }
        let strict = self.strict_read_before_edit.load(Ordering::Relaxed);
        let fresh = Arc::new(if strict {
            FileReadTracker::strict()
        } else {
            FileReadTracker::new()
        });
        if let Ok(mut guard) = self.trackers.write() {
            return Arc::clone(guard.entry(session_id).or_insert(fresh));
        }
        fresh
    }

    fn remove(&self, session_id: SessionId) {
        if let Ok(mut guard) = self.trackers.write() {
            guard.remove(&session_id);
        }
    }
}

struct SubagentTrackerCleanupHook {
    pool: Arc<SubagentFileTrackerPool>,
}

#[async_trait]
impl Hook for SubagentTrackerCleanupHook {
    fn name(&self) -> &'static str {
        "subagent-file-tracker-cleanup"
    }

    async fn after_turn(
        &self,
        session_id: SessionId,
        _turn_id: TurnId,
        _usage: TokenUsage,
        _stop_reason: StopReason,
    ) -> Result<(), CoreError> {
        self.pool.remove(session_id);
        Ok(())
    }
}

struct ScopedSubagentFileTool<T, F> {
    template: T,
    pool: Arc<SubagentFileTrackerPool>,
    factory: F,
}

impl<T, F> ScopedSubagentFileTool<T, F>
where
    T: TypedTool,
    F: Fn(Arc<FileReadTracker>) -> T + Send + Sync,
{
    fn new(pool: Arc<SubagentFileTrackerPool>, factory: F) -> Self {
        let template = factory(Arc::new(FileReadTracker::new()));
        Self {
            template,
            pool,
            factory,
        }
    }
}

#[async_trait]
impl<T, F> TypedTool for ScopedSubagentFileTool<T, F>
where
    T: TypedTool + 'static,
    F: Fn(Arc<FileReadTracker>) -> T + Send + Sync,
{
    type Args = T::Args;

    fn name(&self) -> &str {
        self.template.name()
    }

    fn description(&self) -> &str {
        self.template.description()
    }

    fn concurrency(&self) -> ConcurrencySafety {
        self.template.concurrency()
    }

    fn capability(&self) -> CapabilityKind {
        self.template.capability()
    }

    fn max_timeout(&self) -> Option<Duration> {
        self.template.max_timeout()
    }

    fn concurrency_for(&self, input: &Value) -> ConcurrencySafety {
        self.template.concurrency_for(input)
    }

    async fn execute_typed(
        &self,
        ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        let tracker = self.pool.tracker_for(ctx.session_id);
        let tool = (self.factory)(tracker);
        tool.execute_typed(ctx, args).await
    }
}

fn build_subagent_base_registry(
    pool: Arc<SubagentFileTrackerPool>,
) -> Result<ToolRegistry, CoreError> {
    let mut reg = ToolRegistry::new();
    reg.register_typed(ScopedSubagentFileTool::new(
        Arc::clone(&pool),
        ReadFileTool::with_tracker,
    ))?;
    reg.register_typed(ListDirTool)?;
    reg.register_typed(ScopedSubagentFileTool::new(
        Arc::clone(&pool),
        WriteFileTool::with_tracker,
    ))?;
    reg.register_typed(ScopedSubagentFileTool::new(
        Arc::clone(&pool),
        EditFileTool::with_tracker,
    ))?;
    reg.register_typed(ScopedSubagentFileTool::new(
        pool,
        MultiEditTool::with_tracker,
    ))?;
    reg.register_typed(GlobTool)?;
    reg.register_typed(GrepTool)?;
    reg.register_typed(ShellExecTool)?;
    Ok(reg)
}

/// 根据 [`ResolvedConfig`] 构造权威的 [`RuntimeConfig`]（含全部护栏、沙箱与分叉恢复安全锁）。
pub fn build_runtime_config(
    cfg: &ResolvedConfig,
    spill_path: Option<&Path>,
    interactive: bool,
) -> RuntimeConfig {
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

    RuntimeConfig {
        model: cfg.model_id.clone(),
        provider: Some(cfg.catalog_entry.provider_id.clone()),
        system_prompt: cfg.system_prompt.clone(),
        workspace_root: cfg.workspace_root.clone(),
        budget: cfg.budget,
        projection,
        use_saved_thinking: false,
        truncation,
        default_tool_timeout,
        max_turn_steps: cfg.max_turn_steps,
        max_turn_duration: cfg.max_turn_duration_secs.map(Duration::from_secs),
        max_provider_retries: cfg.max_provider_retries,
        max_token_continuations: cfg.max_token_continuations,
        max_todo_closure_nudges: cfg.max_todo_closure_nudges,
        doom_loop_warn_threshold: cfg.doom_loop_warn_threshold,
        doom_loop_break_threshold: cfg.doom_loop_break_threshold,
        max_consecutive_error_steps: cfg.max_consecutive_error_steps,
        synthesize_on_max_steps: cfg.synthesize_on_max_steps,
        allow_user_questions: interactive,
        sandbox_enabled: cfg.sandbox_enabled,
        restore_mode_on_fork: cfg.resume.restore_mode && !cfg.explicit_cli_mode,
        restore_bypass_modes_on_fork: cfg.resume.restore_bypass_modes,
        read_only_locked: cfg.read_only,
        lock_model_on_fork: !cfg.resume.restore_model
            || cfg.explicit_cli_model
            || cfg.explicit_cli_provider,
        lock_thinking_on_fork: !cfg.resume.restore_effort || cfg.explicit_cli_effort,
        ..RuntimeConfig::default()
    }
}

/// 完整参数化构造工具注册表与压缩策略，同时显式注入跨热重载共享的 [`FileReadTracker`]、
/// [`TodoStore`] 与 [`reqwest::Client`] 连接池。
#[allow(clippy::too_many_arguments)]
pub async fn build_coding_registry_and_compactor_with_shared(
    cfg: &ResolvedConfig,
    provider: &Arc<dyn ModelProvider>,
    sandbox: &Arc<dyn ExecutionSandbox>,
    policy: &PolicyEngine,
    spill_dir: Option<&Path>,
    bg_shells: Arc<BackgroundShellManager>,
    file_tracker: Arc<FileReadTracker>,
    todo_store: Arc<TodoStore>,
    shared_http_client: Option<reqwest::Client>,
    opts: &SessionWiringOptions,
) -> Result<(Arc<ToolRegistry>, Arc<dyn CompactionStrategy>), CliError> {
    let estimator: Arc<dyn TokenEstimator> = Arc::new(HeuristicTokenEstimator);
    let compactor: Arc<dyn CompactionStrategy> = Arc::new(ModelCompactor::new(
        Arc::clone(provider),
        Arc::clone(&estimator),
    ));

    // 子代理仅使用基础 8 工具、独立内存存储与按子会话隔离的 FileReadTracker，
    // 杜绝历史污染、套娃派生、后台进程泄漏、交互挂起与跨子代理文件快照污染。
    let subagent_tracker_pool = Arc::new(SubagentFileTrackerPool::new(cfg.strict_read_before_edit));
    let base_registry = build_subagent_base_registry(Arc::clone(&subagent_tracker_pool))?;
    let subagent_store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
    let rt_cfg = build_runtime_config(cfg, spill_dir, opts.interactive);

    let model_resolver = opts.catalog.as_ref().map(|catalog| {
        Arc::new(CatalogSubagentModelResolver {
            base_cfg: cfg.clone(),
            base_provider: Arc::clone(provider),
            shared_http_client,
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
        hooks: vec![Arc::new(SubagentTrackerCleanupHook {
            pool: subagent_tracker_pool,
        })],
        compactor: Arc::clone(&compactor),
        estimator,
        budget: cfg.budget,
        projection: rt_cfg.projection.clone(),
        default_tool_timeout: rt_cfg.default_tool_timeout,
        default_timeout: cfg.subagent_timeout_secs.map(Duration::from_secs),
        truncation: rt_cfg.truncation.clone(),
        max_batch_inline_bytes: rt_cfg.max_batch_inline_bytes,
        sandbox_enabled: cfg.sandbox_enabled,
        max_provider_retries: rt_cfg.max_provider_retries,
        retry_base_delay: rt_cfg.retry_base_delay,
        max_retry_delay: rt_cfg.max_retry_delay,
        max_token_continuations: rt_cfg.max_token_continuations,
        max_todo_closure_nudges: rt_cfg.max_todo_closure_nudges,
        doom_loop_warn_threshold: rt_cfg.doom_loop_warn_threshold,
        doom_loop_break_threshold: rt_cfg.doom_loop_break_threshold,
        no_progress_warn_threshold: rt_cfg.no_progress_warn_threshold,
        no_progress_break_threshold: rt_cfg.no_progress_break_threshold,
        max_consecutive_error_steps: rt_cfg.max_consecutive_error_steps,
        synthesize_on_max_steps: rt_cfg.synthesize_on_max_steps,
        model_resolver,
        concurrency_limit: None,
    }
    .with_runtime_guardrails(&rt_cfg)
    .with_concurrency_limit(DEFAULT_SUBAGENT_MAX_CONCURRENCY);

    let parent_pack = CodingToolpack::new()
        .with_shared_tracker(file_tracker)
        .with_todo_store(todo_store)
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

    let RuntimeBundle {
        mut runtime_cfg,
        deps,
        spill_dir,
        bg_shells,
        file_tracker,
        todo_store,
        shared_http_client,
    } = build_runtime_bundle(cfg, provider, opts).await?;
    if resume.is_none() {
        // 新建会话启动时的 `--model` / `--effort` / `--mode` 仅代表初始值，不应锁死会话内后续 `/rewind`；
        // `read_only_locked` 与 `restore_bypass_modes_on_fork` 仍始终受安全策略强制约束。
        runtime_cfg.restore_mode_on_fork = cfg.resume.restore_mode;
        runtime_cfg.lock_model_on_fork = !cfg.resume.restore_model;
        runtime_cfg.lock_thinking_on_fork = !cfg.resume.restore_effort;
    } else {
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

    if resume.is_some() {
        match handle.snapshot().await {
            Ok(snap) => {
                todo_store.set(snap.todos);
            }
            Err(err) => {
                tracing::warn!(%err, "failed to hydrate TodoStore from resumed session snapshot");
            }
        }
    }

    Ok(WiredSession {
        handle,
        events,
        session_id,
        head_entry_id,
        spill_dir,
        bg_shells,
        file_tracker,
        todo_store,
        shared_http_client,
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

struct RuntimeBundle {
    runtime_cfg: RuntimeConfig,
    deps: RuntimeDeps,
    spill_dir: Option<Arc<TempDir>>,
    bg_shells: Arc<BackgroundShellManager>,
    file_tracker: Arc<FileReadTracker>,
    todo_store: Arc<TodoStore>,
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
    let file_tracker = Arc::new(if cfg.strict_read_before_edit {
        FileReadTracker::strict()
    } else {
        FileReadTracker::new()
    });
    let todo_store = Arc::new(TodoStore::new());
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
        shared_http_client,
    })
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

#[cfg(test)]
mod tests {
    use clap::Parser;
    use medal_core::{PathAccess, ToolContext};
    use medal_protocol::{TodoItem, TodoStatus, ToolCallId, TurnId};
    use serde_json::json;
    use tempfile::tempdir;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::cli::Cli;
    use crate::config::resolve_config_with_auth;

    #[tokio::test]
    async fn file_read_tracker_and_todo_store_persist_across_session_rebuild() {
        let ws = tempdir().unwrap();
        let file_path = ws.path().join("hello.txt");
        std::fs::write(&file_path, "hello world\n").unwrap();

        let cli = Cli::parse_from([
            "medal",
            "-C",
            ws.path().to_str().unwrap(),
            "--ephemeral",
            "--no-sandbox",
        ]);
        let cfg = resolve_config_with_auth(
            &cli,
            None,
            None,
            &ModelCatalog::builtin(),
            false,
            &AuthStore::default(),
            |_| None,
        )
        .unwrap();
        let (provider, _) = build_provider_for_interactive(&cfg).unwrap();
        let opts = SessionWiringOptions {
            interactive: false,
            catalog: Some(ModelCatalog::builtin()),
            auth_store: Some(AuthStore::default()),
            global_cfg: None,
            project_cfg: None,
        };

        let wired =
            spawn_wired_session_with_options(&cfg, Arc::clone(&provider), None, None, &opts)
                .await
                .unwrap();

        // Populate FileReadTracker and TodoStore prior to rebuild
        let canon = std::fs::canonicalize(&file_path).unwrap();
        let meta = std::fs::metadata(&canon).unwrap();
        wired.file_tracker().record(&canon, &meta);
        wired.todo_store().set(vec![TodoItem {
            id: "t1".to_owned(),
            content: "keep across rebuild".to_owned(),
            status: TodoStatus::InProgress,
        }]);

        // Rebuild registry (simulating /model or sandbox hot reload)
        let sandbox = build_sandbox_with_spill(&cfg, wired.spill_dir_path()).unwrap();
        let policy = build_policy_engine(&cfg);
        let (rebuilt_registry, _) = wired
            .rebuild_registry_and_compactor(&cfg, &provider, &sandbox, &policy, &opts)
            .await
            .unwrap();

        // Verify edit_file detects an external modification after rebuild (proving the tracker was NOT reset!)
        std::fs::write(&file_path, "externally modified content!\n").unwrap();
        let edit_tool = rebuilt_registry.get("edit_file").expect("edit_file");
        let (prog_tx, _prog_rx) = mpsc::channel(4);
        let ctx = ToolContext {
            session_id: wired.session_id,
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("c1").unwrap(),
            workspace_root: cfg.workspace_root.clone(),
            sandbox: Arc::clone(&sandbox),
            cancel: CancellationToken::new(),
            progress: medal_core::ProgressSender::new(prog_tx),
            user_question: None,
        };
        let stale_err = edit_tool
            .execute(
                ctx,
                json!({
                    "path": "hello.txt",
                    "old_text": "modified",
                    "new_text": "medal"
                }),
            )
            .await
            .unwrap_err();
        assert!(
            stale_err.to_string().contains("modified")
                || stale_err.to_string().contains("stale")
                || stale_err.to_string().contains("changed"),
            "expected stale-file rejection proving FileReadTracker survived rebuild, got: {stale_err}"
        );

        // Verify todo_read still sees items after rebuild
        let todo_read = rebuilt_registry.get("todo_read").expect("todo_read");
        let (prog_tx2, _prog_rx2) = mpsc::channel(4);
        let ctx2 = ToolContext {
            session_id: wired.session_id,
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("c2").unwrap(),
            workspace_root: cfg.workspace_root.clone(),
            sandbox,
            cancel: CancellationToken::new(),
            progress: medal_core::ProgressSender::new(prog_tx2),
            user_question: None,
        };
        let todo_out = todo_read.execute(ctx2, json!({})).await.unwrap();
        let todo_text = format!("{:?}", todo_out.content);
        assert!(todo_text.contains("keep across rebuild"));

        // clear_file_tracker empties the tracker cleanly
        assert_eq!(wired.file_tracker().len(), 1);
        wired.clear_file_tracker();
        assert!(wired.file_tracker().is_empty());

        wired.shutdown().await;
    }

    #[test]
    fn subagent_model_resolver_returns_actionable_error_instead_of_swallowing() {
        let ws = tempdir().unwrap();
        let cli = Cli::parse_from(["medal", "-C", ws.path().to_str().unwrap(), "--no-sandbox"]);
        let base_cfg = resolve_config_with_auth(
            &cli,
            None,
            None,
            &ModelCatalog::builtin(),
            false,
            &AuthStore::default(),
            |_| None,
        )
        .unwrap();
        let (base_provider, _) = build_provider_for_interactive(&base_cfg).unwrap();

        let resolver = CatalogSubagentModelResolver {
            base_cfg,
            base_provider,
            shared_http_client: None,
            catalog: ModelCatalog::builtin(),
            auth_store: AuthStore::default(),
            global_cfg: None,
            project_cfg: None,
        };

        // Empty model spec -> explicit error
        let empty_err = resolver.resolve("   ").unwrap_err();
        assert!(empty_err.to_string().contains("must not be empty"));

        // Explicit unknown model without base_url -> explicit actionable error (NOT Ok(None)!)
        let unknown_err = resolver
            .resolve("unknown-vendor/no-such-model")
            .unwrap_err();
        assert!(
            unknown_err
                .to_string()
                .contains("failed to initialize provider for subagent model"),
            "unexpected error: {unknown_err}"
        );

        // Cross-provider model without API key -> explicit actionable error
        let unauth_err = resolver.resolve("openai/gpt-6.3-astra").unwrap_err();
        assert!(
            unauth_err.to_string().contains("API key")
                || unauth_err
                    .to_string()
                    .contains("failed to initialize provider"),
            "unexpected error: {unauth_err}"
        );
    }

    #[test]
    fn read_only_sandbox_mode_blocks_writes_at_sandbox_layer() {
        let ws = tempdir().unwrap();
        let cli = Cli::parse_from([
            "medal",
            "-C",
            ws.path().to_str().unwrap(),
            "--sandbox",
            "read-only",
        ]);
        let mut cfg = resolve_config_with_auth(
            &cli,
            None,
            None,
            &ModelCatalog::builtin(),
            false,
            &AuthStore::default(),
            |_| None,
        )
        .unwrap();
        assert!(cfg.read_only);
        // Disable OS binary dependency for portability while testing read_only_workspace wiring
        cfg.sandbox_enabled = false;
        let sb = build_sandbox_with_spill(&cfg, None).unwrap();
        assert!(
            sb.validate_path(Path::new("out.txt"), PathAccess::Write)
                .is_err()
        );
        assert!(sb.write_file_atomic(Path::new("out.txt"), b"x").is_err());
    }

    #[tokio::test]
    async fn subagent_file_tracker_pool_isolates_sessions_and_enforces_strict_mode() {
        let ws = tempdir().unwrap();
        let file_path = ws.path().join("target.txt");
        std::fs::write(&file_path, "hello world\n").unwrap();

        let cli = Cli::parse_from(["medal", "-C", ws.path().to_str().unwrap(), "--no-sandbox"]);
        let cfg = resolve_config_with_auth(
            &cli,
            None,
            None,
            &ModelCatalog::builtin(),
            false,
            &AuthStore::default(),
            |_| None,
        )
        .unwrap();
        let sandbox = build_sandbox_with_spill(&cfg, None).unwrap();

        let pool = Arc::new(SubagentFileTrackerPool::new(true));
        let reg = build_subagent_base_registry(Arc::clone(&pool)).unwrap();
        let read_tool = reg.get("read_file").expect("read_file");
        let edit_tool = reg.get("edit_file").expect("edit_file");

        let sid_a = SessionId::new();
        let sid_b = SessionId::new();
        let make_ctx = |sid: SessionId| {
            let (prog_tx, _prog_rx) = mpsc::channel(4);
            ToolContext {
                session_id: sid,
                turn_id: TurnId::new(),
                call_id: ToolCallId::new("c1").unwrap(),
                workspace_root: cfg.workspace_root.clone(),
                sandbox: Arc::clone(&sandbox),
                cancel: CancellationToken::new(),
                progress: medal_core::ProgressSender::new(prog_tx),
                user_question: None,
            }
        };

        // Subagent A reads target.txt
        read_tool
            .execute(make_ctx(sid_a), json!({ "path": "target.txt" }))
            .await
            .unwrap();

        // Subagent B has NOT read target.txt -> strict read-before-edit must reject it!
        let err_b = edit_tool
            .execute(
                make_ctx(sid_b),
                json!({
                    "path": "target.txt",
                    "old_text": "hello",
                    "new_text": "hi"
                }),
            )
            .await
            .unwrap_err();
        assert!(
            err_b.to_string().contains("has not been read"),
            "expected strict read-before-edit rejection for sibling subagent, got: {err_b}"
        );

        // Subagent A CAN edit target.txt because it read it
        edit_tool
            .execute(
                make_ctx(sid_a),
                json!({
                    "path": "target.txt",
                    "old_text": "hello",
                    "new_text": "hi"
                }),
            )
            .await
            .unwrap();

        // Cleanup hook removes subagent A's tracker after turn completion
        let hook = SubagentTrackerCleanupHook {
            pool: Arc::clone(&pool),
        };
        hook.after_turn(
            sid_a,
            TurnId::new(),
            TokenUsage::default(),
            StopReason::EndTurn,
        )
        .await
        .unwrap();
        assert!(!pool.trackers.read().unwrap().contains_key(&sid_a));
    }
}
