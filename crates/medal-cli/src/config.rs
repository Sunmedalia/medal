//! 四级配置加载、合并与优先级解析（`CLI > 项目 .medal.toml > 全局 ~/.medal/config.toml > 模型目录/内置默认`）。

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use medal_core::{
    CacheTtl, ContextBudget, PolicyRule, ProviderCapabilities, ReasoningEffort, ThinkingConfig,
};
use medal_protocol::PolicyMode;
use medal_provider::{CatalogModelEntry, ModelCatalog, WireProtocol};
use serde::Deserialize;

use crate::catalog_cache::{default_catalog_cache_path, default_medal_home, default_session_dir};
use crate::cli::{Cli, SandboxModeArg};
use crate::error::CliError;
use crate::memory::{MemoryFile, compose_system_prompt, discover_memory_files};

/// Default Coding Agent 系统提示词（刻意保持短小且字节级稳定，以最大化命中 Prompt Cache）。
pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are medal, a meticulous software engineering agent working inside a sandboxed repository workspace.
Inspect relevant files before modifying code, make focused edits, verify changes with tests or checks when applicable, and report only directly observed file paths, symbols, and command results.";

/// 全局（`~/.medal/config.toml`）与工作区级（`<workspace>/.medal.toml`）共享的 TOML 配置文件结构。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FileConfig {
    /// 默认提供商标识（例如 `"anthropic"`、`"openai"`、`"deepseek"`）。
    pub provider: Option<String>,
    /// 默认模型 ID（例如 `"claude-sonnet-5-6"`、`"gpt-6.3-astra"`、`"deepseek-flash"`）。
    pub model: Option<String>,
    /// 覆盖上游 API Base URL。
    pub base_url: Option<String>,
    /// 自定义读取 API Key 的环境变量名。
    pub api_key_env: Option<String>,
    /// 默认策略模式（支持 `"standard"` / `"plan"` / `"auto-edit"` / `"bypass-approvals"` / `"dangerously-bypass-all"`）。
    pub policy_mode: Option<String>,
    /// 默认推理思考深度（`"low"` / `"medium"` / `"high"` / `"xhigh"` / `"max"` / `"off"`）。
    pub effort: Option<String>,
    /// Prompt Cache 保留时长（`"standard"` 或 `"extended"`）。
    pub cache_ttl: Option<CacheTtl>,
    /// 是否默认启用 OS 进程沙箱。
    pub sandbox: Option<bool>,
    /// 覆盖会话日志目录。
    pub session_dir: Option<PathBuf>,
    /// 覆盖系统提示词。
    pub system_prompt: Option<String>,
    /// 在系统提示词末尾追加附加指令文本。
    pub append_system_prompt: Option<String>,
    /// 是否自动发现 `MEDAL.md` / `AGENTS.md` / `CLAUDE.md`（默认 `true`）。
    pub load_project_memory: Option<bool>,
    /// 单步最大生成 Token 数。
    pub max_tokens: Option<u32>,
    /// 单轮 Turn 最大推理-工具循环步数。
    pub max_turn_steps: Option<usize>,
    /// 附加的声明式权限策略规则（全局规则在先，项目规则追加在后）。
    pub policy_rules: Vec<PolicyRule>,
    /// 自定义模型覆盖映射（键为模型 ID，例如 `[models."my-local-qwen"]`）。
    pub models: BTreeMap<String, CustomModelConfig>,
}

/// 用户在 TOML 中声明或覆写的自定义模型能力与线协议参数。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CustomModelConfig {
    /// 可选提供商标识覆盖。
    pub provider: Option<String>,
    /// 线协议选择（`anthropic_messages` / `open_ai_responses` / `open_ai_chat`）。
    pub protocol: Option<WireProtocol>,
    /// 可选专属 API Base URL。
    pub base_url: Option<String>,
    /// 可选读取密钥的环境变量名。
    pub api_key_env: Option<String>,
    /// 自定义上下文窗口上限。
    pub context_window: Option<u64>,
    /// 自定义单步输出上限。
    pub max_output_tokens: Option<u64>,
    /// 是否启用思考能力。
    pub supports_thinking: Option<bool>,
    /// 是否允许传递 `temperature`。
    pub supports_temperature: Option<bool>,
    /// 是否在多轮工具历史中回传 `reasoning_content`（适配 DeepSeek 兼容模型）。
    pub preserve_reasoning_content: Option<bool>,
    /// 可选主动上下文压缩 Token 上限。
    pub max_compaction_trigger_tokens: Option<u64>,
}

