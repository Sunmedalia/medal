use std::path::{Path, PathBuf};
use std::sync::Arc;

use medal_core::{
    CoreError, ExecutionSandbox, ModelProvider, PolicyConfig, PolicyEngine, ProtectedPathPolicy,
    RulePolicy, ShellPrefixPolicy,
};
use medal_provider::{
    ProviderBuildOptions, UnconfiguredProvider, build_provider_from_catalog_entry_with_options,
    build_shared_http_client, is_loopback_base_url,
};
use medal_sandbox::{
    NoopSandbox, ResourceLimits, SandboxEnvPolicy, SandboxOptions,
    default_sandbox_for_platform_with_options,
};

use crate::config::{ApiKeySource, ResolvedConfig};
use crate::error::CliError;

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
    build_provider_for_interactive_with_shared(cfg, None)
}

pub fn build_provider_for_interactive_with_shared(
    cfg: &ResolvedConfig,
    shared_client: Option<reqwest::Client>,
) -> Result<(Arc<dyn ModelProvider>, bool), CliError> {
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

/// 根据沙箱开关选择当前平台最优 [`ExecutionSandbox`]（macOS Seatbelt / Linux `bwrap` / `NoopSandbox`）。
pub fn build_sandbox(cfg: &ResolvedConfig) -> Result<Arc<dyn ExecutionSandbox>, CliError> {
    build_sandbox_with_spill(cfg, None)
}

/// 同 [`build_sandbox`]，可选将截断落盘目录与外部 Skill 目录注册为仅限只读的路径白名单。
pub fn build_sandbox_with_spill(
    cfg: &ResolvedConfig,
    spill_dir: Option<&Path>,
) -> Result<Arc<dyn ExecutionSandbox>, CliError> {
    let mut read_only_roots: Vec<PathBuf> = spill_dir.into_iter().map(Path::to_path_buf).collect();
    for skill_root in cfg.external_skill_roots() {
        if !read_only_roots.contains(&skill_root) {
            read_only_roots.push(skill_root);
        }
    }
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

    let mut denied_read_paths = Vec::new();
    if !cfg.ephemeral {
        denied_read_paths.push(cfg.session_dir.clone());
    }

    if cfg.sandbox_enabled {
        let options = SandboxOptions {
            read_only_roots,
            denied_read_paths,
            extra_writable_paths: if cfg.read_only {
                Vec::new()
            } else {
                cfg.sandbox_prefs.extra_writable_paths.clone()
            },
            allow_read_paths: cfg.sandbox_prefs.allow_read_paths.clone(),
            allow_unix_sockets: if cfg.read_only {
                Vec::new()
            } else {
                cfg.sandbox_prefs.allow_unix_sockets.clone()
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

pub(super) fn can_reuse_http_pool(base: &ResolvedConfig, target: &ResolvedConfig) -> bool {
    let base_loopback = base.base_url.as_deref().is_some_and(is_loopback_base_url);
    let target_loopback = target.base_url.as_deref().is_some_and(is_loopback_base_url);
    base_loopback == target_loopback
        && base.ca_cert_path == target.ca_cert_path
        && base.proxy_url == target.proxy_url
        && base.connect_timeout_secs == target.connect_timeout_secs
        && base.idle_timeout_secs == target.idle_timeout_secs
        && base.request_timeout_secs == target.request_timeout_secs
}
