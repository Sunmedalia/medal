//! 组合根依赖装配：将 6 个 Port Trait 的生产实现接入 [`AgentRuntime`]。

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use medal_core::{
    AgentRuntime, CompactionStrategy, CoreError, ExecutionSandbox, HeuristicTokenEstimator,
    ModelCompactor, ModelProvider, PolicyConfig, PolicyEngine, ProjectionConfig,
    ProtectedPathPolicy, RulePolicy, RuntimeConfig, RuntimeDeps, SessionHandle, SessionStore,
    ShellPrefixPolicy, SubagentSpawner, TokenEstimator, ToolRegistry, TruncationConfig,
};
use medal_protocol::{AgentEvent, EntryId, SessionEntry, SessionId, SessionMeta};
use medal_provider::{UnconfiguredProvider, build_provider_from_catalog_entry};
use medal_sandbox::{NoopSandbox, default_sandbox_for_platform_with_read_only_roots};
use medal_store::{JsonlSessionStore, MemorySessionStore};
use medal_tools::register_coding_tools;
use tempfile::TempDir;
use tokio::sync::mpsc;

use crate::config::{ResolvedConfig, ResumePrompt};
use crate::error::CliError;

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
}

impl WiredSession {
    /// 返回当前会话的工具截断落盘目录路径（如已创建）。
    pub fn spill_dir_path(&self) -> Option<&Path> {
        self.spill_dir.as_deref().map(TempDir::path)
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
    Ok(build_provider_from_catalog_entry(
        &cfg.catalog_entry,
        cfg.api_key.clone(),
        cfg.base_url.clone(),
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
    if cfg.sandbox_enabled {
        Ok(default_sandbox_for_platform_with_read_only_roots(
            &cfg.workspace_root,
            read_only_roots,
        )?)
    } else {
        Ok(Arc::new(NoopSandbox::with_read_only_roots(
            &cfg.workspace_root,
            read_only_roots,
        )?))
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
    engine.prepend_policy(Arc::new(ProtectedPathPolicy::default_write_protection()));
    engine.prepend_policy(Arc::new(ShellPrefixPolicy::safe_dev_defaults()));
    // 显式 Ask / Allow 优先于内置白名单和能力默认值，Deny / HardDeny 仍全链路优先。
    engine.prepend_policy(Arc::new(RulePolicy::new(cfg.policy_rules.clone())));
    if cfg.read_only {
        engine.prepend_policy(Arc::new(ReadOnlySandboxPolicy));
    }
    engine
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
    let estimator: Arc<dyn TokenEstimator> = Arc::new(HeuristicTokenEstimator);
    let compactor: Arc<dyn CompactionStrategy> = Arc::new(ModelCompactor::new(
        Arc::clone(provider),
        Arc::clone(&estimator),
    ));

    // 子代理使用基础文件/搜索/Shell 工具并接入独立内存存储，杜绝子代理历史污染用户会话与套娃派生。
    let mut base_registry = ToolRegistry::new();
    register_coding_tools(&mut base_registry, None).await?;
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
    };

    let mut parent_registry = ToolRegistry::new();
    register_coding_tools(&mut parent_registry, Some(spawner)).await?;
    Ok((Arc::new(parent_registry), compactor))
}

/// 注入外部 [`ModelProvider`] 并装配完整的 [`AgentRuntime`]，支持新建、恢复与分叉会话。
pub async fn spawn_wired_session(
    cfg: &ResolvedConfig,
    provider: Arc<dyn ModelProvider>,
    resume: Option<SessionId>,
    fork: Option<EntryId>,
) -> Result<WiredSession, CliError> {
    if fork.is_some() && resume.is_none() {
        return Err(CliError::Config(
            "--fork requires --resume <session_id>".to_owned(),
        ));
    }

    let (mut runtime_cfg, deps, spill_dir) = build_runtime_bundle(cfg, provider).await?;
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
) -> Result<(RuntimeConfig, RuntimeDeps, Option<Arc<TempDir>>), CliError> {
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
    let (registry, compactor) = build_coding_registry_and_compactor_with_spill(
        cfg, &provider, &sandbox, &policy, spill_path,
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

    Ok((runtime_cfg, deps, spill_dir))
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