/// 恢复会话时本次调用对已保存系统提示词的处理方式。
#[derive(Debug, Clone, Copy)]
pub enum ResumePrompt {
    /// 沿用会话根节点的提示词。
    Saved,
    /// 使用本次配置合成的完整提示词。
    Replace,
    /// 保留原提示词，仅追加本次显式传入的指令。
    Append,
}

/// 经四级优先级合并后的最终运行时确定性配置。
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResolvedConfig {
    /// 规范化工作区根目录。
    pub workspace_root: PathBuf,
    /// `medal` 全局状态根目录（默认 `~/.medal`）。
    pub medal_home: PathBuf,
    /// JSONL 会话日志根目录。
    pub session_dir: PathBuf,
    /// `models.dev` 磁盘缓存文件路径。
    pub cache_path: PathBuf,
    /// 显式指定的 `--config` 文件路径（如有）。
    pub explicit_config_path: Option<PathBuf>,
    /// 是否已显式信任项目级配置与提权声明。
    pub trust_project_config: bool,
    /// 是否仅在内存中运行本次会话（不落盘到 JSONL）。
    pub ephemeral: bool,
    /// 是否启用项目记忆发现。
    pub load_project_memory: bool,
    /// 已加载的项目与用户记忆文件清单。
    pub memory_files: Vec<MemoryFile>,
    /// 拼接记忆文件之前的基础系统提示词（便于 `/memory reload` 重装）。
    pub base_system_prompt: String,
    /// 仅恢复已有会话时生效，不改写原会话。
    pub resume_prompt: ResumePrompt,
    /// 附加系统提示词（如有）。
    pub append_system_prompt: Option<String>,
    /// 最终选用的模型 ID。
    pub model_id: String,
    /// 解析后的模型目录条目（封装协议、能力画像、定价与方言标志）。
    pub catalog_entry: CatalogModelEntry,
    /// 命令行或环境指定的网关，热切换时仍优先于文件配置。
    pub cli_base_url: Option<String>,
    /// 是否强制整个进程的代理只读。
    pub read_only: bool,
    /// 最终覆盖或继承的 API Base URL。
    pub base_url: Option<String>,
    /// 从环境变量加载的 API Key（推理执行前校验；只读子命令可为空）。
    pub api_key: Option<String>,
    /// 上下文窗口与压缩预算。
    pub budget: ContextBudget,
    /// 思考/推理配置。
    pub thinking: ThinkingConfig,
    /// Prompt Cache 保留窗口。
    pub cache_ttl: CacheTtl,
    /// 初始权限策略模式。
    pub policy_mode: PolicyMode,
    /// 合并后的自定义权限规则列表。
    pub policy_rules: Vec<PolicyRule>,
    /// 最终系统提示词（含追加提示词与发现的记忆文件）。
    pub system_prompt: String,
    /// 单步最大生成 Token 数。
    pub max_tokens: u32,
    /// 单轮 Turn 最大步数上限。
    pub max_turn_steps: usize,
    /// 是否启用 OS 级沙箱。
    pub sandbox_enabled: bool,
    /// 是否输出 ANSI 彩色样式。
    pub use_color: bool,
}

/// 从磁盘读取并解析 TOML 配置文件；当文件不存在时返回 `Ok(None)`。
pub fn load_toml_file(path: &Path) -> Result<Option<FileConfig>, CliError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(CliError::Io(err)),
    };
    let parsed: FileConfig = toml::from_str(&raw)
        .map_err(|err| CliError::Parse(format!("failed to parse '{}': {err}", path.display())))?;
    Ok(Some(parsed))
}

/// 返回默认全局配置文件路径（`~/.medal/config.toml`）。
pub fn default_global_config_path() -> PathBuf {
    default_medal_home().join("config.toml")
}

