//! 四级优先级配置合并与网络/提示词/思考/输出上限解析。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use medal_core::ThinkingConfig;
use medal_protocol::PolicyMode;
use medal_provider::{CatalogModelEntry, ModelCatalog};

use crate::auth::AuthStore;
use crate::catalog_cache::{default_catalog_cache_path, default_medal_home};
use crate::error::CliError;
use crate::memory::{MemoryFile, compose_system_prompt_with_skills, discover_memory_files};
use crate::prompt::compose_default_base_prompt_with_prefs;
use crate::skills::{Skill, discover_skills};
use crate::{LaunchOptions, SandboxMode};

use super::model::{EndpointScope, resolve_endpoint_and_key, resolve_model_entry};
use super::{
    CustomModelConfig, FileConfig, ResolvedConfig, ResumeConfig, ResumePrompt, SandboxPreferences,
    SecurityOverrides, TuiPreferences, parse_thinking_spec, resolve_session_dir,
};

/// 按 `CLI > 项目 .medal.toml > 全局 config.toml > 模型目录/内置默认` 合并全部运行配置。
///
/// 设计意图：通过注入 `env_lookup` 闭包读取环境变量，彻底规避单元测试中修改全局环境变量的
/// `unsafe`（Edition 2024 中 `set_var` 为 unsafe）与并发竞态问题。
pub fn resolve_config(
    cli: &LaunchOptions,
    global_cfg: Option<FileConfig>,
    project_cfg: Option<FileConfig>,
    catalog: &ModelCatalog,
    use_color: bool,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedConfig, CliError> {
    resolve_config_with_auth(
        cli,
        global_cfg,
        project_cfg,
        catalog,
        use_color,
        &AuthStore::default(),
        env_lookup,
    )
}

/// 在 [`resolve_config`] 基础上注入 `~/.medal/auth.json` 凭据存储进行联合配置解析。
#[allow(clippy::too_many_lines)]
pub fn resolve_config_with_auth(
    cli: &LaunchOptions,
    global_cfg: Option<FileConfig>,
    project_cfg: Option<FileConfig>,
    catalog: &ModelCatalog,
    use_color: bool,
    auth: &AuthStore,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedConfig, CliError> {
    if cli.no_sandbox && cli.sandbox.is_some() {
        return Err(CliError::Config(
            "--no-sandbox cannot be combined with --sandbox".to_owned(),
        ));
    }
    if cli.config.is_some() && cli.trust_project_config {
        return Err(CliError::Config(
            "--config cannot be combined with --trust-project-config".to_owned(),
        ));
    }
    if cli.full_auto
        && (cli.no_sandbox || matches!(cli.sandbox, Some(SandboxMode::DangerFullAccess)))
    {
        return Err(CliError::Config(
            "--full-auto requires OS sandbox; use --yolo explicitly if running without sandbox"
                .to_owned(),
        ));
    }
    if cli.yolo && matches!(cli.sandbox, Some(SandboxMode::ReadOnly)) {
        return Err(CliError::Config(
            "--yolo cannot be combined with --sandbox read-only".to_owned(),
        ));
    }
    if cli.yolo && cli.full_auto {
        return Err(CliError::Config(
            "--yolo disables the OS sandbox and cannot be combined with --full-auto".to_owned(),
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
        resolve_model_entry(cli, &proj, &glob, catalog, auth, &env_lookup);

    let (base_url, api_key, api_key_source) = resolve_endpoint_and_key(
        cli.base_url.as_deref(),
        EndpointScope::new(&proj, &glob, catalog, true),
        custom_model.as_ref(),
        &mut catalog_entry,
        auth,
        &env_lookup,
    );

    let budget = catalog_entry.recommended_budget();
    let thinking = resolve_thinking_config(cli, &proj, &glob, &catalog_entry)?;
    let cache_ttl = proj.cache_ttl.or(glob.cache_ttl).unwrap_or_default();
    let security = SecurityOverrides::from_cli(cli);
    let (policy_mode, policy_rules) = security.policy(&proj, &glob)?;

    let read_only = matches!(cli.sandbox, Some(SandboxMode::ReadOnly));
    if policy_mode == PolicyMode::Yolo && security.sandbox == Some(true) {
        return Err(CliError::Config(
            "yolo mode disables the OS sandbox and conflicts with --sandbox / --full-auto; use --mode auto to bypass Ask prompts inside the OS sandbox"
                .to_owned(),
        ));
    }
    let sandbox_enabled = if policy_mode == PolicyMode::Yolo && !read_only {
        false
    } else {
        security.sandbox_enabled(&proj, &glob)
    };
    let sandbox_prefs = SandboxPreferences::merge(
        read_only,
        proj.sandbox_policy.as_ref(),
        glob.sandbox_policy.as_ref(),
    );
    let prompt_mem = resolve_system_prompt_and_memory(
        cli,
        &proj,
        &glob,
        &medal_home,
        &workspace_root,
        sandbox_enabled,
        &sandbox_prefs,
        read_only,
    );

    let max_tokens = resolve_max_tokens(&catalog_entry, &proj, &glob);

    let max_turn_steps = security.max_turn_steps(&proj, &glob);
    let max_subagent_steps = proj
        .max_subagent_steps
        .or(glob.max_subagent_steps)
        .filter(|&n| n > 0);
    let max_turn_duration_secs = proj
        .max_turn_duration_secs
        .or(glob.max_turn_duration_secs)
        .filter(|&n| n > 0);
    let subagent_timeout_secs = match proj.subagent_timeout_secs.or(glob.subagent_timeout_secs) {
        Some(0) => None,
        Some(secs) => Some(secs),
        None => Some(600),
    };
    let max_provider_retries = proj
        .max_provider_retries
        .or(glob.max_provider_retries)
        .unwrap_or(5);
    let max_token_continuations = proj
        .max_token_continuations
        .or(glob.max_token_continuations)
        .unwrap_or(3);
    let max_todo_closure_nudges = proj
        .max_todo_closure_nudges
        .or(glob.max_todo_closure_nudges)
        .unwrap_or(2);
    let doom_loop_warn_threshold = proj
        .doom_loop_warn_threshold
        .or(glob.doom_loop_warn_threshold)
        .unwrap_or(3);
    let doom_loop_break_threshold = proj
        .doom_loop_break_threshold
        .or(glob.doom_loop_break_threshold)
        .unwrap_or(5);
    let max_consecutive_error_steps = proj
        .max_consecutive_error_steps
        .or(glob.max_consecutive_error_steps)
        .unwrap_or(8);
    let synthesize_on_max_steps = proj
        .synthesize_on_max_steps
        .or(glob.synthesize_on_max_steps)
        .unwrap_or(true);
    let strict_read_before_edit = proj
        .strict_read_before_edit
        .or(glob.strict_read_before_edit)
        .unwrap_or(true);
    let resume = ResumeConfig::merge(proj.resume.as_ref(), glob.resume.as_ref());
    let explicit_cli_model = cli.model.is_some();
    let explicit_cli_provider = cli.provider.is_some();
    let explicit_cli_effort = cli.effort.is_some();
    let explicit_cli_mode = read_only || cli.yolo || cli.mode.is_some() || cli.full_auto;
    let tui = TuiPreferences::merge(cli.fullscreen, proj.tui.as_ref(), glob.tui.as_ref());
    let tui_theme = tui.theme.clone();
    let tui_expand = tui.expand.clone();
    let show_live_thinking = tui.show_live_thinking;

    let provider_filter = Some(catalog_entry.provider_id.as_str());
    let glob_model_net = glob
        .models
        .get(&model_id)
        .filter(|m| m.matches_provider(provider_filter));
    let proj_model_net = proj
        .models
        .get(&model_id)
        .filter(|m| m.matches_provider(provider_filter));
    let net = resolve_network_config(&glob, glob_model_net, &proj, proj_model_net);

    let approval = crate::reviewer::resolve(cli, &glob, &proj, policy_mode, sandbox_enabled)?;
    let mut config_warnings = glob.unknown_key_warnings;
    config_warnings.extend(proj.unknown_key_warnings);

    Ok(ResolvedConfig {
        approval,

        workspace_root,
        medal_home,
        session_dir,
        cache_path,
        explicit_config_path: cli.config.clone(),
        resume_prompt: if cli.system_prompt.is_some()
            || !prompt_mem.load_project_memory
            || !prompt_mem.load_skills
        {
            ResumePrompt::Replace
        } else if cli.append_system_prompt.is_some() {
            ResumePrompt::Append
        } else {
            ResumePrompt::Saved
        },
        trust_project_config: cli.trust_project_config,
        explicit_cli_trust_project_config: cli.trust_project_config,
        cli_base_url: cli.base_url.clone(),
        cli_provider: cli.provider.clone(),
        read_only,
        security,
        ephemeral: cli.ephemeral,
        load_project_memory: prompt_mem.load_project_memory,
        memory_files: prompt_mem.memory_files,
        load_skills: prompt_mem.load_skills,
        skills: prompt_mem.skills,
        base_system_prompt: prompt_mem.base_system_prompt,
        using_default_system_prompt: prompt_mem.using_default_system_prompt,
        append_system_prompt: prompt_mem.append_system_prompt,
        model_id,
        catalog_entry,
        base_url,
        api_key,
        api_key_source,
        extra_headers: net.extra_headers,
        api_version: net.api_version,
        ca_cert_path: net.ca_cert_path,
        proxy_url: net.proxy_url,
        connect_timeout_secs: net.connect_timeout_secs,
        idle_timeout_secs: net.idle_timeout_secs,
        request_timeout_secs: net.request_timeout_secs,
        budget,
        thinking,
        cache_ttl,
        policy_mode,
        policy_rules,
        system_prompt: prompt_mem.system_prompt,
        max_tokens,
        max_turn_steps,
        max_subagent_steps,
        max_turn_duration_secs,
        subagent_timeout_secs,
        max_provider_retries,
        max_token_continuations,
        max_todo_closure_nudges,
        doom_loop_warn_threshold,
        doom_loop_break_threshold,
        max_consecutive_error_steps,
        synthesize_on_max_steps,
        strict_read_before_edit,
        resume,
        explicit_cli_model,
        explicit_cli_provider,
        explicit_cli_effort,
        explicit_cli_mode,
        explicit_cli_approver: cli.approver.clone(),
        sandbox_enabled,
        sandbox_prefs,
        use_color,
        tui,
        tui_theme,
        tui_expand,
        show_live_thinking,
        config_warnings,
    })
}

pub(super) struct ResolvedNetworkConfig {
    pub(super) extra_headers: BTreeMap<String, String>,
    pub(super) api_version: Option<String>,
    pub(super) ca_cert_path: Option<PathBuf>,
    pub(super) proxy_url: Option<String>,
    pub(super) connect_timeout_secs: Option<u64>,
    pub(super) idle_timeout_secs: Option<u64>,
    pub(super) request_timeout_secs: Option<u64>,
}

pub(super) fn resolve_network_config(
    glob: &FileConfig,
    glob_model: Option<&CustomModelConfig>,
    proj: &FileConfig,
    proj_model: Option<&CustomModelConfig>,
) -> ResolvedNetworkConfig {
    let mut extra_headers = glob.extra_headers.clone();
    if let Some(m) = glob_model {
        extra_headers.extend(m.extra_headers.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    extra_headers.extend(
        proj.extra_headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    if let Some(m) = proj_model {
        extra_headers.extend(m.extra_headers.iter().map(|(k, v)| (k.clone(), v.clone())));
    }

    let api_version = proj_model
        .and_then(|m| m.api_version.clone())
        .or_else(|| proj.api_version.clone())
        .or_else(|| glob_model.and_then(|m| m.api_version.clone()))
        .or_else(|| glob.api_version.clone());
    let ca_cert_path = proj_model
        .and_then(|m| m.ca_cert_path.clone())
        .or_else(|| proj.ca_cert_path.clone())
        .or_else(|| glob_model.and_then(|m| m.ca_cert_path.clone()))
        .or_else(|| glob.ca_cert_path.clone());
    let proxy_url = proj_model
        .and_then(|m| m.proxy_url.clone())
        .or_else(|| proj.proxy_url.clone())
        .or_else(|| glob_model.and_then(|m| m.proxy_url.clone()))
        .or_else(|| glob.proxy_url.clone());
    let connect_timeout_secs = proj_model
        .and_then(|m| m.connect_timeout_secs)
        .or(proj.connect_timeout_secs)
        .or_else(|| glob_model.and_then(|m| m.connect_timeout_secs))
        .or(glob.connect_timeout_secs);
    let idle_timeout_secs = proj_model
        .and_then(|m| m.idle_timeout_secs)
        .or(proj.idle_timeout_secs)
        .or_else(|| glob_model.and_then(|m| m.idle_timeout_secs))
        .or(glob.idle_timeout_secs);
    let request_timeout_secs = proj_model
        .and_then(|m| m.request_timeout_secs)
        .or(proj.request_timeout_secs)
        .or_else(|| glob_model.and_then(|m| m.request_timeout_secs))
        .or(glob.request_timeout_secs);

    ResolvedNetworkConfig {
        extra_headers,
        api_version,
        ca_cert_path,
        proxy_url,
        connect_timeout_secs,
        idle_timeout_secs,
        request_timeout_secs,
    }
}

pub(super) fn resolve_max_tokens(
    catalog_entry: &CatalogModelEntry,
    proj: &FileConfig,
    glob: &FileConfig,
) -> u32 {
    let cap_max_out = u32::try_from(
        catalog_entry
            .capabilities
            .max_output_tokens
            .min(u64::from(u32::MAX)),
    )
    .unwrap_or(32_768);
    proj.max_tokens
        .or(glob.max_tokens)
        .unwrap_or_else(|| cap_max_out.min(32_768))
        .clamp(128, cap_max_out.max(128))
}

struct ResolvedPromptMemory {
    load_project_memory: bool,
    memory_files: Vec<MemoryFile>,
    load_skills: bool,
    skills: Vec<Skill>,
    base_system_prompt: String,
    using_default_system_prompt: bool,
    append_system_prompt: Option<String>,
    system_prompt: String,
}

#[allow(clippy::too_many_arguments)]
fn resolve_system_prompt_and_memory(
    cli: &LaunchOptions,
    proj: &FileConfig,
    glob: &FileConfig,
    medal_home: &Path,
    workspace_root: &Path,
    sandbox_enabled: bool,
    sandbox_prefs: &SandboxPreferences,
    read_only: bool,
) -> ResolvedPromptMemory {
    let custom_system_prompt = cli
        .system_prompt
        .clone()
        .or_else(|| proj.system_prompt.clone())
        .or_else(|| glob.system_prompt.clone());
    let using_default_system_prompt = custom_system_prompt.is_none();
    let base_system_prompt = custom_system_prompt.unwrap_or_else(|| {
        compose_default_base_prompt_with_prefs(
            workspace_root,
            sandbox_enabled,
            sandbox_prefs,
            read_only,
        )
    });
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
    let load_skills = !cli.no_skills && proj.load_skills.or(glob.load_skills).unwrap_or(true);
    let skills = if load_skills {
        discover_skills(medal_home, workspace_root)
    } else {
        Vec::new()
    };
    let system_prompt = compose_system_prompt_with_skills(
        &base_system_prompt,
        append_system_prompt.as_deref(),
        &memory_files,
        &skills,
    );
    ResolvedPromptMemory {
        load_project_memory,
        memory_files,
        load_skills,
        skills,
        base_system_prompt,
        using_default_system_prompt,
        append_system_prompt,
        system_prompt,
    }
}

fn resolve_thinking_config(
    cli: &LaunchOptions,
    proj: &FileConfig,
    glob: &FileConfig,
    entry: &CatalogModelEntry,
) -> Result<ThinkingConfig, CliError> {
    if let Some(cli_effort) = cli.effort.clone() {
        return Ok(cli_effort);
    }
    if let Some(raw) = proj.effort.as_deref() {
        return parse_thinking_spec(raw).map_err(Into::into);
    }
    if let Some(raw) = glob.effort.as_deref() {
        return parse_thinking_spec(raw).map_err(Into::into);
    }

    Ok(medal_app::settings::model_thinking(
        &entry.model_id,
        entry.capabilities.supports_thinking,
        None,
    ))
}
