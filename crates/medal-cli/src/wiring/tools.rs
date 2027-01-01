use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    CompactionStrategy, CoreError, ExecutionSandbox, HeuristicTokenEstimator, Hook, ModelCompactor,
    ModelProvider, PolicyEngine, ProjectionConfig, RuntimeConfig, SessionStore,
    SubagentModelResolver, SubagentResolvedModel, SubagentSpawner, TokenEstimator, ToolContext,
    ToolError, ToolOutput, ToolRegistry, TruncationConfig, TypedTool,
    subagent::DEFAULT_SUBAGENT_MAX_CONCURRENCY,
};
use medal_protocol::{
    CapabilityKind, ConcurrencySafety, SessionId, StopReason, TokenUsage, TurnId,
};
use medal_provider::{ModelCatalog, build_shared_http_client};
use medal_store::MemorySessionStore;
use medal_tools::{
    BackgroundShellManager, CodingToolpack, EditFileTool, FileReadTracker, GlobTool, GrepTool,
    ListDirTool, LoadSkillTool, MultiEditTool, ReadFileTool, ShellExecTool, SkillRecord,
    SkillStore, TodoStore, WriteFileTool,
};
use serde_json::Value;

use crate::auth::AuthStore;
use crate::config::{FileConfig, ResolvedConfig, resolve_model_override_with_auth};
use crate::error::CliError;

use super::SessionWiringOptions;
use super::providers::{build_provider_with_shared_client, can_reuse_http_pool};

pub(super) struct CatalogSubagentModelResolver {
    pub(super) base_cfg: ResolvedConfig,
    pub(super) base_provider: Arc<dyn ModelProvider>,
    pub(super) shared_http_client: Option<reqwest::Client>,
    pub(super) catalog: ModelCatalog,
    pub(super) auth_store: AuthStore,
    pub(super) global_cfg: Option<FileConfig>,
    pub(super) project_cfg: Option<FileConfig>,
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

/// 将 `medal_app::skills::Skill` 列表转换为供 `medal-tools` 使用的 [`SkillRecord`] 列表。
pub(crate) fn skill_records_from_skills(skills: &[crate::skills::Skill]) -> Vec<SkillRecord> {
    skills
        .iter()
        .map(|s| SkillRecord {
            name: s.name.clone(),
            scope_label: s.scope.label().to_owned(),
            description: s.description.clone(),
            dir: s.dir.clone(),
            skill_md_path: s.path.clone(),
            bundled_files: s.bundled_files.clone(),
            disable_model_invocation: s.disable_model_invocation,
            inline_content: s.builtin_content.map(str::to_owned),
        })
        .collect()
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
    let skill_store = Arc::new(SkillStore::with_records(skill_records_from_skills(
        &cfg.skills,
    )));
    build_coding_registry_and_compactor_with_shared(
        cfg,
        provider,
        sandbox,
        policy,
        spill_dir,
        bg_shells,
        file_tracker,
        Arc::new(TodoStore::new()),
        skill_store,
        shared_http_client,
        opts,
    )
    .await
}

/// 按子代理独立会话 ID 隔离 [`FileReadTracker`]，确保不同子代理之间互不污染且严格遵守 `strict_read_before_edit`。
pub(super) struct SubagentFileTrackerPool {
    pub(super) trackers: RwLock<HashMap<SessionId, Arc<FileReadTracker>>>,
    strict_read_before_edit: AtomicBool,
}

impl SubagentFileTrackerPool {
    pub(super) fn new(strict_read_before_edit: bool) -> Self {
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

pub(super) struct SubagentTrackerCleanupHook {
    pub(super) pool: Arc<SubagentFileTrackerPool>,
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

pub(super) fn build_subagent_base_registry(
    pool: Arc<SubagentFileTrackerPool>,
    skill_store: Option<Arc<SkillStore>>,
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
    if let Some(store) = skill_store
        && store.has_model_skills()
    {
        reg.register_typed(LoadSkillTool::new(store))?;
    }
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
    skill_store: Arc<SkillStore>,
    shared_http_client: Option<reqwest::Client>,
    opts: &SessionWiringOptions,
) -> Result<(Arc<ToolRegistry>, Arc<dyn CompactionStrategy>), CliError> {
    let estimator: Arc<dyn TokenEstimator> = Arc::new(HeuristicTokenEstimator);
    let compactor: Arc<dyn CompactionStrategy> = Arc::new(ModelCompactor::new(
        Arc::clone(provider),
        Arc::clone(&estimator),
    ));

    // 子代理仅使用基础 8 工具（及存在模型可见 Skill 时的只读 `load_skill`）、独立内存存储与按子会话隔离的 FileReadTracker，
    // 杜绝历史污染、套娃派生、后台进程泄漏、交互挂起与跨子代理文件快照污染。
    let subagent_tracker_pool = Arc::new(SubagentFileTrackerPool::new(cfg.strict_read_before_edit));
    let base_registry = build_subagent_base_registry(
        Arc::clone(&subagent_tracker_pool),
        cfg.load_skills.then(|| Arc::clone(&skill_store)),
    )?;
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

    let mut parent_pack = CodingToolpack::new()
        .with_shared_tracker(file_tracker)
        .with_todo_store(todo_store)
        .with_subagent_spawner(spawner)
        .with_todo_write(true)
        .with_ask_user(opts.interactive)
        .with_background_shell(bg_shells);
    if cfg.load_skills {
        parent_pack = parent_pack.with_skill_store(skill_store);
    }

    let mut parent_registry = ToolRegistry::new();
    parent_registry.register_provider(&parent_pack).await?;
    Ok((Arc::new(parent_registry), compactor))
}