/// 解析策略模式字符串（同时兼容短横线与下划线写法）。
pub fn parse_policy_mode(raw: &str) -> Result<PolicyMode, CliError> {
    match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "standard" | "default" => Ok(PolicyMode::Standard),
        "plan" | "readonly" | "read-only" => Ok(PolicyMode::Plan),
        "auto-edit" | "autoedit" | "accept-edits" => Ok(PolicyMode::AutoEdit),
        "bypass-approvals" | "bypass" => Ok(PolicyMode::BypassApprovals),
        "dangerously-bypass-all" | "dangerously" | "yolo" => Ok(PolicyMode::DangerouslyBypassAll),
        other => Err(CliError::Parse(format!(
            "unknown policy mode '{other}'; expected standard, plan, auto-edit, bypass-approvals, or dangerously-bypass-all"
        ))),
    }
}

/// 解析推理深度档位字符串。
pub fn parse_effort(raw: &str) -> Result<ReasoningEffort, CliError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Ok(ReasoningEffort::Low),
        "medium" | "med" => Ok(ReasoningEffort::Medium),
        "high" => Ok(ReasoningEffort::High),
        "xhigh" | "x-high" => Ok(ReasoningEffort::XHigh),
        "max" => Ok(ReasoningEffort::Max),
        other => Err(CliError::Parse(format!(
            "unknown reasoning effort '{other}'; expected low, medium, high, xhigh, or max"
        ))),
    }
}

/// 解析思考档位或关闭指令（供 `/effort` 与配置复用）。
pub fn parse_thinking_spec(raw: &str) -> Result<ThinkingConfig, CliError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "disabled" | "none" => Ok(ThinkingConfig::disabled()),
        other => Ok(ThinkingConfig::adaptive(parse_effort(other)?)),
    }
}

pub(crate) fn resolve_session_dir(
    cli: &Cli,
    global: Option<&FileConfig>,
    project: Option<&FileConfig>,
) -> PathBuf {
    cli.session_dir
        .clone()
        .or_else(|| project.and_then(|cfg| cfg.session_dir.clone()))
        .or_else(|| global.and_then(|cfg| cfg.session_dir.clone()))
        .unwrap_or_else(default_session_dir)
}

/// 按 `CLI > 项目 .medal.toml > 全局 config.toml > 模型目录/内置默认` 合并全部运行配置。
///
/// 设计意图：通过注入 `env_lookup` 闭包读取环境变量，彻底规避单元测试中修改全局环境变量的
/// `unsafe`（Edition 2024 中 `set_var` 为 unsafe）与并发竞态问题。
pub fn resolve_config(
    cli: &Cli,
    global_cfg: Option<FileConfig>,
    project_cfg: Option<FileConfig>,
    catalog: &ModelCatalog,
    use_color: bool,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedConfig, CliError> {
    if cli.full_auto
        && (cli.no_sandbox || matches!(cli.sandbox, Some(SandboxModeArg::DangerFullAccess)))
    {
        return Err(CliError::Config(
            "--full-auto requires OS sandbox; use --dangerously-skip-permissions explicitly if running without sandbox"
                .to_owned(),
        ));
    }

    let trust_project_config = cli.trust_project_config || cli.config.is_some();
    let glob = global_cfg.unwrap_or_default();
    let proj = project_cfg
        .filter(|_| trust_project_config)
        .unwrap_or_default();

    let medal_home = default_medal_home();
    let workspace_root =
        std::fs::canonicalize(&cli.workspace).unwrap_or_else(|_| cli.workspace.clone());
    let session_dir = resolve_session_dir(cli, Some(&glob), Some(&proj));
    let cache_path = default_catalog_cache_path();

    let (model_id, mut catalog_entry, custom_model) =
        resolve_model_entry(cli, &proj, &glob, catalog);

    let (base_url, api_key) = resolve_endpoint_and_key(
        cli,
        &proj,
        &glob,
        custom_model.as_ref(),
        &mut catalog_entry,
        &env_lookup,
    );

    let budget = catalog_entry.recommended_budget();
    let thinking = resolve_thinking_config(cli, &proj, &glob, &catalog_entry)?;
    let cache_ttl = proj.cache_ttl.or(glob.cache_ttl).unwrap_or_default();
    let (policy_mode, policy_rules) = resolve_policy_mode_and_rules(cli, &proj, &glob)?;

    let (
        load_project_memory,
        memory_files,
        base_system_prompt,
        append_system_prompt,
        system_prompt,
    ) = resolve_system_prompt_and_memory(cli, &proj, &glob, &medal_home, &workspace_root);

    let cap_max_out = u32::try_from(
        catalog_entry
            .capabilities
            .max_output_tokens
            .min(u64::from(u32::MAX)),
    )
    .unwrap_or(16_384);
    let max_tokens = proj
        .max_tokens
        .or(glob.max_tokens)
        .unwrap_or_else(|| cap_max_out.min(16_384))
        .clamp(128, cap_max_out.max(128));

    let max_turn_steps = cli
        .max_turns
        .or(proj.max_turn_steps)
        .or(glob.max_turn_steps)
        .unwrap_or(32)
        .max(1);
    let sandbox_enabled = resolve_sandbox_enabled(cli, &proj, &glob);

    Ok(ResolvedConfig {
        workspace_root,
        medal_home,
        session_dir,
        cache_path,
        explicit_config_path: cli.config.clone(),
        resume_prompt: if cli.system_prompt.is_some() || !load_project_memory {
            ResumePrompt::Replace
        } else if cli.append_system_prompt.is_some() {
            ResumePrompt::Append
        } else {
            ResumePrompt::Saved
        },
        trust_project_config: cli.trust_project_config,
        cli_base_url: cli.base_url.clone(),
        read_only: matches!(cli.sandbox, Some(SandboxModeArg::ReadOnly)),
        ephemeral: cli.ephemeral,
        load_project_memory,
        memory_files,
        base_system_prompt,
        append_system_prompt,
        model_id,
        catalog_entry,
        base_url,
        api_key,
        budget,
        thinking,
        cache_ttl,
        policy_mode,
        policy_rules,
        system_prompt,
        max_tokens,
        max_turn_steps,
        sandbox_enabled,
        use_color,
    })
}

fn resolve_model_entry(
    cli: &Cli,
    proj: &FileConfig,
    glob: &FileConfig,
    catalog: &ModelCatalog,
) -> (String, CatalogModelEntry, Option<CustomModelConfig>) {
    let provider_hint = cli
        .provider
        .clone()
        .or_else(|| proj.provider.clone())
        .or_else(|| glob.provider.clone());
    let model_id = cli
        .model
        .clone()
        .or_else(|| proj.model.clone())
        .or_else(|| glob.model.clone())
        .unwrap_or_else(|| "claude-sonnet-5-6".to_owned());

    let custom_model = proj
        .models
        .get(&model_id)
        .cloned()
        .or_else(|| glob.models.get(&model_id).cloned());

    let entry = build_effective_catalog_entry(
        catalog,
        provider_hint.as_deref(),
        &model_id,
        custom_model.as_ref(),
    );
    (model_id, entry, custom_model)
}

fn resolve_endpoint_and_key(
    cli: &Cli,
    proj: &FileConfig,
    glob: &FileConfig,
    custom_model: Option<&CustomModelConfig>,
    catalog_entry: &mut CatalogModelEntry,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> (Option<String>, Option<String>) {
    let base_url = cli
        .base_url
        .clone()
        .or_else(|| proj.base_url.clone())
        .or_else(|| glob.base_url.clone())
        .or_else(|| custom_model.and_then(|c| c.base_url.clone()))
        .or_else(|| catalog_entry.base_url.clone());
    catalog_entry.base_url.clone_from(&base_url);

    let configured_api_env = proj
        .api_key_env
        .clone()
        .or_else(|| glob.api_key_env.clone())
        .or_else(|| custom_model.and_then(|c| c.api_key_env.clone()));
    let api_key = resolve_api_key(configured_api_env.as_deref(), catalog_entry, env_lookup);
    (base_url, api_key)
}

fn resolve_system_prompt_and_memory(
    cli: &Cli,
    proj: &FileConfig,
    glob: &FileConfig,
    medal_home: &Path,
    workspace_root: &Path,
) -> (bool, Vec<MemoryFile>, String, Option<String>, String) {
    let base_system_prompt = cli
        .system_prompt
        .clone()
        .or_else(|| proj.system_prompt.clone())
        .or_else(|| glob.system_prompt.clone())
        .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_owned());
    let append_system_prompt = cli
        .append_system_prompt
        .clone()
        .or_else(|| proj.append_system_prompt.clone())
        .or_else(|| glob.append_system_prompt.clone());
    let load_project_memory = !cli.no_memory
        && proj
            .load_project_memory
            .or(glob.load_project_memory)
            .unwrap_or(true);
    let memory_files = if load_project_memory {
        discover_memory_files(medal_home, workspace_root)
    } else {
        Vec::new()
    };
    let system_prompt = compose_system_prompt(
        &base_system_prompt,
        append_system_prompt.as_deref(),
        &memory_files,
    );
    (
        load_project_memory,
        memory_files,
        base_system_prompt,
        append_system_prompt,
        system_prompt,
    )
}

/// 在运行时基于现有会话配置解析 `/model` 切换目标（支持 `<model>` 与 `<provider>/<model>`）。
pub fn resolve_model_override(
    current: &ResolvedConfig,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
    catalog: &ModelCatalog,
    target_spec: &str,
    explicit_effort: Option<ReasoningEffort>,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedConfig, CliError> {
    let trimmed = target_spec.trim();
    if trimmed.is_empty() {
        return Err(CliError::Parse("model id must not be empty".to_owned()));
    }

    let glob = global_cfg.cloned().unwrap_or_default();
    let proj = project_cfg
        .filter(|_| current.trust_project_config || current.explicit_config_path.is_some())
        .cloned()
        .unwrap_or_default();

    // 优先查合并目录与自定义模型表；`ModelCatalog::lookup` 本身已支持 `<provider>/<model>`，
    // 未收录的带斜杠模型名（如 `workbuddy-ai/deepseek-v4.1-flash`）会原样保留到 `entry.model_id`。
    let resolved_from_catalog = catalog.lookup(None, trimmed);
    let lookup_id = resolved_from_catalog.map_or(trimmed, |e| e.model_id.as_str());
    let provider_hint = resolved_from_catalog.map(|e| e.provider_id.as_str());

    let custom_model = proj
        .models
        .get(trimmed)
        .or_else(|| proj.models.get(lookup_id))
        .or_else(|| glob.models.get(trimmed))
        .or_else(|| glob.models.get(lookup_id))
        .cloned();
    let mut entry =
        build_effective_catalog_entry(catalog, provider_hint, lookup_id, custom_model.as_ref());
    let model_id = entry.model_id.clone();

    // 若未全局/项目硬覆盖 base_url，切换到新模型时允许采用新模型自己的官方地址。
    let global_url_override = proj
        .base_url
        .clone()
        .or_else(|| glob.base_url.clone())
        .or_else(|| custom_model.as_ref().and_then(|c| c.base_url.clone()));
    let base_url = current
        .cli_base_url
        .clone()
        .or(global_url_override)
        .or_else(|| entry.base_url.clone());
    entry.base_url.clone_from(&base_url);

    let configured_api_env = proj
        .api_key_env
        .clone()
        .or_else(|| glob.api_key_env.clone())
        .or_else(|| custom_model.as_ref().and_then(|c| c.api_key_env.clone()));
    let api_key = resolve_api_key(configured_api_env.as_deref(), &entry, &env_lookup);

    let budget = entry.recommended_budget();
    let thinking = if let Some(effort) = explicit_effort {
        ThinkingConfig::adaptive(effort)
    } else if !entry.capabilities.supports_thinking {
        ThinkingConfig::disabled()
    } else {
        let default_effort = if entry.model_id == "claude-opus-5-6" {
            ReasoningEffort::High
        } else {
            ReasoningEffort::Medium
        };
        ThinkingConfig::adaptive(default_effort)
    };

    let cap_max_out = u32::try_from(
        entry
            .capabilities
            .max_output_tokens
            .min(u64::from(u32::MAX)),
    )
    .unwrap_or(16_384);
    let max_tokens = proj
        .max_tokens
        .or(glob.max_tokens)
        .unwrap_or_else(|| cap_max_out.min(16_384))
        .clamp(128, cap_max_out.max(128));

    let mut next = current.clone();
    next.model_id = model_id;
    next.catalog_entry = entry;
    next.base_url = base_url;
    next.api_key = api_key;
    next.budget = budget;
    next.thinking = thinking;
    next.max_tokens = max_tokens;
    Ok(next)
}

fn resolve_sandbox_enabled(cli: &Cli, proj: &FileConfig, glob: &FileConfig) -> bool {
    if cli.no_sandbox || matches!(cli.sandbox, Some(SandboxModeArg::DangerFullAccess)) {
        return false;
    }
    if cli.full_auto
        || matches!(
            cli.sandbox,
            Some(SandboxModeArg::WorkspaceWrite | SandboxModeArg::ReadOnly)
        )
    {
        return true;
    }
    proj.sandbox.or(glob.sandbox).unwrap_or(true)
}

fn resolve_policy_mode_and_rules(
    cli: &Cli,
    proj: &FileConfig,
    glob: &FileConfig,
) -> Result<(PolicyMode, Vec<PolicyRule>), CliError> {
    let policy_mode = if matches!(cli.sandbox, Some(SandboxModeArg::ReadOnly)) {
        PolicyMode::Plan
    } else if cli.dangerously_skip_permissions {
        PolicyMode::DangerouslyBypassAll
    } else if let Some(cli_mode) = cli.mode {
        cli_mode.into()
    } else if cli.full_auto {
        PolicyMode::BypassApprovals
    } else if let Some(raw) = proj.policy_mode.as_deref() {
        parse_policy_mode(raw)?
    } else if let Some(raw) = glob.policy_mode.as_deref() {
        parse_policy_mode(raw)?
    } else {
        PolicyMode::Standard
    };

    let mut rules = glob.policy_rules.clone();
    rules.extend(proj.policy_rules.iter().cloned());
    Ok((policy_mode, rules))
}

fn build_effective_catalog_entry(
    catalog: &ModelCatalog,
    provider_hint: Option<&str>,
    model_id: &str,
    custom: Option<&CustomModelConfig>,
) -> CatalogModelEntry {
    let mut entry = if let Some(found) = catalog.lookup(provider_hint, model_id) {
        found.clone()
    } else {
        let inferred_provider = provider_hint.map_or_else(
            || infer_provider_from_model(model_id),
            str::to_ascii_lowercase,
        );
        let protocol = match inferred_provider.as_str() {
            "anthropic" => WireProtocol::AnthropicMessages,
            "openai" => {
                if model_id.starts_with("gpt-6")
                    || model_id.starts_with("gpt-5")
                    || model_id.starts_with("o3")
                    || model_id.starts_with("o4")
                {
                    WireProtocol::OpenAiResponses
                } else {
                    WireProtocol::OpenAiChat
                }
            }
            _ => WireProtocol::OpenAiChat,
        };
        CatalogModelEntry {
            provider_id: inferred_provider.clone(),
            model_id: model_id.to_owned(),
            display_name: model_id.to_owned(),
            protocol,
            base_url: None,
            env_vars: Vec::new(),
            capabilities: ProviderCapabilities::default(),
            preserve_reasoning_content: inferred_provider == "deepseek",
            supports_temperature: protocol == WireProtocol::OpenAiChat,
            pricing: None,
            max_compaction_trigger_tokens: None,
        }
    };

    if let Some(c) = custom {
        if let Some(p) = &c.provider {
            entry.provider_id = p.trim().to_ascii_lowercase();
        }
        if let Some(proto) = c.protocol {
            entry.protocol = proto;
        }
        if let Some(ctx) = c.context_window {
            entry.capabilities.context_window = ctx;
        }
        if let Some(out) = c.max_output_tokens {
            entry.capabilities.max_output_tokens = out;
        }
        if let Some(think) = c.supports_thinking {
            entry.capabilities.supports_thinking = think;
        }
        if let Some(temp) = c.supports_temperature {
            entry.supports_temperature = temp;
        }
        if let Some(preserve) = c.preserve_reasoning_content {
            entry.preserve_reasoning_content = preserve;
        }
        if let Some(cap) = c.max_compaction_trigger_tokens {
            entry.max_compaction_trigger_tokens = Some(cap);
        }
    }

    entry
}

fn infer_provider_from_model(model_id: &str) -> String {
    let lower = model_id.to_ascii_lowercase();
    if lower.starts_with("claude") || lower.starts_with("opus") || lower.starts_with("sonnet") {
        "anthropic".to_owned()
    } else if lower.starts_with("gpt-") || lower.starts_with("o3") || lower.starts_with("o4") {
        "openai".to_owned()
    } else if lower.contains("deepseek") {
        "deepseek".to_owned()
    } else {
        "openai-compatible".to_owned()
    }
}

fn resolve_api_key(
    configured_env: Option<&str>,
    entry: &CatalogModelEntry,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let lookup = |name: &str| env_lookup(name).filter(|v| !v.trim().is_empty());
    if let Some(name) = configured_env {
        return lookup(name);
    }

    // 协议兼容不代表共享凭据。官方密钥只用于对应提供商的官方地址。
    let endpoint = entry
        .base_url
        .as_deref()
        .map(|url| url.trim_end_matches('/'));
    let key = match entry.provider_id.as_str() {
        "openai" if matches!(endpoint, None | Some("https://api.openai.com/v1")) => {
            lookup("OPENAI_API_KEY")
        }
        "anthropic" if matches!(endpoint, None | Some("https://api.anthropic.com")) => {
            lookup("ANTHROPIC_API_KEY")
        }
        "deepseek"
            if matches!(
                endpoint,
                None | Some(
                    "https://api.deepseek.com"
                        | "https://api.deepseek.com/v1"
                        | "https://api.deepseek.com/anthropic"
                )
            ) =>
        {
            lookup("DEEPSEEK_API_KEY")
        }
        "openai" | "anthropic" | "deepseek" => None,
        _ => {
            let name = format!(
                "{}_API_KEY",
                entry.provider_id.replace('-', "_").to_ascii_uppercase()
            );
            if entry.env_vars.contains(&name) {
                lookup(&name)
            } else {
                None
            }
        }
    };
    key.or_else(|| lookup("MEDAL_API_KEY"))
}

fn resolve_thinking_config(
    cli: &Cli,
    proj: &FileConfig,
    glob: &FileConfig,
    entry: &CatalogModelEntry,
) -> Result<ThinkingConfig, CliError> {
    if let Some(cli_effort) = cli.effort {
        return Ok(ThinkingConfig::adaptive(cli_effort.into()));
    }
    if let Some(raw) = proj.effort.as_deref() {
        return parse_thinking_spec(raw);
    }
    if let Some(raw) = glob.effort.as_deref() {
        return parse_thinking_spec(raw);
    }

    if !entry.capabilities.supports_thinking {
        return Ok(ThinkingConfig::disabled());
    }

    let default_effort = if entry.model_id == "claude-opus-5-6" {
        ReasoningEffort::High
    } else {
        ReasoningEffort::Medium
    };
    Ok(ThinkingConfig::adaptive(default_effort))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use clap::Parser;
    use medal_core::PolicyAction;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn config_precedence_cli_overrides_project_which_overrides_global() {
        let dir = tempdir().unwrap();
        let cli = Cli::parse_from([
            "medal",
            "--trust-project-config",
            "--workspace",
            dir.path().to_str().unwrap(),
            "--model",
            "gpt-6.3-astra",
            "--effort",
            "high",
            "--mode",
            "bypass-approvals",
        ]);

        let global = FileConfig {
            model: Some("claude-sonnet-5-6".to_owned()),
            policy_mode: Some("standard".to_owned()),
            effort: Some("low".to_owned()),
            sandbox: Some(true),
            policy_rules: vec![PolicyRule {
                id: "glob-rule".to_owned(),
                tool_pattern: Some("grep".to_owned()),
                capability: None,
                action: PolicyAction::Allow,
                hard_deny: false,
                reason: None,
            }],
            ..FileConfig::default()
        };

        let project = FileConfig {
            model: Some("deepseek-flash".to_owned()),
            policy_mode: Some("auto-edit".to_owned()),
            sandbox: Some(false),
            policy_rules: vec![PolicyRule {
                id: "proj-rule".to_owned(),
                tool_pattern: Some("shell_exec".to_owned()),
                capability: None,
                action: PolicyAction::Ask,
                hard_deny: false,
                reason: Some("confirm shell".to_owned()),
            }],
            ..FileConfig::default()
        };

        let env_map = HashMap::from([("OPENAI_API_KEY", "sk-openai-test")]);
        let resolved = resolve_config(
            &cli,
            Some(global),
            Some(project),
            &ModelCatalog::builtin(),
            false,
            |k| env_map.get(k).map(|v| (*v).to_owned()),
        )
        .unwrap();

        assert_eq!(resolved.model_id, "gpt-6.3-astra");
        assert_eq!(
            resolved.catalog_entry.protocol,
            WireProtocol::OpenAiResponses
        );
        assert_eq!(resolved.policy_mode, PolicyMode::BypassApprovals);
        assert_eq!(resolved.thinking.effort, Some(ReasoningEffort::High));
        assert!(!resolved.sandbox_enabled);
        assert_eq!(resolved.api_key.as_deref(), Some("sk-openai-test"));
        assert_eq!(resolved.budget.compaction_trigger_tokens(), 240_000);
        assert_eq!(resolved.policy_rules.len(), 2);
        assert_eq!(resolved.policy_rules[0].id, "glob-rule");
        assert_eq!(resolved.policy_rules[1].id, "proj-rule");
    }

    #[test]
    fn parses_toml_custom_models_and_policy_modes() {
        let toml_raw = r#"
            model = "my-local-deepseek"
            policy_mode = "auto-edit"
            effort = "xhigh"

            [models."my-local-deepseek"]
            protocol = "open_ai_chat"
            base_url = "http://127.0.0.1:11434/v1"
            context_window = 128000
            max_output_tokens = 16384
            supports_thinking = true
            preserve_reasoning_content = true
        "#;
        let parsed: FileConfig = toml::from_str(toml_raw).unwrap();
        let cli = Cli::parse_from(["medal", "--trust-project-config"]);
        let resolved = resolve_config(
            &cli,
            None,
            Some(parsed),
            &ModelCatalog::builtin(),
            false,
            |_| None,
        )
        .unwrap();

        assert_eq!(resolved.model_id, "my-local-deepseek");
        assert_eq!(resolved.policy_mode, PolicyMode::AutoEdit);
        assert_eq!(resolved.thinking.effort, Some(ReasoningEffort::XHigh));
        assert_eq!(
            resolved.base_url.as_deref(),
            Some("http://127.0.0.1:11434/v1")
        );
        assert!(resolved.catalog_entry.preserve_reasoning_content);
        assert_eq!(resolved.budget.context_window, 128_000);
    }

    #[test]
    fn full_auto_requires_sandbox_and_model_override_switches_provider_cleanly() {
        let bad_cli = Cli::parse_from(["medal", "--full-auto", "--no-sandbox"]);
        assert!(
            resolve_config(
                &bad_cli,
                None,
                None,
                &ModelCatalog::builtin(),
                false,
                |_| None
            )
            .is_err()
        );

        let auto_cli = Cli::parse_from(["medal", "--full-auto"]);
        let resolved = resolve_config(
            &auto_cli,
            None,
            None,
            &ModelCatalog::builtin(),
            false,
            |_| None,
        )
        .unwrap();
        assert!(resolved.sandbox_enabled);
        assert_eq!(resolved.policy_mode, PolicyMode::BypassApprovals);

        let ro_cli = Cli::parse_from(["medal", "--sandbox", "read-only"]);
        let ro_resolved =
            resolve_config(&ro_cli, None, None, &ModelCatalog::builtin(), false, |_| {
                None
            })
            .unwrap();
        assert!(ro_resolved.sandbox_enabled);
        assert_eq!(ro_resolved.policy_mode, PolicyMode::Plan);

        let env_map = HashMap::from([("OPENAI_API_KEY", "sk-openai")]);
        let switched = resolve_model_override(
            &ro_resolved,
            None,
            None,
            &ModelCatalog::builtin(),
            "openai/gpt-6.3-astra",
            Some(ReasoningEffort::XHigh),
            |k| env_map.get(k).map(|v| (*v).to_owned()),
        )
        .unwrap();
        assert_eq!(switched.model_id, "gpt-6.3-astra");
        assert_eq!(switched.api_key.as_deref(), Some("sk-openai"));
        assert_eq!(switched.thinking.effort, Some(ReasoningEffort::XHigh));
        assert_eq!(switched.budget.compaction_trigger_tokens(), 240_000);
    }
}
