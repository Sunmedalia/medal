//! 四级配置加载、合并与优先级解析（`CLI > 项目 .medal.toml > 全局 ~/.medal/config.toml > 模型目录/内置默认`）。

use std::collections::BTreeMap;
use std::fmt;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use medal_core::{
    CacheTtl, ContextBudget, PolicyRule, ReasoningEffort, SessionState, ThinkingConfig,
};
use medal_protocol::{EntryId, PolicyMode, SessionEntry, SessionId, TodoItem};
use medal_provider::{CatalogModelEntry, HttpClientConfig, ModelCatalog, WireProtocol};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::auth::{
    AuthStore, mask_api_key, normalize_provider_id, provider_endpoint_matches_official,
};
use crate::catalog_cache::{default_catalog_cache_path, default_medal_home, default_session_dir};
use crate::cli::{Cli, SandboxModeArg};
use crate::error::CliError;
use crate::memory::{MemoryFile, compose_system_prompt, discover_memory_files};
pub use crate::prompt::DEFAULT_SYSTEM_PROMPT;
use crate::prompt::compose_default_base_prompt;
use crate::render::format_policy_mode;
pub use crate::trust::{
    default_trusted_projects_path, is_project_config_trusted, is_project_config_trusted_at,
    project_config_sha256, record_project_config_trust, record_project_config_trust_at,
    revoke_project_config_trust, revoke_project_config_trust_at,
};

fn redact_headers_map(headers: &BTreeMap<String, String>) -> BTreeMap<&str, &str> {
    headers
        .iter()
        .map(|(k, v)| {
            let lower = k.to_ascii_lowercase();
            let sensitive = lower.contains("auth")
                || lower.contains("key")
                || lower.contains("token")
                || lower.contains("secret")
                || lower.contains("cookie")
                || lower.contains("credential")
                || lower.contains("password");
            (
                k.as_str(),
                if sensitive { "<redacted>" } else { v.as_str() },
            )
        })
        .collect()
}

fn redact_proxy_url(raw: &str) -> String {
    match reqwest::Url::parse(raw.trim()) {
        Ok(mut parsed) if !parsed.username().is_empty() || parsed.password().is_some() => {
            let _ = parsed.set_username("<redacted>");
            let _ = parsed.set_password(None);
            parsed.to_string()
        }
        Ok(parsed) => parsed.to_string(),
        Err(_) => "<invalid-url>".to_owned(),
    }
}

/// 全局（`~/.medal/config.toml`）与工作区级（`<workspace>/.medal.toml`）共享的 TOML 配置文件结构。
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FileConfig {
    /// 默认提供商标识（例如 `"anthropic"`、`"openai"`、`"deepseek"`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// 默认模型 ID（例如 `"claude-sonnet-5-6"`、`"gpt-6.3-astra"`、`"deepseek-flash"`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 覆盖上游 API Base URL。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// 自定义读取 API Key 的环境变量名。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// 默认策略模式（支持 `"standard"` / `"plan"` / `"auto-edit"` / `"bypass-approvals"` / `"dangerously-bypass-all"`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy_mode: Option<String>,
    /// 默认推理思考深度（`"low"` / `"medium"` / `"high"` / `"xhigh"` / `"max"` / `"off"`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Prompt Cache 保留时长（`"standard"` 或 `"extended"`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_ttl: Option<CacheTtl>,
    /// 是否默认启用 OS 进程沙箱。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<bool>,
    /// OS 进程沙箱细粒度安全与开发体验偏好（`[sandbox_policy]`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox_policy: Option<SandboxPolicyConfig>,
    /// 覆盖会话日志目录。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_dir: Option<PathBuf>,
    /// 覆盖系统提示词。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// 在系统提示词末尾追加附加指令文本。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub append_system_prompt: Option<String>,
    /// 是否自动发现 `MEDAL.md` / `AGENTS.md` / `CLAUDE.md`（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load_project_memory: Option<bool>,
    /// 单步最大生成 Token 数。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// 单轮 Turn 最大推理-工具循环步数（`0` 或省略表示无步数上限）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_turn_steps: Option<usize>,
    /// 子代理默认最大推理步数（`0` 或省略表示无步数上限）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_subagent_steps: Option<usize>,
    /// 单轮 Turn 最大墙钟持续时间（秒；`0` 或省略表示不限）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_turn_duration_secs: Option<u64>,
    /// 子代理默认墙钟超时时间（秒；默认 `600`，`0` 表示不限）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent_timeout_secs: Option<u64>,
    /// 模型瞬时/限流/断流错误最大重试次数（默认 `5`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_provider_retries: Option<u32>,
    /// `StopReason::MaxTokens` 自动续写最大次数（默认 `3`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_token_continuations: Option<usize>,
    /// 回合结束前未完成 `todo_write` 收口提醒最大次数（默认 `2`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_todo_closure_nudges: Option<usize>,
    /// 滑窗内相同失败工具调用告警阈值（默认 `3`，`0` 表示禁用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doom_loop_warn_threshold: Option<usize>,
    /// 滑窗内相同失败工具调用硬熔断阈值（默认 `5`，`0` 表示禁用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doom_loop_break_threshold: Option<usize>,
    /// 连续全失败工具步熔断阈值（默认 `8`，`0` 表示禁用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_consecutive_error_steps: Option<usize>,
    /// 达到步数或墙钟上限后是否自动执行总结步（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub synthesize_on_max_steps: Option<bool>,
    /// 是否强制要求编辑/覆写已有文件前先执行 `read_file`（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub strict_read_before_edit: Option<bool>,
    /// 会话恢复偏好配置（`[resume]`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume: Option<ResumeFileConfig>,
    /// 附加的声明式权限策略规则（全局规则在先，项目规则追加在后）。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub policy_rules: Vec<PolicyRule>,
    /// 额外透传的 HTTP 请求头（适用于企业网关鉴权/租户路由）。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_headers: BTreeMap<String, String>,
    /// 可选 API 版本覆盖（如 Anthropic `anthropic-version`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_version: Option<String>,
    /// 可选企业私有根 CA 证书 PEM 文件路径。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_cert_path: Option<PathBuf>,
    /// 可选显式 HTTP/HTTPS/SOCKS 代理地址。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    /// 可选 HTTP TCP/TLS 建连超时（秒）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_timeout_secs: Option<u64>,
    /// 可选 SSE 流式空闲读超时（秒）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    /// 可选单次 HTTP 请求总超时（秒）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_timeout_secs: Option<u64>,
    /// 交互式 TUI 界面、主题、全屏模式与底部状态栏设置（`[tui]` / `[tui.status_bar]` / `[tui.theme]`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tui: Option<TuiFileConfig>,
    /// 自定义模型覆盖映射（键为模型 ID，例如 `[models."my-local-qwen"]`）。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, CustomModelConfig>,
    /// 解析该 TOML 文件时发现的未知配置键告警（不参与序列化）。
    #[serde(skip)]
    pub unknown_key_warnings: Vec<String>,
}

impl fmt::Debug for FileConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers = redact_headers_map(&self.extra_headers);
        let redacted_proxy = self.proxy_url.as_deref().map(redact_proxy_url);
        f.debug_struct("FileConfig")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("api_key_env", &self.api_key_env)
            .field("policy_mode", &self.policy_mode)
            .field("effort", &self.effort)
            .field("cache_ttl", &self.cache_ttl)
            .field("sandbox", &self.sandbox)
            .field("sandbox_policy", &self.sandbox_policy)
            .field("session_dir", &self.session_dir)
            .field("system_prompt", &self.system_prompt)
            .field("append_system_prompt", &self.append_system_prompt)
            .field("load_project_memory", &self.load_project_memory)
            .field("max_tokens", &self.max_tokens)
            .field("max_turn_steps", &self.max_turn_steps)
            .field("max_subagent_steps", &self.max_subagent_steps)
            .field("max_turn_duration_secs", &self.max_turn_duration_secs)
            .field("subagent_timeout_secs", &self.subagent_timeout_secs)
            .field("max_provider_retries", &self.max_provider_retries)
            .field("max_token_continuations", &self.max_token_continuations)
            .field("max_todo_closure_nudges", &self.max_todo_closure_nudges)
            .field("doom_loop_warn_threshold", &self.doom_loop_warn_threshold)
            .field("doom_loop_break_threshold", &self.doom_loop_break_threshold)
            .field(
                "max_consecutive_error_steps",
                &self.max_consecutive_error_steps,
            )
            .field("synthesize_on_max_steps", &self.synthesize_on_max_steps)
            .field("strict_read_before_edit", &self.strict_read_before_edit)
            .field("resume", &self.resume)
            .field("policy_rules", &self.policy_rules)
            .field("extra_headers", &redacted_headers)
            .field("api_version", &self.api_version)
            .field("ca_cert_path", &self.ca_cert_path)
            .field("proxy_url", &redacted_proxy)
            .field("connect_timeout_secs", &self.connect_timeout_secs)
            .field("idle_timeout_secs", &self.idle_timeout_secs)
            .field("request_timeout_secs", &self.request_timeout_secs)
            .field("tui", &self.tui)
            .field("models", &self.models)
            .field("unknown_key_warnings", &self.unknown_key_warnings)
            .finish()
    }
}

/// TOML `[sandbox_policy]` 配置节（控制 Git 写入、Loopback、开发缓存与环境变量脱敏）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct SandboxPolicyConfig {
    /// 是否允许写入 `.git` 目录（默认 `false`；即使为 `true` 仍硬保护 `.git/hooks` 与 `.git/config`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_git_write: Option<bool>,
    /// 阻断外网时是否放行本地回环 `127.0.0.1` / `::1`（macOS Seatbelt 生效，默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_loopback: Option<bool>,
    /// 是否自动开放宿主机已存在的构建缓存目录可写（Cargo/Go/npm/XDG，默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_dev_caches: Option<bool>,
    /// 是否自动清洗子进程继承的常见敏感密钥环境变量（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scrub_secrets: Option<bool>,
    /// 除工作区与系统临时目录外额外允许写入的宿主机目录。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_writable_paths: Vec<PathBuf>,
    /// 显式保留透传给沙箱子进程的环境变量名白名单。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pass_env: Vec<String>,
    /// 额外要求在沙箱子进程中脱敏移除的环境变量名。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub extra_scrub_env: Vec<String>,
    /// 受控网络白名单域名（例如 `["crates.io", "registry.npmjs.org", "pypi.org"]`），通过本地 CONNECT 代理过滤且阻断内网/元数据 IP。
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allowed_domains: Vec<String>,
}

/// 合并四级来源并受 `--sandbox read-only` 约束后的生效沙箱加固偏好。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct SandboxPreferences {
    /// 是否允许写入 `.git`（仍强制保护 `.git/hooks` 与 `.git/config`）。
    pub allow_git_write: bool,
    /// 阻断外网时是否允许访问本机回环（macOS Seatbelt 生效）。
    pub allow_loopback: bool,
    /// 是否将宿主机已存在的常见构建缓存目录加入可写白名单。
    pub include_dev_caches: bool,
    /// 是否自动脱敏常见敏感密钥环境变量。
    pub scrub_secrets: bool,
    /// 额外开放可写的宿主机目录。
    pub extra_writable_paths: Vec<PathBuf>,
    /// 允许透传给子进程的环境变量白名单。
    pub pass_env: Vec<String>,
    /// 额外要求脱敏移除的环境变量名。
    pub extra_scrub_env: Vec<String>,
    /// 受控网络域名白名单（配合本地过滤代理使用）。
    pub allowed_domains: Vec<String>,
}

impl Default for SandboxPreferences {
    fn default() -> Self {
        Self {
            allow_git_write: false,
            allow_loopback: true,
            include_dev_caches: true,
            scrub_secrets: true,
            extra_writable_paths: Vec::new(),
            pass_env: Vec::new(),
            extra_scrub_env: Vec::new(),
            allowed_domains: Vec::new(),
        }
    }
}

impl SandboxPreferences {
    /// 按 `CLI read-only > 已信任项目 .medal.toml > 全局 config.toml > 默认值` 合并 `[sandbox_policy]`。
    pub(crate) fn merge(
        read_only: bool,
        proj: Option<&SandboxPolicyConfig>,
        glob: Option<&SandboxPolicyConfig>,
    ) -> Self {
        let def = Self::default();
        let mut extra_writable_paths = Vec::new();
        if !read_only {
            for p in glob
                .into_iter()
                .flat_map(|g| g.extra_writable_paths.iter())
                .chain(proj.into_iter().flat_map(|p| p.extra_writable_paths.iter()))
            {
                if !extra_writable_paths.contains(p) {
                    extra_writable_paths.push(p.clone());
                }
            }
        }
        let mut pass_env = Vec::new();
        for name in glob
            .into_iter()
            .flat_map(|g| g.pass_env.iter())
            .chain(proj.into_iter().flat_map(|p| p.pass_env.iter()))
        {
            if !pass_env.contains(name) {
                pass_env.push(name.clone());
            }
        }
        let mut extra_scrub_env = Vec::new();
        for name in glob
            .into_iter()
            .flat_map(|g| g.extra_scrub_env.iter())
            .chain(proj.into_iter().flat_map(|p| p.extra_scrub_env.iter()))
        {
            if !extra_scrub_env.contains(name) {
                extra_scrub_env.push(name.clone());
            }
        }
        let mut allowed_domains = Vec::new();
        for domain in glob
            .into_iter()
            .flat_map(|g| g.allowed_domains.iter())
            .chain(proj.into_iter().flat_map(|p| p.allowed_domains.iter()))
        {
            if !allowed_domains.contains(domain) {
                allowed_domains.push(domain.clone());
            }
        }

        Self {
            allow_git_write: !read_only
                && proj
                    .and_then(|s| s.allow_git_write)
                    .or_else(|| glob.and_then(|s| s.allow_git_write))
                    .unwrap_or(def.allow_git_write),
            allow_loopback: proj
                .and_then(|s| s.allow_loopback)
                .or_else(|| glob.and_then(|s| s.allow_loopback))
                .unwrap_or(def.allow_loopback),
            include_dev_caches: !read_only
                && proj
                    .and_then(|s| s.include_dev_caches)
                    .or_else(|| glob.and_then(|s| s.include_dev_caches))
                    .unwrap_or(def.include_dev_caches),
            scrub_secrets: proj
                .and_then(|s| s.scrub_secrets)
                .or_else(|| glob.and_then(|s| s.scrub_secrets))
                .unwrap_or(def.scrub_secrets),
            extra_writable_paths,
            pass_env,
            extra_scrub_env,
            allowed_domains,
        }
    }
}

const fn default_true() -> bool {
    true
}

/// TOML `[resume]` 配置文件节（区分未配置与显式配置以便 `project > global > default` 合并）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResumeFileConfig {
    /// 恢复会话时是否还原会话持久化的模型与 Provider（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_model: Option<bool>,
    /// 恢复会话时是否还原会话持久化的推理/思考档位（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_effort: Option<bool>,
    /// 恢复会话时是否还原会话持久化的策略模式（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_mode: Option<bool>,
    /// 恢复会话时是否自动还原 `BypassApprovals` / `DangerouslyBypassAll` 模式（默认 `true`；设为 `false` 则降级为 `Standard` 并告警）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_bypass_modes: Option<bool>,
}

/// 合并四级来源后的生效会话恢复偏好配置（全部默认 `true`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResumeConfig {
    /// 恢复会话时是否还原模型与 Provider（默认 `true`）。
    #[serde(default = "default_true")]
    pub restore_model: bool,
    /// 恢复会话时是否还原推理/思考档位（默认 `true`）。
    #[serde(default = "default_true")]
    pub restore_effort: bool,
    /// 恢复会话时是否还原策略模式（默认 `true`）。
    #[serde(default = "default_true")]
    pub restore_mode: bool,
    /// 恢复会话时是否允许自动还原高危 Bypass 模式（默认 `true`）。
    #[serde(default = "default_true")]
    pub restore_bypass_modes: bool,
}

impl Default for ResumeConfig {
    fn default() -> Self {
        Self {
            restore_model: true,
            restore_effort: true,
            restore_mode: true,
            restore_bypass_modes: true,
        }
    }
}

impl ResumeConfig {
    /// 按 `项目 .medal.toml > 全局 config.toml > 默认 true` 合并 `[resume]` 配置。
    pub(crate) fn merge(proj: Option<&ResumeFileConfig>, glob: Option<&ResumeFileConfig>) -> Self {
        let def = Self::default();
        Self {
            restore_model: proj
                .and_then(|r| r.restore_model)
                .or_else(|| glob.and_then(|r| r.restore_model))
                .unwrap_or(def.restore_model),
            restore_effort: proj
                .and_then(|r| r.restore_effort)
                .or_else(|| glob.and_then(|r| r.restore_effort))
                .unwrap_or(def.restore_effort),
            restore_mode: proj
                .and_then(|r| r.restore_mode)
                .or_else(|| glob.and_then(|r| r.restore_mode))
                .unwrap_or(def.restore_mode),
            restore_bypass_modes: proj
                .and_then(|r| r.restore_bypass_modes)
                .or_else(|| glob.and_then(|r| r.restore_bypass_modes))
                .unwrap_or(def.restore_bypass_modes),
        }
    }
}

/// TOML `[tui]` 配置节（全屏启动、鼠标滚轮滚动、代码块行号、实时思考展开、配色主题、工具展开与底部状态栏）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TuiFileConfig {
    /// 是否默认以 `/fullscreen` 交互式全屏工作区启动 TUI。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fullscreen: Option<bool>,
    /// 全屏模式下是否启用鼠标滚轮滚动（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mouse_scroll: Option<bool>,
    /// 是否在 Markdown 代码围栏左侧显示行号（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown_line_numbers: Option<bool>,
    /// 是否默认展开实时思考过程预览（默认 `false`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_live_thinking: Option<bool>,
    /// 自定义底部状态栏布局与图形图表配置（`[tui.status_bar]`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status_bar: Option<medal_tui::StatusBarConfig>,
    /// 自定义终端语义配色主题配置（`[tui.theme]`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<medal_tui::ThemeConfig>,
    /// 渐进式工具命令/输出展开行数配置（`[tui.expand]`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expand: Option<medal_tui::ExpandConfig>,
}

/// 合并四级来源后的生效 TUI 界面、主题、工具展开与状态栏偏好设置。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct TuiPreferences {
    /// 是否默认进入 `/fullscreen` 交互式全屏工作区。
    pub fullscreen: bool,
    /// 全屏模式下是否启用鼠标滚轮滚动。
    pub mouse_scroll: bool,
    /// 是否在代码块左侧显示行号。
    pub markdown_line_numbers: bool,
    /// 是否默认展开实时思考预览。
    pub show_live_thinking: bool,
    /// 当前生效的底部状态栏配置。
    pub status_bar: medal_tui::StatusBarConfig,
    /// 当前生效的终端配色主题配置。
    pub theme: medal_tui::ThemeConfig,
    /// 当前生效的工具命令/输出渐进式展开配置。
    pub expand: medal_tui::ExpandConfig,
}

impl Default for TuiPreferences {
    fn default() -> Self {
        Self {
            fullscreen: false,
            mouse_scroll: true,
            markdown_line_numbers: true,
            show_live_thinking: false,
            status_bar: medal_tui::StatusBarConfig::default(),
            theme: medal_tui::ThemeConfig::default(),
            expand: medal_tui::ExpandConfig::default(),
        }
    }
}

impl TuiPreferences {
    /// 按 `CLI > 项目 .medal.toml > 全局 config.toml > 默认值` 合并 `[tui]` 偏好。
    pub(crate) fn merge(
        cli_fullscreen: bool,
        proj: Option<&TuiFileConfig>,
        glob: Option<&TuiFileConfig>,
    ) -> Self {
        let def = Self::default();
        Self {
            fullscreen: cli_fullscreen
                || proj
                    .and_then(|t| t.fullscreen)
                    .or_else(|| glob.and_then(|t| t.fullscreen))
                    .unwrap_or(def.fullscreen),
            mouse_scroll: proj
                .and_then(|t| t.mouse_scroll)
                .or_else(|| glob.and_then(|t| t.mouse_scroll))
                .unwrap_or(def.mouse_scroll),
            markdown_line_numbers: proj
                .and_then(|t| t.markdown_line_numbers)
                .or_else(|| glob.and_then(|t| t.markdown_line_numbers))
                .unwrap_or(def.markdown_line_numbers),
            show_live_thinking: proj
                .and_then(|t| t.show_live_thinking)
                .or_else(|| glob.and_then(|t| t.show_live_thinking))
                .unwrap_or(def.show_live_thinking),
            status_bar: proj
                .and_then(|t| t.status_bar.clone())
                .or_else(|| glob.and_then(|t| t.status_bar.clone()))
                .unwrap_or(def.status_bar),
            theme: proj
                .and_then(|t| t.theme.clone())
                .or_else(|| glob.and_then(|t| t.theme.clone()))
                .unwrap_or(def.theme),
            expand: proj
                .and_then(|t| t.expand.clone())
                .or_else(|| glob.and_then(|t| t.expand.clone()))
                .unwrap_or(def.expand),
        }
    }
}

/// 用户在 TOML 中声明或覆写的自定义模型能力、线协议与企业网络参数。
#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomModelConfig {
    /// 可选提供商标识覆盖。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// 线协议选择（`anthropic_messages` / `open_ai_responses` / `open_ai_chat`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol: Option<WireProtocol>,
    /// 可选专属 API Base URL。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// 可选读取密钥的环境变量名。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    /// 自定义上下文窗口上限。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    /// 自定义单步输出上限。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    /// 是否启用思考能力。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_thinking: Option<bool>,
    /// 是否允许传递 `temperature`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_temperature: Option<bool>,
    /// 是否在多轮工具历史中回传 `reasoning_content`（适配 DeepSeek 兼容模型）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preserve_reasoning_content: Option<bool>,
    /// 可选主动上下文压缩 Token 上限。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_compaction_trigger_tokens: Option<u64>,
    /// 该模型专属的额外 HTTP 请求头（叠加在全局/项目 `extra_headers` 之上）。
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_headers: BTreeMap<String, String>,
    /// 可选模型专属 API 版本覆盖。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_version: Option<String>,
    /// 可选模型专属企业根 CA 证书 PEM 文件路径。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_cert_path: Option<PathBuf>,
    /// 可选模型专属代理 URL。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    /// 可选模型专属建连超时（秒）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_timeout_secs: Option<u64>,
    /// 可选模型专属流式空闲读超时（秒）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    /// 可选模型专属总请求超时（秒）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_timeout_secs: Option<u64>,
}

impl fmt::Debug for CustomModelConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers = redact_headers_map(&self.extra_headers);
        let redacted_proxy = self.proxy_url.as_deref().map(redact_proxy_url);
        f.debug_struct("CustomModelConfig")
            .field("provider", &self.provider)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("api_key_env", &self.api_key_env)
            .field("context_window", &self.context_window)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("supports_thinking", &self.supports_thinking)
            .field("supports_temperature", &self.supports_temperature)
            .field(
                "preserve_reasoning_content",
                &self.preserve_reasoning_content,
            )
            .field(
                "max_compaction_trigger_tokens",
                &self.max_compaction_trigger_tokens,
            )
            .field("extra_headers", &redacted_headers)
            .field("api_version", &self.api_version)
            .field("ca_cert_path", &self.ca_cert_path)
            .field("proxy_url", &redacted_proxy)
            .field("connect_timeout_secs", &self.connect_timeout_secs)
            .field("idle_timeout_secs", &self.idle_timeout_secs)
            .field("request_timeout_secs", &self.request_timeout_secs)
            .finish()
    }
}

impl CustomModelConfig {
    pub(crate) fn matches_provider(&self, selected: Option<&str>) -> bool {
        match (selected, self.provider.as_deref()) {
            (Some(selected), Some(configured)) => selected.eq_ignore_ascii_case(configured.trim()),
            _ => true,
        }
    }
}

/// 当前模型生效凭据的来源说明（用于横幅、`/config` 与 `/doctor` 脱敏展示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiKeySource {
    /// 未找到有效 API Key。
    Missing,
    /// 从 `~/.medal/auth.json` 加载。
    AuthFile {
        /// 提供商标识。
        provider_id: String,
        /// 脱敏后的密钥预览。
        masked: String,
    },
    /// 从环境变量加载。
    EnvVar {
        /// 环境变量名称。
        var_name: String,
        /// 脱敏后的密钥预览。
        masked: String,
    },
    /// 本地或无密钥自定义 OpenAI 兼容网关。
    KeylessLocalGateway,
}

impl ApiKeySource {
    /// 返回适合状态栏与横幅展示的人类可读脱敏描述。
    pub fn summary(&self) -> String {
        match self {
            Self::Missing => "missing".to_owned(),
            Self::AuthFile { masked, .. } => format!("auth.json ({masked})"),
            Self::EnvVar { var_name, masked } => format!("env:{var_name} ({masked})"),
            Self::KeylessLocalGateway => "keyless gateway".to_owned(),
        }
    }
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

/// 经四级优先级合并后的最终运行时确定性配置（手动实现 `Debug` 严格脱敏密钥、敏感头与代理凭据）。
#[derive(Clone)]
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
    /// 是否通过 CLI 显式传入了 `--trust-project-config`（区分持久化 SHA-256 信任，用于热重载防绕过）。
    pub explicit_cli_trust_project_config: bool,
    /// 是否仅在内存中运行本次会话（不落盘到 JSONL）。
    pub ephemeral: bool,
    /// 是否启用项目记忆发现。
    pub load_project_memory: bool,
    /// 已加载的项目与用户记忆文件清单。
    pub memory_files: Vec<MemoryFile>,
    /// 拼接记忆文件之前的基础系统提示词（便于 `/memory reload` 重装）。
    pub base_system_prompt: String,
    /// 当前是否使用内置默认系统提示词（未显式覆盖 `--system-prompt` 或配置文件 `system_prompt`）。
    pub using_default_system_prompt: bool,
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
    /// 命令行显式指定的 `--provider`（用于限定 `--base-url` 的作用域）。
    pub cli_provider: Option<String>,
    /// 是否强制整个进程的代理只读。
    pub read_only: bool,
    /// 热重载必须继续遵守本次启动的 CLI 安全选项。
    pub(crate) security: SecurityOverrides,
    /// 最终覆盖或继承的 API Base URL。
    pub base_url: Option<String>,
    /// 从 `auth.json` 或环境变量加载的 API Key（推理执行前校验；只读子命令可为空）。
    pub api_key: Option<String>,
    /// 生效 API Key 的来源说明（用于脱敏展示与诊断）。
    pub api_key_source: ApiKeySource,
    /// 额外透传的 HTTP 请求头。
    pub extra_headers: BTreeMap<String, String>,
    /// 可选 API 版本覆盖（如 Anthropic `anthropic-version`）。
    pub api_version: Option<String>,
    /// 可选企业私有根 CA 证书 PEM 文件路径。
    pub ca_cert_path: Option<PathBuf>,
    /// 可选显式代理 URL。
    pub proxy_url: Option<String>,
    /// 可选 HTTP 建连超时（秒）。
    pub connect_timeout_secs: Option<u64>,
    /// 可选 SSE 流式空闲读超时（秒）。
    pub idle_timeout_secs: Option<u64>,
    /// 可选单次 HTTP 请求总超时（秒）。
    pub request_timeout_secs: Option<u64>,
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
    /// 单轮 Turn 最大步数上限（`None` 表示无步数上限）。
    pub max_turn_steps: Option<usize>,
    /// 子代理默认最大推理步数上限（`None` 表示无步数上限）。
    pub max_subagent_steps: Option<usize>,
    /// 单轮 Turn 最大墙钟持续时间（秒；`None` 表示无限制）。
    pub max_turn_duration_secs: Option<u64>,
    /// 子代理默认墙钟超时时间（秒；默认 `Some(600)`，`None` 表示不限）。
    pub subagent_timeout_secs: Option<u64>,
    /// 模型瞬时/限流/断流错误最大重试次数（默认 `5`）。
    pub max_provider_retries: u32,
    /// `StopReason::MaxTokens` 自动续写最大次数（默认 `3`）。
    pub max_token_continuations: usize,
    /// 回合结束前未完成 `todo_write` 收口提醒最大次数（默认 `2`）。
    pub max_todo_closure_nudges: usize,
    /// 滑窗内相同失败工具调用告警阈值（默认 `3`，`0` 表示禁用）。
    pub doom_loop_warn_threshold: usize,
    /// 滑窗内相同失败工具调用硬熔断阈值（默认 `5`，`0` 表示禁用）。
    pub doom_loop_break_threshold: usize,
    /// 连续全失败工具步熔断阈值（默认 `8`，`0` 表示禁用）。
    pub max_consecutive_error_steps: usize,
    /// 达到步数或墙钟上限后是否自动执行总结步（默认 `true`）。
    pub synthesize_on_max_steps: bool,
    /// 是否强制要求编辑/覆写已有文件前先执行 `read_file`（默认 `true`）。
    pub strict_read_before_edit: bool,
    /// 合并后的 `[resume]` 会话恢复偏好设置。
    pub resume: ResumeConfig,
    /// 本次启动是否通过 CLI 显式指定了 `--model`（不含 `MEDAL_MODEL` 环境变量）。
    pub explicit_cli_model: bool,
    /// 本次启动是否通过 CLI 显式指定了 `--provider`（不含 `MEDAL_PROVIDER` 环境变量）。
    pub explicit_cli_provider: bool,
    /// 本次启动是否通过 CLI 显式指定了 `--effort`。
    pub explicit_cli_effort: bool,
    /// 本次启动是否通过 CLI 显式指定了 `--mode` / `--permission-mode` / `--full-auto` / `--yolo` / `--sandbox read-only`。
    pub explicit_cli_mode: bool,
    /// 是否启用 OS 级沙箱。
    pub sandbox_enabled: bool,
    /// 合并后的 OS 沙箱细粒度加固与实用化偏好设置。
    pub sandbox_prefs: SandboxPreferences,
    /// 是否输出 ANSI 彩色样式。
    pub use_color: bool,
    /// 合并后的 TUI 全屏、滚动、行号、主题、展开与状态栏偏好设置。
    pub tui: TuiPreferences,
    /// 生效的 `[tui.theme]` 配色主题配置（与 `tui.theme` 同步）。
    pub tui_theme: medal_tui::ThemeConfig,
    /// 生效的 `[tui.expand]` 工具渐进展开配置（与 `tui.expand` 同步）。
    pub tui_expand: medal_tui::ExpandConfig,
    /// 是否默认展开实时思考预览（与 `tui.show_live_thinking` 同步）。
    pub show_live_thinking: bool,
    /// 解析全局/项目 `config.toml` 时捕获的未知字段或拼写告警列表。
    pub config_warnings: Vec<String>,
}

impl ResolvedConfig {
    /// 将合并后的企业网络与超时配置转换为 [`HttpClientConfig`]，供主 Provider 与子代理连接池共用。
    pub fn http_client_config(&self) -> HttpClientConfig {
        let mut cfg = HttpClientConfig::new();
        if let Some(secs) = self.connect_timeout_secs {
            cfg = cfg.with_connect_timeout(Duration::from_secs(secs.max(1)));
        }
        if let Some(secs) = self.idle_timeout_secs {
            cfg = cfg.with_idle_timeout(Duration::from_secs(secs.max(1)));
        }
        if let Some(secs) = self.request_timeout_secs {
            cfg = cfg.with_request_timeout(Some(Duration::from_secs(secs.max(1))));
        }
        if !self.extra_headers.is_empty() {
            cfg = cfg.with_extra_headers(self.extra_headers.clone());
        }
        if let Some(ref version) = self.api_version {
            cfg = cfg.with_api_version(version.clone());
        }
        if let Some(ref ca) = self.ca_cert_path {
            cfg = cfg.with_ca_cert_path(ca.clone());
        }
        if let Some(ref proxy) = self.proxy_url {
            cfg = cfg.with_proxy_url(proxy.clone());
        }
        cfg
    }
}

impl fmt::Debug for ResolvedConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_key = self.api_key.as_ref().map(|_| "<redacted>");
        let redacted_headers = redact_headers_map(&self.extra_headers);
        let redacted_proxy = self.proxy_url.as_deref().map(redact_proxy_url);
        f.debug_struct("ResolvedConfig")
            .field("workspace_root", &self.workspace_root)
            .field("medal_home", &self.medal_home)
            .field("session_dir", &self.session_dir)
            .field("cache_path", &self.cache_path)
            .field("explicit_config_path", &self.explicit_config_path)
            .field("trust_project_config", &self.trust_project_config)
            .field(
                "explicit_cli_trust_project_config",
                &self.explicit_cli_trust_project_config,
            )
            .field("ephemeral", &self.ephemeral)
            .field("load_project_memory", &self.load_project_memory)
            .field("memory_files", &self.memory_files)
            .field(
                "using_default_system_prompt",
                &self.using_default_system_prompt,
            )
            .field("resume_prompt", &self.resume_prompt)
            .field("model_id", &self.model_id)
            .field("catalog_entry", &self.catalog_entry)
            .field("cli_base_url", &self.cli_base_url)
            .field("read_only", &self.read_only)
            .field("base_url", &self.base_url)
            .field("api_key", &redacted_key)
            .field("api_key_source", &self.api_key_source)
            .field("extra_headers", &redacted_headers)
            .field("api_version", &self.api_version)
            .field("ca_cert_path", &self.ca_cert_path)
            .field("proxy_url", &redacted_proxy)
            .field("connect_timeout_secs", &self.connect_timeout_secs)
            .field("idle_timeout_secs", &self.idle_timeout_secs)
            .field("request_timeout_secs", &self.request_timeout_secs)
            .field("budget", &self.budget)
            .field("thinking", &self.thinking)
            .field("cache_ttl", &self.cache_ttl)
            .field("policy_mode", &self.policy_mode)
            .field("policy_rules", &self.policy_rules)
            .field("max_tokens", &self.max_tokens)
            .field("max_turn_steps", &self.max_turn_steps)
            .field("max_subagent_steps", &self.max_subagent_steps)
            .field("max_turn_duration_secs", &self.max_turn_duration_secs)
            .field("subagent_timeout_secs", &self.subagent_timeout_secs)
            .field("max_provider_retries", &self.max_provider_retries)
            .field("max_token_continuations", &self.max_token_continuations)
            .field("max_todo_closure_nudges", &self.max_todo_closure_nudges)
            .field("doom_loop_warn_threshold", &self.doom_loop_warn_threshold)
            .field("doom_loop_break_threshold", &self.doom_loop_break_threshold)
            .field(
                "max_consecutive_error_steps",
                &self.max_consecutive_error_steps,
            )
            .field("synthesize_on_max_steps", &self.synthesize_on_max_steps)
            .field("strict_read_before_edit", &self.strict_read_before_edit)
            .field("resume", &self.resume)
            .field("explicit_cli_model", &self.explicit_cli_model)
            .field("explicit_cli_provider", &self.explicit_cli_provider)
            .field("explicit_cli_effort", &self.explicit_cli_effort)
            .field("explicit_cli_mode", &self.explicit_cli_mode)
            .field("sandbox_enabled", &self.sandbox_enabled)
            .field("sandbox_prefs", &self.sandbox_prefs)
            .field("use_color", &self.use_color)
            .field("tui", &self.tui)
            .field("tui_theme", &self.tui_theme)
            .field("tui_expand", &self.tui_expand)
            .field("show_live_thinking", &self.show_live_thinking)
            .field("config_warnings", &self.config_warnings)
            .finish_non_exhaustive()
    }
}

const KNOWN_TOP_LEVEL_KEYS: &[&str] = &[
    "provider",
    "model",
    "base_url",
    "api_key_env",
    "policy_mode",
    "effort",
    "cache_ttl",
    "sandbox",
    "sandbox_policy",
    "session_dir",
    "system_prompt",
    "append_system_prompt",
    "load_project_memory",
    "max_tokens",
    "max_turn_steps",
    "max_subagent_steps",
    "max_turn_duration_secs",
    "subagent_timeout_secs",
    "max_provider_retries",
    "max_token_continuations",
    "max_todo_closure_nudges",
    "doom_loop_warn_threshold",
    "doom_loop_break_threshold",
    "max_consecutive_error_steps",
    "synthesize_on_max_steps",
    "strict_read_before_edit",
    "resume",
    "policy_rules",
    "extra_headers",
    "api_version",
    "ca_cert_path",
    "proxy_url",
    "connect_timeout_secs",
    "idle_timeout_secs",
    "request_timeout_secs",
    "tui",
    "models",
];

const KNOWN_RESUME_KEYS: &[&str] = &[
    "restore_model",
    "restore_effort",
    "restore_mode",
    "restore_bypass_modes",
];

const KNOWN_SANDBOX_POLICY_KEYS: &[&str] = &[
    "allow_git_write",
    "allow_loopback",
    "include_dev_caches",
    "scrub_secrets",
    "extra_writable_paths",
    "pass_env",
    "extra_scrub_env",
    "allowed_domains",
];

const KNOWN_TUI_KEYS: &[&str] = &[
    "fullscreen",
    "mouse_scroll",
    "markdown_line_numbers",
    "show_live_thinking",
    "status_bar",
    "theme",
    "expand",
];

const KNOWN_TUI_EXPAND_KEYS: &[&str] = &[
    "peek_command_lines",
    "peek_output_lines",
    "peek_output_step",
    "peek_output_max_lines",
];

const KNOWN_TUI_STATUS_BAR_KEYS: &[&str] = &[
    "enabled",
    "layout",
    "left",
    "right",
    "second_left",
    "second_right",
    "context_style",
    "context_bar_width",
    "context_show_tokens",
    "effort_style",
    "tokens_style",
];

const KNOWN_TUI_THEME_KEYS: &[&str] = &[
    "preset", "accent", "brand", "success", "warn", "error", "dim",
];

const KNOWN_CUSTOM_MODEL_KEYS: &[&str] = &[
    "provider",
    "protocol",
    "base_url",
    "api_key_env",
    "context_window",
    "max_output_tokens",
    "supports_thinking",
    "supports_temperature",
    "preserve_reasoning_content",
    "max_compaction_trigger_tokens",
    "extra_headers",
    "api_version",
    "ca_cert_path",
    "proxy_url",
    "connect_timeout_secs",
    "idle_timeout_secs",
    "request_timeout_secs",
];

const KNOWN_POLICY_RULE_KEYS: &[&str] = &[
    "id",
    "tool_pattern",
    "capability",
    "action",
    "hard_deny",
    "reason",
];

fn typo_hint(full_key: &str) -> Option<&'static str> {
    match full_key {
        "max_turns" => Some("max_turn_steps"),
        "mode" | "permission_mode" => Some("policy_mode"),
        "thinking" | "reasoning_effort" => Some("effort"),
        "headers" => Some("extra_headers"),
        "proxy" => Some("proxy_url"),
        "ca_cert" => Some("ca_cert_path"),
        "tui.thinking" | "tui.live_thinking" => Some("tui.show_live_thinking"),
        _ => None,
    }
}

fn check_table_keys(
    table: &toml::map::Map<String, toml::Value>,
    section_prefix: &str,
    known: &[&str],
    source_label: &str,
    warnings: &mut Vec<String>,
) {
    for key in table.keys() {
        if !known.contains(&key.as_str()) {
            let full = if section_prefix.is_empty() {
                key.clone()
            } else {
                format!("{section_prefix}.{key}")
            };
            let hint = typo_hint(&full)
                .map(|s| format!(" (did you mean '{s}'?)"))
                .unwrap_or_default();
            warnings.push(format!(
                "unknown config key '{full}' in {source_label}{hint}"
            ));
        }
    }
}

/// 检查 TOML 配置文本中的未知顶层及嵌套节键名，帮助捕获 `max_turns` 等拼写错误。
pub fn detect_unknown_config_keys(raw: &str, source_label: &str) -> Vec<String> {
    let Ok(toml::Value::Table(root)) = raw.parse::<toml::Value>() else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    check_table_keys(&root, "", KNOWN_TOP_LEVEL_KEYS, source_label, &mut warnings);

    if let Some(toml::Value::Table(sbx)) = root.get("sandbox_policy") {
        check_table_keys(
            sbx,
            "sandbox_policy",
            KNOWN_SANDBOX_POLICY_KEYS,
            source_label,
            &mut warnings,
        );
    }

    if let Some(toml::Value::Table(resume)) = root.get("resume") {
        check_table_keys(
            resume,
            "resume",
            KNOWN_RESUME_KEYS,
            source_label,
            &mut warnings,
        );
    }

    if let Some(toml::Value::Table(tui)) = root.get("tui") {
        check_table_keys(tui, "tui", KNOWN_TUI_KEYS, source_label, &mut warnings);
        if let Some(toml::Value::Table(sb)) = tui.get("status_bar") {
            check_table_keys(
                sb,
                "tui.status_bar",
                KNOWN_TUI_STATUS_BAR_KEYS,
                source_label,
                &mut warnings,
            );
        }
        if let Some(toml::Value::Table(theme)) = tui.get("theme") {
            check_table_keys(
                theme,
                "tui.theme",
                KNOWN_TUI_THEME_KEYS,
                source_label,
                &mut warnings,
            );
        }
        if let Some(toml::Value::Table(expand)) = tui.get("expand") {
            check_table_keys(
                expand,
                "tui.expand",
                KNOWN_TUI_EXPAND_KEYS,
                source_label,
                &mut warnings,
            );
        }
    }

    if let Some(toml::Value::Table(models)) = root.get("models") {
        for (model_id, val) in models {
            if let toml::Value::Table(model_tbl) = val {
                check_table_keys(
                    model_tbl,
                    &format!("models.{model_id}"),
                    KNOWN_CUSTOM_MODEL_KEYS,
                    source_label,
                    &mut warnings,
                );
            }
        }
    }

    if let Some(toml::Value::Array(rules)) = root.get("policy_rules") {
        for (idx, item) in rules.iter().enumerate() {
            if let toml::Value::Table(rule_tbl) = item {
                check_table_keys(
                    rule_tbl,
                    &format!("policy_rules[{idx}]"),
                    KNOWN_POLICY_RULE_KEYS,
                    source_label,
                    &mut warnings,
                );
            }
        }
    }

    warnings
}

fn parse_toml_str(path: &Path, raw: &str) -> Result<FileConfig, CliError> {
    let mut parsed: FileConfig = toml::from_str(raw)
        .map_err(|err| CliError::Parse(format!("failed to parse '{}': {err}", path.display())))?;
    let warnings = detect_unknown_config_keys(raw, &path.display().to_string());
    for warn in &warnings {
        tracing::warn!("{warn}");
    }
    parsed.unknown_key_warnings = warnings;
    Ok(parsed)
}

/// 从磁盘读取并解析 TOML 配置文件；当文件不存在时返回 `Ok(None)`，并检测未知配置键。
pub fn load_toml_file(path: &Path) -> Result<Option<FileConfig>, CliError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(CliError::Io(err)),
    };
    parse_toml_str(path, &raw).map(Some)
}

/// 宽松读取并解析 TOML 配置文件（供交互式 TUI 启动时收集坏配置供 `/doctor` 修复），同时检测未知键。
pub fn load_toml_file_lenient(path: &Path) -> (Option<FileConfig>, Option<String>) {
    let raw = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::NotFound => return (None, None),
        Err(err) => {
            return (
                None,
                Some(format!("failed to read '{}': {err}", path.display())),
            );
        }
    };
    match toml::from_str::<FileConfig>(&raw) {
        Ok(mut parsed) => {
            let warnings = detect_unknown_config_keys(&raw, &path.display().to_string());
            for warn in &warnings {
                tracing::warn!("{warn}");
            }
            parsed.unknown_key_warnings = warnings;
            (Some(parsed), None)
        }
        Err(err) => (
            None,
            Some(format!("failed to parse '{}': {err}", path.display())),
        ),
    }
}

/// 结合持久化 SHA-256 信任存储加载工作区 `.medal.toml`：
/// - `explicit_trust == true`（`--trust-project-config`）时加载 `.medal.toml`，并在 `persist_trust`
///   允许时将摘要写入 `<medal_home>/trusted_projects.json`；
/// - `explicit_trust == false` 时，仅当 `.medal.toml` 内容 SHA-256 与持久化记录一致才信任加载；
///   任何内容变更都会使既有信任立即失效。
pub fn load_project_config_with_trust(
    workspace_root: &Path,
    medal_home: &Path,
    explicit_trust: bool,
    persist_trust: bool,
) -> Result<(Option<FileConfig>, bool), CliError> {
    let proj_path = workspace_root.join(".medal.toml");
    let raw_bytes = match std::fs::read(&proj_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok((None, explicit_trust)),
        Err(err) => return Err(CliError::Io(err)),
    };

    let trust_store_path = medal_home
        .is_absolute()
        .then(|| default_trusted_projects_path(medal_home));

    if explicit_trust {
        let raw_str = std::str::from_utf8(&raw_bytes).map_err(|err| {
            CliError::Parse(format!(
                "failed to read '{}' as UTF-8: {err}",
                proj_path.display()
            ))
        })?;
        let parsed = parse_toml_str(&proj_path, raw_str)?;
        if persist_trust
            && let Some(ref store_path) = trust_store_path
            && let Err(err) = record_project_config_trust_at(store_path, workspace_root, &raw_bytes)
        {
            tracing::warn!(%err, path = %store_path.display(), "failed to persist project config trust");
        }
        return Ok((Some(parsed), true));
    }

    if let Some(ref store_path) = trust_store_path
        && is_project_config_trusted_at(store_path, workspace_root, &raw_bytes)
    {
        let raw_str = std::str::from_utf8(&raw_bytes).map_err(|err| {
            CliError::Parse(format!(
                "failed to read '{}' as UTF-8: {err}",
                proj_path.display()
            ))
        })?;
        let parsed = parse_toml_str(&proj_path, raw_str)?;
        return Ok((Some(parsed), true));
    }

    Ok((None, false))
}

/// 使用 `toml_edit` 无损持久化 `[tui].show_live_thinking`（保留用户注释与其它键）。
pub fn persist_tui_setting_show_live_thinking(
    config_path: &Path,
    enabled: bool,
) -> Result<FileConfig, CliError> {
    let mut cfg = load_toml_file(config_path)?.unwrap_or_default();
    let tui_entry = cfg.tui.get_or_insert_with(TuiFileConfig::default);
    tui_entry.show_live_thinking = Some(enabled);
    edit_config_field(config_path, "tui", Some("show_live_thinking"), &cfg)
}

/// 使用 `toml_edit` 无损持久化 `[tui.theme]`（保留用户注释与其它键）。
pub fn persist_tui_theme(
    config_path: &Path,
    theme: &medal_tui::ThemeConfig,
) -> Result<FileConfig, CliError> {
    let mut cfg = load_toml_file(config_path)?.unwrap_or_default();
    let tui_entry = cfg.tui.get_or_insert_with(TuiFileConfig::default);
    tui_entry.theme = Some(theme.clone());
    edit_config_field(config_path, "tui", Some("theme"), &cfg)
}

/// 以原子临时文件方式将 [`FileConfig`] 序列化并持久化为 TOML 配置文件。
pub fn save_toml_file(path: &Path, cfg: &FileConfig) -> Result<(), CliError> {
    let body = toml::to_string_pretty(cfg)
        .map_err(|err| CliError::Parse(format!("failed to serialize config TOML: {err}")))?;
    write_toml(path, &body)
}

/// 仅替换被编辑的字段，保留用户注释、未知字段及其它模型。
pub(crate) fn edit_config_field(
    path: &Path,
    key: &str,
    subkey: Option<&str>,
    cfg: &FileConfig,
) -> Result<FileConfig, CliError> {
    edit_config_fields(path, &[(key, subkey)], cfg)
}

/// 在单个原子写盘周期内批量更新或移除多个配置字段，避免拆写产生半截状态。
pub(crate) fn edit_config_fields(
    path: &Path,
    edits: &[(&str, Option<&str>)],
    cfg: &FileConfig,
) -> Result<FileConfig, CliError> {
    use toml_edit::DocumentMut;
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let mut doc = raw
        .parse::<DocumentMut>()
        .map_err(|e| CliError::Parse(e.to_string()))?;
    let updated = toml::to_string(cfg)
        .map_err(|e| CliError::Parse(e.to_string()))?
        .parse::<DocumentMut>()
        .map_err(|e| CliError::Parse(e.to_string()))?;
    for &(key, subkey) in edits {
        if let Some(sub) = subkey {
            let next_val = updated
                .get(key)
                .and_then(|item| item.as_table_like())
                .and_then(|t| t.get(sub))
                .cloned();
            match next_val {
                Some(val) => {
                    if !doc.contains_key(key) {
                        doc[key] = toml_edit::Item::Table(toml_edit::Table::new());
                    }
                    let table = doc[key].as_table_like_mut().ok_or_else(|| {
                        CliError::Parse(format!("expected a '{key}' table in {}", path.display()))
                    })?;
                    table.insert(sub, val);
                }
                None => {
                    if let Some(table) = doc.get_mut(key).and_then(|i| i.as_table_like_mut()) {
                        table.remove(sub);
                    }
                }
            }
        } else if let Some(value) = updated.get(key) {
            doc[key] = value.clone();
        } else {
            doc.remove(key);
        }
    }
    let body = doc.to_string();
    let parsed = toml::from_str(&body).map_err(|e| CliError::Parse(e.to_string()))?;
    write_toml(path, &body)?;
    Ok(parsed)
}

fn write_toml(path: &Path, body: &str) -> Result<(), CliError> {
    use std::io::Write as _;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(body.as_bytes())?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| CliError::Io(err.error))?;
    Ok(())
}

/// 生成供 `/doctor` 初始化或修复时使用的默认 `~/.medal/config.toml` 配置模板。
pub fn default_starter_config() -> FileConfig {
    FileConfig {
        model: Some("claude-sonnet-5-6".to_owned()),
        policy_mode: Some("standard".to_owned()),
        effort: Some("medium".to_owned()),
        cache_ttl: Some(CacheTtl::Standard),
        sandbox: Some(true),
        ..FileConfig::default()
    }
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
    cli: &Cli,
    global_cfg: Option<FileConfig>,
    project_cfg: Option<FileConfig>,
    catalog: &ModelCatalog,
    use_color: bool,
    auth: &AuthStore,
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

    let sandbox_enabled = security.sandbox_enabled(&proj, &glob);
    let prompt_mem = resolve_system_prompt_and_memory(
        cli,
        &proj,
        &glob,
        &medal_home,
        &workspace_root,
        sandbox_enabled,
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
    let read_only = matches!(cli.sandbox, Some(SandboxModeArg::ReadOnly));
    let explicit_cli_model = cli.model.is_some();
    let explicit_cli_provider = cli.provider.is_some();
    let explicit_cli_effort = cli.effort.is_some();
    let explicit_cli_mode =
        read_only || cli.dangerously_skip_permissions || cli.mode.is_some() || cli.full_auto;
    let sandbox_prefs = SandboxPreferences::merge(
        read_only,
        proj.sandbox_policy.as_ref(),
        glob.sandbox_policy.as_ref(),
    );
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

    let mut config_warnings = glob.unknown_key_warnings;
    config_warnings.extend(proj.unknown_key_warnings);

    Ok(ResolvedConfig {
        workspace_root,
        medal_home,
        session_dir,
        cache_path,
        explicit_config_path: cli.config.clone(),
        resume_prompt: if cli.system_prompt.is_some() || !prompt_mem.load_project_memory {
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

struct ResolvedNetworkConfig {
    extra_headers: BTreeMap<String, String>,
    api_version: Option<String>,
    ca_cert_path: Option<PathBuf>,
    proxy_url: Option<String>,
    connect_timeout_secs: Option<u64>,
    idle_timeout_secs: Option<u64>,
    request_timeout_secs: Option<u64>,
}

fn resolve_network_config(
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

fn resolve_max_tokens(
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

fn resolve_model_entry(
    cli: &Cli,
    proj: &FileConfig,
    glob: &FileConfig,
    catalog: &ModelCatalog,
    auth: &AuthStore,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> (String, CatalogModelEntry, Option<CustomModelConfig>) {
    let env_model = env_lookup("MEDAL_MODEL")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let env_provider = env_lookup("MEDAL_PROVIDER")
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let model_layer = if let Some(ref m) = cli.model {
        Some((0u8, m.clone()))
    } else if let Some(ref m) = env_model {
        Some((1u8, m.clone()))
    } else if let Some(ref m) = proj.model {
        Some((2u8, m.clone()))
    } else {
        glob.model.as_ref().map(|m| (3u8, m.clone()))
    };
    let provider_layer = if let Some(ref p) = cli.provider {
        Some((0u8, p.clone()))
    } else if let Some(ref p) = env_provider {
        Some((1u8, p.clone()))
    } else if let Some(ref p) = proj.provider {
        Some((2u8, p.clone()))
    } else {
        glob.provider.as_ref().map(|p| (3u8, p.clone()))
    };

    let (provider_hint, explicit_model) = match (model_layer, provider_layer) {
        (None, None) => {
            if has_anthropic_default_credential(auth, env_lookup) {
                (None, None)
            } else if let Some((p, m)) = pick_configured_auth_default(auth, catalog, proj, glob) {
                (Some(p), Some(m))
            } else {
                (None, None)
            }
        }
        (None, Some((_, p))) => (Some(p), None),
        (Some((_, m)), None) => (None, Some(m)),
        (Some((ml, m)), Some((pl, p))) => match ml.cmp(&pl) {
            std::cmp::Ordering::Equal => (Some(p), Some(m)),
            std::cmp::Ordering::Greater => {
                let pid = normalize_provider_id(&p);
                let lower_provider = match ml {
                    1 => env_provider.as_deref(),
                    2 => proj.provider.as_deref(),
                    3 => glob.provider.as_deref(),
                    _ => None,
                };
                let same_layer_provider =
                    lower_provider.map(normalize_provider_id).as_deref() == Some(pid.as_str());
                let custom_matches = proj
                    .models
                    .get(&m)
                    .or_else(|| glob.models.get(&m))
                    .is_some_and(|c| c.matches_provider(Some(&pid)));
                let keep_lower_model = same_layer_provider
                    || custom_matches
                    || catalog.lookup(Some(&pid), &m).is_some();
                (Some(p), keep_lower_model.then_some(m))
            }
            std::cmp::Ordering::Less => {
                // 模型在更高层级指定（如 `medal -c` / `--model`）：仅当模型明显属于其他知名提供商时才剥离低层 provider。
                let pid = normalize_provider_id(&p);
                let custom_maps_to_p = proj
                    .models
                    .get(&m)
                    .or_else(|| glob.models.get(&m))
                    .is_some_and(|c| c.provider.is_some() && c.matches_provider(Some(&pid)));
                let lower_same_model = (ml < 1 && env_model.as_deref() == Some(m.as_str()))
                    || (ml < 2 && proj.model.as_deref() == Some(m.as_str()))
                    || (ml < 3 && glob.model.as_deref() == Some(m.as_str()));
                let belongs_elsewhere = !custom_maps_to_p
                    && !lower_same_model
                    && (catalog
                        .lookup(None, &m)
                        .is_some_and(|e| normalize_provider_id(&e.provider_id) != pid)
                        || matches!(
                            infer_provider_from_model(&m).as_str(),
                            "anthropic" | "openai" | "deepseek"
                        ) && infer_provider_from_model(&m) != pid);
                let hint = (!belongs_elsewhere).then_some(p);
                (hint, Some(m))
            }
        },
    };

    let model_id = explicit_model.unwrap_or_else(|| {
        provider_hint
            .as_deref()
            .and_then(|p| default_model_for_provider(p, catalog, proj, glob))
            .unwrap_or_else(|| "claude-sonnet-5-6".to_owned())
    });

    let custom_model =
        lookup_custom_model(catalog, proj, glob, &model_id, provider_hint.as_deref()).cloned();

    let entry = build_effective_catalog_entry(
        catalog,
        provider_hint.as_deref(),
        &model_id,
        custom_model.as_ref(),
    );
    (model_id, entry, custom_model)
}

/// 按提供商作用域匹配单个 `[models."<id>"]` 自定义配置（未指定 `provider` 时仅绑定到其规范提供商）。
pub(crate) fn custom_matches_provider_scope(
    catalog: &ModelCatalog,
    file_cfg_provider: Option<&str>,
    model_id: &str,
    custom: &CustomModelConfig,
    target_provider: Option<&str>,
) -> bool {
    let Some(target) = target_provider else {
        return true;
    };
    let norm_target = normalize_provider_id(target);
    if let Some(mine) = &custom.provider {
        return normalize_provider_id(mine) == norm_target;
    }
    let canonical =
        build_effective_catalog_entry(catalog, file_cfg_provider, model_id, Some(custom));
    normalize_provider_id(&canonical.provider_id) == norm_target
}

/// 按 `trusted_proj > glob` 且先匹配提供商再回退的顺序查找自定义模型条目，避免同名异商条目互相遮蔽。
pub(crate) fn lookup_custom_model<'a>(
    catalog: &ModelCatalog,
    proj: &'a FileConfig,
    glob: &'a FileConfig,
    model_id: &str,
    provider: Option<&str>,
) -> Option<&'a CustomModelConfig> {
    proj.models
        .get(model_id)
        .filter(|m| {
            custom_matches_provider_scope(catalog, proj.provider.as_deref(), model_id, m, provider)
        })
        .or_else(|| {
            glob.models.get(model_id).filter(|m| {
                custom_matches_provider_scope(
                    catalog,
                    glob.provider.as_deref(),
                    model_id,
                    m,
                    provider,
                )
            })
        })
}

fn file_config_target_provider(cfg: &FileConfig, catalog: &ModelCatalog) -> Option<String> {
    if let Some(provider) = cfg
        .provider
        .as_deref()
        .map(normalize_provider_id)
        .filter(|s| !s.is_empty())
    {
        return Some(provider);
    }
    let model = cfg
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    let custom = cfg.models.get(model);
    let canonical = build_effective_catalog_entry(catalog, None, model, custom);
    Some(normalize_provider_id(&canonical.provider_id))
}

/// 判断配置文件顶层字段（`base_url` / `api_key_env`）是否适用于指定提供商。
pub(crate) fn file_config_applies_to_provider(
    cfg: &FileConfig,
    target_provider: &str,
    catalog: &ModelCatalog,
    allow_unscoped: bool,
) -> bool {
    let norm_target = normalize_provider_id(target_provider);
    match file_config_target_provider(cfg, catalog) {
        Some(owner) => owner == norm_target,
        None => allow_unscoped,
    }
}

/// 按提供商作用域解析 `custom > proj > glob` `api_key_env` 优先级链。
pub(crate) fn scoped_api_key_env(
    proj: Option<&FileConfig>,
    glob: Option<&FileConfig>,
    custom: Option<&CustomModelConfig>,
    target_provider: &str,
    catalog: &ModelCatalog,
    allow_unscoped_proj: bool,
    allow_unscoped_glob: bool,
) -> Option<String> {
    custom
        .and_then(|c| c.api_key_env.clone())
        .or_else(|| {
            proj.filter(|p| {
                file_config_applies_to_provider(p, target_provider, catalog, allow_unscoped_proj)
            })
            .and_then(|p| p.api_key_env.clone())
        })
        .or_else(|| {
            glob.filter(|g| {
                file_config_applies_to_provider(g, target_provider, catalog, allow_unscoped_glob)
            })
            .and_then(|g| g.api_key_env.clone())
        })
}

/// 按提供商作用域解析 `proj > glob` 顶层 `base_url` 覆盖。
pub(crate) fn scoped_file_base_url(
    proj: Option<&FileConfig>,
    glob: Option<&FileConfig>,
    target_provider: &str,
    catalog: &ModelCatalog,
    allow_unscoped_proj: bool,
    allow_unscoped_glob: bool,
) -> Option<String> {
    proj.filter(|p| {
        file_config_applies_to_provider(p, target_provider, catalog, allow_unscoped_proj)
    })
    .and_then(|p| p.base_url.clone())
    .or_else(|| {
        glob.filter(|g| {
            file_config_applies_to_provider(g, target_provider, catalog, allow_unscoped_glob)
        })
        .and_then(|g| g.base_url.clone())
    })
}

fn has_anthropic_default_credential(
    auth: &AuthStore,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> bool {
    if auth
        .get("anthropic")
        .is_some_and(crate::auth::StoredCredential::has_secret)
    {
        return true;
    }
    ["ANTHROPIC_API_KEY", "MEDAL_API_KEY"]
        .into_iter()
        .any(|name| env_lookup(name).is_some_and(|v| !v.trim().is_empty()))
}

fn default_model_for_provider(
    provider_raw: &str,
    catalog: &ModelCatalog,
    proj: &FileConfig,
    glob: &FileConfig,
) -> Option<String> {
    let pid = normalize_provider_id(provider_raw);
    match pid.as_str() {
        "anthropic" => return Some("claude-sonnet-5-6".to_owned()),
        "openai" => return Some("gpt-6.3-astra".to_owned()),
        "deepseek" => return Some("deepseek-flash".to_owned()),
        "google" | "gemini" => return Some("gemini-2.5-pro".to_owned()),
        "ollama" => return Some("qwen3:32b".to_owned()),
        _ => {}
    }
    proj.models
        .iter()
        .chain(glob.models.iter())
        .find(|(_, cfg)| cfg.matches_provider(Some(&pid)) && cfg.provider.is_some())
        .map(|(id, _)| id.clone())
        .or_else(|| {
            catalog
                .list_entries(Some(&pid))
                .into_iter()
                .next()
                .map(|e| e.model_id.clone())
        })
}

fn pick_configured_auth_default(
    auth: &AuthStore,
    catalog: &ModelCatalog,
    proj: &FileConfig,
    glob: &FileConfig,
) -> Option<(String, String)> {
    for core in ["openai", "deepseek"] {
        if auth
            .get(core)
            .is_some_and(crate::auth::StoredCredential::has_secret)
            && let Some(model) = default_model_for_provider(core, catalog, proj, glob)
        {
            return Some((core.to_owned(), model));
        }
    }
    for (pid, cred) in &auth.providers {
        let key_empty = !cred.has_secret();
        if key_empty
            && (cred.base_url().is_none()
                || pid == "anthropic"
                || cred.protocol() == Some(WireProtocol::AnthropicMessages))
        {
            continue;
        }
        if let Some(model) = default_model_for_provider(pid, catalog, proj, glob) {
            return Some((pid.clone(), model));
        }
    }
    None
}

#[derive(Clone, Copy)]
struct EndpointScope<'a> {
    proj: &'a FileConfig,
    glob: &'a FileConfig,
    catalog: &'a ModelCatalog,
    allow_unscoped: bool,
}

impl<'a> EndpointScope<'a> {
    const fn new(
        proj: &'a FileConfig,
        glob: &'a FileConfig,
        catalog: &'a ModelCatalog,
        allow_unscoped: bool,
    ) -> Self {
        Self {
            proj,
            glob,
            catalog,
            allow_unscoped,
        }
    }
}

/// 判断命令行 `--base-url` 是否应作用于指定提供商（已显式 `--provider` 时严格按其限定）。
pub(crate) fn cli_base_url_applies_to_provider(
    cli_base_url: Option<&str>,
    cli_provider: Option<&str>,
    active_provider: &str,
    target_provider: &str,
    has_saved_cred: bool,
) -> bool {
    let Some(base_url) = cli_base_url else {
        return false;
    };
    let target = normalize_provider_id(target_provider);
    if let Some(explicit_provider) = cli_provider {
        return normalize_provider_id(explicit_provider) == target;
    }
    if target == normalize_provider_id(active_provider) {
        return true;
    }
    !has_saved_cred && target == "openai" && medal_provider::is_local_or_lan_base_url(base_url)
}

fn resolve_endpoint_and_key(
    cli_base_url: Option<&str>,
    scope: EndpointScope<'_>,
    custom_model: Option<&CustomModelConfig>,
    catalog_entry: &mut CatalogModelEntry,
    auth: &AuthStore,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> (Option<String>, Option<String>, ApiKeySource) {
    let saved_cred = auth.get(&catalog_entry.provider_id);
    let catalog_default_base = catalog_entry.base_url.clone();
    let saved_base = saved_cred
        .and_then(crate::auth::StoredCredential::base_url)
        .map(str::to_owned);
    let scoped_file_base = scoped_file_base_url(
        Some(scope.proj),
        Some(scope.glob),
        &catalog_entry.provider_id,
        scope.catalog,
        scope.allow_unscoped,
        scope.allow_unscoped,
    );
    let base_url = cli_base_url
        .map(str::to_owned)
        .or(scoped_file_base)
        .or_else(|| custom_model.and_then(|c| c.base_url.clone()))
        .or(saved_base.clone())
        .or(catalog_default_base.clone());
    catalog_entry.base_url.clone_from(&base_url);

    let endpoint_matches_saved = saved_cred.is_some_and(|cred| {
        cred.base_url().map_or_else(
            || {
                base_url.as_deref().map(|u| u.trim_end_matches('/'))
                    == catalog_default_base
                        .as_deref()
                        .map(|u| u.trim_end_matches('/'))
            },
            |url| {
                base_url.as_deref().map(|u| u.trim_end_matches('/'))
                    == Some(url.trim_end_matches('/'))
            },
        )
    });
    if custom_model.and_then(|c| c.protocol).is_none()
        && endpoint_matches_saved
        && let Some(saved_proto) = saved_cred.and_then(crate::auth::StoredCredential::protocol)
        && (saved_base.is_some()
            || !matches!(
                catalog_entry.provider_id.as_str(),
                "anthropic" | "openai" | "deepseek"
            ))
    {
        catalog_entry.protocol = saved_proto;
    }

    let configured_api_env = scoped_api_key_env(
        Some(scope.proj),
        Some(scope.glob),
        custom_model,
        &catalog_entry.provider_id,
        scope.catalog,
        scope.allow_unscoped,
        scope.allow_unscoped,
    );
    let (api_key, source) = resolve_api_key_with_source(
        configured_api_env.as_deref(),
        catalog_entry,
        catalog_default_base.as_deref(),
        auth,
        env_lookup,
    );
    (base_url, api_key, source)
}

struct ResolvedPromptMemory {
    load_project_memory: bool,
    memory_files: Vec<MemoryFile>,
    base_system_prompt: String,
    using_default_system_prompt: bool,
    append_system_prompt: Option<String>,
    system_prompt: String,
}

fn resolve_system_prompt_and_memory(
    cli: &Cli,
    proj: &FileConfig,
    glob: &FileConfig,
    medal_home: &Path,
    workspace_root: &Path,
    sandbox_enabled: bool,
) -> ResolvedPromptMemory {
    let custom_system_prompt = cli
        .system_prompt
        .clone()
        .or_else(|| proj.system_prompt.clone())
        .or_else(|| glob.system_prompt.clone());
    let using_default_system_prompt = custom_system_prompt.is_none();
    let base_system_prompt = custom_system_prompt
        .unwrap_or_else(|| compose_default_base_prompt(workspace_root, sandbox_enabled));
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
    ResolvedPromptMemory {
        load_project_memory,
        memory_files,
        base_system_prompt,
        using_default_system_prompt,
        append_system_prompt,
        system_prompt,
    }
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
    resolve_model_override_with_auth(
        current,
        global_cfg,
        project_cfg,
        catalog,
        target_spec,
        explicit_effort,
        &AuthStore::default(),
        env_lookup,
    )
}

/// 在运行时基于现有会话配置与 `~/.medal/auth.json` 解析 `/model` 切换目标。
#[allow(clippy::too_many_arguments)]
pub fn resolve_model_override_with_auth(
    current: &ResolvedConfig,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
    catalog: &ModelCatalog,
    target_spec: &str,
    explicit_effort: Option<ReasoningEffort>,
    auth: &AuthStore,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedConfig, CliError> {
    resolve_live_target(
        current,
        global_cfg,
        project_cfg,
        catalog,
        None,
        target_spec,
        explicit_effort,
        auth,
        env_lookup,
    )
}

/// 切换模型时可由目录推断提供商。只更新凭据或设置时必须精确匹配当前提供商。
#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_live_target(
    current: &ResolvedConfig,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
    catalog: &ModelCatalog,
    provider: Option<&str>,
    target_spec: &str,
    explicit_effort: Option<ReasoningEffort>,
    auth: &AuthStore,
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<ResolvedConfig, CliError> {
    resolve_live_target_with_base_url_override(
        current,
        global_cfg,
        project_cfg,
        catalog,
        provider,
        target_spec,
        explicit_effort,
        None,
        auth,
        env_lookup,
    )
}

/// 同 [`resolve_live_target`]，支持显式传入启动期 `--base-url` / `MEDAL_BASE_URL` 覆盖，
/// 确保 `base_url`、`api_key` 与 `api_key_source` 通过端点隔离逻辑原子解析，绝不跨厂商泄露密钥。
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn resolve_live_target_with_base_url_override(
    current: &ResolvedConfig,
    global_cfg: Option<&FileConfig>,
    project_cfg: Option<&FileConfig>,
    catalog: &ModelCatalog,
    provider: Option<&str>,
    target_spec: &str,
    explicit_effort: Option<ReasoningEffort>,
    startup_base_url_override: Option<&str>,
    auth: &AuthStore,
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
    let resolved_from_catalog = catalog.lookup(provider, trimmed);
    let lookup_id = resolved_from_catalog.map_or(trimmed, |e| e.model_id.as_str());
    let provider_hint = provider.or_else(|| resolved_from_catalog.map(|e| e.provider_id.as_str()));

    let lookup_provider = if provider.is_some() || trimmed.contains('/') {
        provider_hint
    } else {
        provider
    };
    let custom_model = lookup_custom_model(catalog, &proj, &glob, trimmed, lookup_provider)
        .or_else(|| {
            (lookup_id != trimmed)
                .then(|| lookup_custom_model(catalog, &proj, &glob, lookup_id, lookup_provider))
                .flatten()
        })
        .cloned();
    let mut entry =
        build_effective_catalog_entry(catalog, provider_hint, lookup_id, custom_model.as_ref());
    let model_id = entry.model_id.clone();
    let same_provider = normalize_provider_id(&entry.provider_id)
        == normalize_provider_id(&current.catalog_entry.provider_id);
    let explicit_startup_base = startup_base_url_override
        .map(str::trim)
        .filter(|u| !u.is_empty());
    let scoped_cli_base = explicit_startup_base.or_else(|| {
        current.cli_base_url.as_deref().filter(|_| {
            cli_base_url_applies_to_provider(
                current.cli_base_url.as_deref(),
                current.cli_provider.as_deref(),
                &current.catalog_entry.provider_id,
                &entry.provider_id,
                auth.get(&entry.provider_id).is_some(),
            )
        })
    });
    let (base_url, api_key, api_key_source) = resolve_endpoint_and_key(
        scoped_cli_base,
        EndpointScope {
            proj: &proj,
            glob: &glob,
            catalog,
            allow_unscoped: same_provider,
        },
        custom_model.as_ref(),
        &mut entry,
        auth,
        &env_lookup,
    );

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

    let max_tokens = resolve_max_tokens(&entry, &proj, &glob);

    let provider_filter = Some(entry.provider_id.as_str());
    let glob_model_net = glob
        .models
        .get(trimmed)
        .or_else(|| glob.models.get(lookup_id))
        .filter(|m| m.matches_provider(provider_filter));
    let proj_model_net = proj
        .models
        .get(trimmed)
        .or_else(|| proj.models.get(lookup_id))
        .filter(|m| m.matches_provider(provider_filter));
    let network = resolve_network_config(&glob, glob_model_net, &proj, proj_model_net);

    let mut next = current.clone();
    next.model_id = model_id;
    next.catalog_entry = entry;
    next.base_url = base_url;
    next.api_key = api_key;
    next.api_key_source = api_key_source;
    next.extra_headers = network.extra_headers;
    next.api_version = network.api_version;
    next.ca_cert_path = network.ca_cert_path;
    next.proxy_url = network.proxy_url;
    next.connect_timeout_secs = network.connect_timeout_secs;
    next.idle_timeout_secs = network.idle_timeout_secs;
    next.request_timeout_secs = network.request_timeout_secs;
    next.budget = budget;
    next.thinking = thinking;
    next.max_tokens = max_tokens;
    Ok(next)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct SecurityOverrides {
    pub(crate) sandbox: Option<bool>,
    mode: Option<PolicyMode>,
    pub(crate) fullscreen: bool,
    cli_max_turn_steps: Option<usize>,
}

impl SecurityOverrides {
    fn from_cli(cli: &Cli) -> Self {
        let sandbox =
            if cli.no_sandbox || matches!(cli.sandbox, Some(SandboxModeArg::DangerFullAccess)) {
                Some(false)
            } else if cli.full_auto || cli.sandbox.is_some() {
                Some(true)
            } else {
                None
            };
        let mode = if matches!(cli.sandbox, Some(SandboxModeArg::ReadOnly)) {
            Some(PolicyMode::Plan)
        } else if cli.dangerously_skip_permissions {
            Some(PolicyMode::DangerouslyBypassAll)
        } else {
            cli.mode
                .map(Into::into)
                .or_else(|| cli.full_auto.then_some(PolicyMode::BypassApprovals))
        };
        Self {
            sandbox,
            mode,
            fullscreen: cli.fullscreen,
            cli_max_turn_steps: cli.max_turns,
        }
    }

    pub(crate) fn sandbox_enabled(self, proj: &FileConfig, glob: &FileConfig) -> bool {
        self.sandbox
            .or(proj.sandbox)
            .or(glob.sandbox)
            .unwrap_or(true)
    }

    pub(crate) fn max_turn_steps(self, proj: &FileConfig, glob: &FileConfig) -> Option<usize> {
        self.cli_max_turn_steps
            .or(proj.max_turn_steps)
            .or(glob.max_turn_steps)
            .filter(|&n| n > 0)
    }

    pub(crate) fn policy(
        self,
        proj: &FileConfig,
        glob: &FileConfig,
    ) -> Result<(PolicyMode, Vec<PolicyRule>), CliError> {
        let mode = if let Some(mode) = self.mode {
            mode
        } else if let Some(raw) = proj.policy_mode.as_deref().or(glob.policy_mode.as_deref()) {
            parse_policy_mode(raw)?
        } else {
            PolicyMode::Standard
        };
        let mut rules = glob.policy_rules.clone();
        rules.extend(proj.policy_rules.iter().cloned());
        Ok((mode, rules))
    }
}

pub(crate) fn build_effective_catalog_entry(
    catalog: &ModelCatalog,
    provider_hint: Option<&str>,
    model_id: &str,
    custom: Option<&CustomModelConfig>,
) -> CatalogModelEntry {
    let provider_hint = custom.and_then(|c| c.provider.as_deref()).or(provider_hint);
    let mut entry = if let Some(found) = catalog.lookup(provider_hint, model_id) {
        found.clone()
    } else {
        let inferred_provider = provider_hint.map_or_else(
            || infer_provider_from_model(model_id),
            str::to_ascii_lowercase,
        );
        let protocol = match inferred_provider.as_str() {
            "anthropic" => WireProtocol::AnthropicMessages,
            "google" | "gemini" => WireProtocol::GoogleGemini,
            "amazon-bedrock" | "bedrock" => WireProtocol::AwsBedrock,
            "google-vertex" | "vertex" => WireProtocol::GoogleVertex,
            "azure" => WireProtocol::AzureOpenAi,
            "ollama" => WireProtocol::OllamaNative,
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
        let template = provider_hint.and_then(|_| catalog.lookup(None, model_id));
        CatalogModelEntry {
            provider_id: inferred_provider.clone(),
            model_id: model_id.to_owned(),
            display_name: model_id.to_owned(),
            protocol,
            base_url: None,
            env_vars: Vec::new(),
            capabilities: template.map(|e| e.capabilities.clone()).unwrap_or_default(),
            preserve_reasoning_content: inferred_provider == "deepseek"
                || template.is_some_and(|e| e.preserve_reasoning_content),
            supports_temperature: template.map_or(protocol == WireProtocol::OpenAiChat, |e| {
                e.supports_temperature
            }),
            pricing: template.and_then(|e| e.pricing),
            max_compaction_trigger_tokens: template.and_then(|e| e.max_compaction_trigger_tokens),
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
    } else if lower.starts_with("gemini") {
        "google".to_owned()
    } else {
        "openai-compatible".to_owned()
    }
}

fn resolve_auth_file_credential(
    auth: &AuthStore,
    norm_provider: &str,
    endpoint: Option<&str>,
    catalog_default_base: Option<&str>,
    protocol: WireProtocol,
) -> Option<(Option<String>, ApiKeySource)> {
    let cred = auth.get(norm_provider)?;
    let endpoint_allowed = match cred.base_url() {
        Some(saved_url) => endpoint == Some(saved_url.trim_end_matches('/')),
        None => match norm_provider {
            "openai" | "anthropic" | "deepseek" | "google" | "gemini" => {
                provider_endpoint_matches_official(norm_provider, endpoint)
            }
            _ => {
                let default_trimmed = catalog_default_base.map(|url| url.trim_end_matches('/'));
                endpoint.is_none() || endpoint == default_trimmed
            }
        },
    };
    if !endpoint_allowed {
        return None;
    }
    let resolved_secret = cred
        .resolve_secret()
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if let Some(secret) = resolved_secret {
        let masked = match cred {
            crate::auth::StoredCredential::Keychain { .. } => cred.display_mask(),
            crate::auth::StoredCredential::ApiKey { .. } => mask_api_key(&secret),
        };
        return Some((
            Some(secret),
            ApiKeySource::AuthFile {
                provider_id: norm_provider.to_owned(),
                masked,
            },
        ));
    }
    // 已明确保存无密钥的网关，不应再附加通用环境变量中的密钥。
    if !cred.has_secret() && cred.base_url().is_some() {
        return Some((
            None,
            if protocol == WireProtocol::AnthropicMessages {
                ApiKeySource::Missing
            } else {
                ApiKeySource::KeylessLocalGateway
            },
        ));
    }
    None
}

pub(crate) fn resolve_api_key_with_source(
    configured_env: Option<&str>,
    entry: &CatalogModelEntry,
    catalog_default_base: Option<&str>,
    auth: &AuthStore,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> (Option<String>, ApiKeySource) {
    let lookup = |name: &str| {
        let value = env_lookup(name).filter(|v| !v.trim().is_empty())?;
        let source = ApiKeySource::EnvVar {
            var_name: name.to_owned(),
            masked: mask_api_key(&value),
        };
        Some((Some(value), source))
    };
    if let Some(name) = configured_env {
        return lookup(name).unwrap_or((None, ApiKeySource::Missing));
    }

    let endpoint = entry
        .base_url
        .as_deref()
        .map(|url| url.trim_end_matches('/'));
    let norm_provider = normalize_provider_id(&entry.provider_id);

    // 1. 优先读取 ~/.medal/auth.json（含系统 Keychain 引用，方便在 TUI 中直接覆盖过期环境变量），并严格做端点隔离。
    if let Some(found) = resolve_auth_file_credential(
        auth,
        &norm_provider,
        endpoint,
        catalog_default_base,
        entry.protocol,
    ) {
        return found;
    }

    // 2. 云厂商原生异步凭据（AWS Bedrock SigV4 / Google Vertex ADC / 本地 Ollama）优先识别。
    if entry.protocol == WireProtocol::OllamaNative {
        return (None, ApiKeySource::KeylessLocalGateway);
    }
    if entry.protocol == WireProtocol::AwsBedrock {
        let has_secret = env_lookup("AWS_SECRET_ACCESS_KEY").is_some_and(|v| !v.trim().is_empty());
        if has_secret && let Some(found) = lookup("AWS_ACCESS_KEY_ID") {
            return found;
        }
    }
    if entry.protocol == WireProtocol::GoogleVertex
        && let Some(found) =
            lookup("GOOGLE_OAUTH_ACCESS_TOKEN").or_else(|| lookup("VERTEX_ACCESS_TOKEN"))
    {
        return found;
    }

    // 3. 官方密钥只用于对应提供商的官方地址，防止凭据泄露给第三方网关。
    let official_vars: Vec<String> = match norm_provider.as_str() {
        "openai" if provider_endpoint_matches_official("openai", endpoint) => {
            vec!["OPENAI_API_KEY".to_owned()]
        }
        "anthropic" if provider_endpoint_matches_official("anthropic", endpoint) => {
            vec!["ANTHROPIC_API_KEY".to_owned()]
        }
        "deepseek" if provider_endpoint_matches_official("deepseek", endpoint) => {
            vec!["DEEPSEEK_API_KEY".to_owned()]
        }
        "google" | "gemini" if provider_endpoint_matches_official(&norm_provider, endpoint) => {
            vec!["GEMINI_API_KEY".to_owned(), "GOOGLE_API_KEY".to_owned()]
        }
        "openai" | "anthropic" | "deepseek" | "google" | "gemini" => Vec::new(),
        _ => {
            let name = crate::auth::env_var_for_provider(&norm_provider);
            let original = catalog_default_base.map(|url| url.trim_end_matches('/'));
            if endpoint.is_some() && endpoint == original && entry.env_vars.contains(&name) {
                vec![name]
            } else {
                Vec::new()
            }
        }
    };
    // 4. 通用回退环境变量。
    if let Some(found) = official_vars
        .iter()
        .find_map(|name| lookup(name))
        .or_else(|| lookup("MEDAL_API_KEY"))
    {
        return found;
    }

    // 4. 非 Anthropic 协议且命中自定义/本地网关时允许无密钥运行。
    let is_keyless_gateway = entry.protocol != WireProtocol::AnthropicMessages
        && endpoint.is_some_and(medal_provider::is_local_or_lan_base_url);
    let source = if is_keyless_gateway {
        ApiKeySource::KeylessLocalGateway
    } else {
        ApiKeySource::Missing
    };
    (None, source)
}

fn resolve_thinking_config(
    cli: &Cli,
    proj: &FileConfig,
    glob: &FileConfig,
    entry: &CatalogModelEntry,
) -> Result<ThinkingConfig, CliError> {
    if let Some(cli_effort) = cli.effort {
        return Ok(cli_effort.into());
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

/// 调用方对恢复会话设置的 CLI 覆盖约束。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResumeCliOverrides {
    /// `--sandbox read-only` 或 `medal review` 硬约束（始终强制 `PolicyMode::Plan`）。
    pub read_only: bool,
    /// 当前是否启用 OS 沙箱（未启用时 `BypassApprovals` / `--full-auto` 必须降级为 `Standard`）。
    pub sandbox_enabled: bool,
    /// 是否通过 CLI 显式指定了 `--model`（不含 `MEDAL_MODEL` 环境变量）。
    pub explicit_model: bool,
    /// 是否通过 CLI 显式指定了 `--provider`（不含 `MEDAL_PROVIDER` 环境变量）。
    pub explicit_provider: bool,
    /// 是否通过 CLI 显式指定了 `--effort`。
    pub explicit_effort: bool,
    /// 是否通过 CLI 显式指定了 `--mode` / `--permission-mode` / `--full-auto` / `--yolo`。
    pub explicit_mode: bool,
}

impl Default for ResumeCliOverrides {
    fn default() -> Self {
        Self {
            read_only: false,
            sandbox_enabled: true,
            explicit_model: false,
            explicit_provider: false,
            explicit_effort: false,
            explicit_mode: false,
        }
    }
}

/// 经统一优先级解析后的待恢复会话目标设置与安全告警。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumedSessionSettings {
    /// 恢复目标的 Provider 标识（如有，用于消除多网关同名模型歧义）。
    pub provider: Option<String>,
    /// 恢复目标的模型 ID（如有）。
    pub model: Option<String>,
    /// 恢复目标的推理/思考配置（如有，含显式 `disabled`）。
    pub thinking: Option<ThinkingConfig>,
    /// 恢复目标的策略模式（已受 `read_only`、`restore_mode` 与 `restore_bypass_modes` 约束）。
    pub policy_mode: Option<PolicyMode>,
    /// 恢复目标活跃分支上的任务清单快照。
    pub todos: Vec<TodoItem>,
    /// 恢复过程中产生的安全降级或提示告警。
    pub warnings: Vec<String>,
}

/// 统一的会话恢复设置解析入口（供 CLI `--resume`/`-c`、`medal resume`、TUI `/resume`/选择器与 REPL `/resume` 共用）。
///
/// 严格执行以下优先级链：
/// 1. 硬约束：`--sandbox read-only` → 始终为 `PolicyMode::Plan`；
/// 2. 显式 CLI 参数（`--model` / `--provider` / `--effort` / `--mode` / `--full-auto` / `--yolo`）；
/// 3. 历史会话活跃分支状态（若传入 `fork_entry`，先执行 `state.fork_to(fork_entry)` 再读取）；
///    受 `[resume]` 配置开关控制（`restore_bypass_modes == false` 时将 Bypass 模式降级为 `Standard` 并告警）；
/// 4. 项目/全局默认配置 → 模型内置默认值（兼容历史旧版会话日志中为 `None` 的字段）。
pub fn resolve_resumed_session_settings(
    session_id: SessionId,
    entries: Vec<SessionEntry>,
    fork_entry: Option<EntryId>,
    resume_cfg: &ResumeConfig,
    overrides: ResumeCliOverrides,
) -> Result<ResumedSessionSettings, CliError> {
    let mut state = SessionState::from_entries(session_id, entries)?;
    if state.is_empty() {
        return Err(CliError::Config(format!(
            "missing session root for '{session_id}'"
        )));
    }
    if let Some(target_entry) = fork_entry {
        state.fork_to(target_entry)?;
    }

    let mut warnings = Vec::new();
    let (provider, model) =
        if resume_cfg.restore_model && !overrides.explicit_model && !overrides.explicit_provider {
            (
                state.provider().map(str::to_owned),
                state.model().map(str::to_owned),
            )
        } else {
            (None, None)
        };

    let thinking = if resume_cfg.restore_effort && !overrides.explicit_effort {
        state.thinking().cloned()
    } else {
        None
    };

    let policy_mode = if overrides.read_only {
        Some(PolicyMode::Plan)
    } else if overrides.explicit_mode || !resume_cfg.restore_mode {
        None
    } else if let Some(saved_mode) = state.policy_mode() {
        if matches!(
            saved_mode,
            PolicyMode::BypassApprovals | PolicyMode::DangerouslyBypassAll
        ) && !resume_cfg.restore_bypass_modes
        {
            warnings.push(format!(
                "resumed session {} saved mode '{}' was clamped to 'standard' (set [resume].restore_bypass_modes = true to auto-restore)",
                session_id,
                format_policy_mode(saved_mode)
            ));
            Some(PolicyMode::Standard)
        } else if saved_mode == PolicyMode::BypassApprovals && !overrides.sandbox_enabled {
            warnings.push(format!(
                "resumed session {session_id} saved mode 'bypass-approvals' (--full-auto) requires OS sandbox and was clamped to 'standard'"
            ));
            Some(PolicyMode::Standard)
        } else {
            Some(saved_mode)
        }
    } else {
        None
    };

    Ok(ResumedSessionSettings {
        provider,
        model,
        thinking,
        policy_mode,
        todos: state.todos().to_vec(),
        warnings,
    })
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
        let disable = FileConfig {
            sandbox: Some(false),
            ..FileConfig::default()
        };
        assert!(resolved.security.sandbox_enabled(&disable, &disable));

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

    #[test]
    fn saved_keyless_gateway_and_changed_endpoints_do_not_inherit_secrets() {
        let mut auth = AuthStore::new();
        let url = "https://gateway.invalid/v1";
        auth.insert(
            "gateway",
            crate::auth::StoredCredential::ApiKey {
                key: String::new(),
                base_url: Some(url.to_owned()),
                protocol: Some(WireProtocol::OpenAiChat),
            },
        );
        let mut entry = ModelCatalog::builtin()
            .lookup(Some("openai"), "gpt-6.3-astra")
            .unwrap()
            .clone();
        entry.provider_id = "gateway".into();
        entry.base_url = Some(url.into());
        entry.env_vars = vec!["GATEWAY_API_KEY".into()];
        let lookup = |name: &str| {
            matches!(name, "GATEWAY_API_KEY" | "MEDAL_API_KEY").then(|| "secret".to_owned())
        };
        assert_eq!(
            resolve_api_key_with_source(None, &entry, Some(url), &auth, &lookup),
            (None, ApiKeySource::KeylessLocalGateway)
        );
        entry.base_url = Some("https://other.invalid/v1".into());
        let (key, _) = resolve_api_key_with_source(None, &entry, Some(url), &auth, &|name| {
            (name == "GATEWAY_API_KEY").then(|| "secret".to_owned())
        });
        assert_eq!(key, None);
    }

    #[test]
    fn auth_store_precedence_scoping_explicit_env_and_toml_roundtrip() {
        let mut auth = AuthStore::new();
        auth.insert(
            "anthropic",
            crate::auth::StoredCredential::ApiKey {
                key: "sk-ant-from-auth-1234".to_owned(),
                base_url: None,
                protocol: None,
            },
        );
        auth.insert(
            "local-ollama",
            crate::auth::StoredCredential::ApiKey {
                key: "ollama-token-9999".to_owned(),
                base_url: Some("http://127.0.0.1:11434/v1".to_owned()),
                protocol: Some(WireProtocol::OpenAiChat),
            },
        );

        let catalog = ModelCatalog::builtin();
        let env_map = HashMap::from([
            ("ANTHROPIC_API_KEY", "sk-ant-from-env-old"),
            ("ALT_KEY", "sk-explicit-env"),
        ]);
        let lookup = |k: &str| env_map.get(k).map(|v| (*v).to_owned());

        // 1. auth.json 优先于环境变量
        let cli = Cli::parse_from(["medal", "--model", "claude-sonnet-5-6"]);
        let resolved =
            resolve_config_with_auth(&cli, None, None, &catalog, false, &auth, lookup).unwrap();
        assert_eq!(resolved.api_key.as_deref(), Some("sk-ant-from-auth-1234"));
        assert!(matches!(
            resolved.api_key_source,
            ApiKeySource::AuthFile { .. }
        ));

        // 2. 官方 auth.json 密钥绝不泄露给第三方 --base-url
        let foreign_cli = Cli::parse_from([
            "medal",
            "--model",
            "claude-sonnet-5-6",
            "--base-url",
            "https://untrusted.example/v1",
        ]);
        let foreign =
            resolve_config_with_auth(&foreign_cli, None, None, &catalog, false, &auth, lookup)
                .unwrap();
        assert!(foreign.api_key.is_none());
        assert_eq!(foreign.api_key_source, ApiKeySource::Missing);

        // 3. 显式 api_key_env 严格只查该环境变量，不回退到 auth.json
        let explicit_glob = FileConfig {
            api_key_env: Some("MISSING_CUSTOM_ENV".to_owned()),
            ..FileConfig::default()
        };
        let explicit = resolve_config_with_auth(
            &cli,
            Some(explicit_glob),
            None,
            &catalog,
            false,
            &auth,
            lookup,
        )
        .unwrap();
        assert!(explicit.api_key.is_none());

        // 4. auth.json 中的自定义网关提供 base_url + protocol + key
        let gw_cli = Cli::parse_from([
            "medal",
            "--provider",
            "local-ollama",
            "--model",
            "qwen3-coder",
        ]);
        let gw =
            resolve_config_with_auth(&gw_cli, None, None, &catalog, false, &auth, lookup).unwrap();
        assert_eq!(gw.base_url.as_deref(), Some("http://127.0.0.1:11434/v1"));
        assert_eq!(gw.catalog_entry.protocol, WireProtocol::OpenAiChat);
        assert_eq!(gw.api_key.as_deref(), Some("ollama-token-9999"));

        // 5. FileConfig TOML 原子保存与重读往返
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        let starter = default_starter_config();
        save_toml_file(&cfg_path, &starter).unwrap();
        let (reloaded, err) = load_toml_file_lenient(&cfg_path);
        assert!(err.is_none());
        assert_eq!(
            reloaded.unwrap().model.as_deref(),
            Some("claude-sonnet-5-6")
        );
    }

    #[test]
    fn tui_and_statusbar_toml_roundtrip_comment_preservation_and_cli_precedence() {
        use medal_tui::{
            ContextChartStyle, EffortChartStyle, StatusBarConfig, StatusBarLayout, StatusBarPreset,
            TokenChartStyle,
        };

        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# keep my header comment\nmodel = \"claude-sonnet-5-6\"\n",
        )
        .unwrap();

        let mut sb = StatusBarConfig::from_preset(StatusBarPreset::Rich);
        sb.context_style = ContextChartStyle::Ring;
        sb.effort_style = EffortChartStyle::Bars;
        sb.tokens_style = TokenChartStyle::Bar;

        let next = FileConfig {
            model: Some("claude-sonnet-5-6".to_owned()),
            tui: Some(TuiFileConfig {
                fullscreen: Some(true),
                mouse_scroll: Some(false),
                markdown_line_numbers: Some(false),
                status_bar: Some(sb.clone()),
                ..TuiFileConfig::default()
            }),
            ..FileConfig::default()
        };
        let saved = edit_config_field(&path, "tui", None, &next).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# keep my header comment"));
        let tui = saved.tui.as_ref().unwrap();
        assert_eq!(tui.fullscreen, Some(true));
        assert_eq!(tui.mouse_scroll, Some(false));
        assert_eq!(tui.markdown_line_numbers, Some(false));
        assert_eq!(tui.status_bar.as_ref(), Some(&sb));

        // Partial [tui.status_bar] loads cleanly using serde defaults
        let partial_path = dir.path().join("partial.toml");
        std::fs::write(
            &partial_path,
            "[tui.status_bar]\nlayout = \"two_line\"\ncontext_style = \"dots\"\n",
        )
        .unwrap();
        let partial = load_toml_file(&partial_path).unwrap().unwrap();
        let p_sb = partial.tui.as_ref().unwrap().status_bar.as_ref().unwrap();
        assert_eq!(p_sb.layout, StatusBarLayout::TwoLine);
        assert_eq!(p_sb.context_style, ContextChartStyle::Dots);
        assert!(p_sb.enabled);

        // Legacy [tui.status_bar] containing "help" deserializes cleanly and strips Help
        let legacy_path = dir.path().join("legacy_help.toml");
        std::fs::write(
            &legacy_path,
            "[tui.status_bar]\nright = [\"context\", \"tokens\", \"cost\", \"help\"]\n",
        )
        .unwrap();
        let legacy = load_toml_file(&legacy_path).unwrap().unwrap();
        let legacy_sb = legacy.tui.as_ref().unwrap().status_bar.as_ref().unwrap();
        assert_eq!(legacy_sb.matching_preset(), Some(StatusBarPreset::Balanced));

        // CLI `--fullscreen` overrides global `fullscreen = false`
        let auth = AuthStore::new();
        let catalog = ModelCatalog::builtin();
        let glob_off = FileConfig {
            tui: Some(TuiFileConfig {
                fullscreen: Some(false),
                ..TuiFileConfig::default()
            }),
            ..FileConfig::default()
        };
        let cli_fs = Cli::parse_from(["medal", "--fullscreen"]);
        let resolved = resolve_config_with_auth(
            &cli_fs,
            Some(glob_off),
            None,
            &catalog,
            false,
            &auth,
            |_| None,
        )
        .unwrap();
        assert!(resolved.tui.fullscreen);
    }

    #[test]
    fn resolves_saved_auth_provider_on_cold_start_and_isolates_cli_model_provider() {
        let mut auth = AuthStore::new();
        auth.insert(
            "deepseek",
            crate::auth::StoredCredential::ApiKey {
                key: "sk-deepseek-saved".to_owned(),
                base_url: None,
                protocol: None,
            },
        );
        let catalog = ModelCatalog::builtin();

        // Empty config + saved deepseek key reuses deepseek automatically on cold startup
        let bare_cli = Cli::parse_from(["medal"]);
        let cold =
            resolve_config_with_auth(&bare_cli, None, None, &catalog, false, &auth, |_| None)
                .unwrap();
        assert_eq!(cold.catalog_entry.provider_id, "deepseek");
        assert_eq!(cold.model_id, "deepseek-flash");
        assert_eq!(cold.api_key.as_deref(), Some("sk-deepseek-saved"));
        assert!(matches!(cold.api_key_source, ApiKeySource::AuthFile { .. }));

        // CLI `--model` without `--provider` must not inherit a stale `glob.provider`
        let glob_ds = FileConfig {
            provider: Some("deepseek".to_owned()),
            model: Some("deepseek-flash".to_owned()),
            ..FileConfig::default()
        };
        let cli_openai = Cli::parse_from(["medal", "--model", "gpt-6.3-astra"]);
        let env_map = HashMap::from([("OPENAI_API_KEY", "sk-openai-env")]);
        let switched = resolve_config_with_auth(
            &cli_openai,
            Some(glob_ds),
            None,
            &catalog,
            false,
            &auth,
            |k| env_map.get(k).map(|v| (*v).to_owned()),
        )
        .unwrap();
        assert_eq!(switched.catalog_entry.provider_id, "openai");
        assert_eq!(switched.api_key.as_deref(), Some("sk-openai-env"));
    }

    #[test]
    fn resolves_cli_model_env_provider_auth_skip_and_preserves_tui_comments() {
        let mut auth = AuthStore::new();
        auth.insert(
            "anthropic",
            crate::auth::StoredCredential::ApiKey {
                key: "   ".to_owned(),
                base_url: Some("https://proxy.example/anthropic".to_owned()),
                protocol: Some(WireProtocol::AnthropicMessages),
            },
        );
        let catalog = ModelCatalog::builtin();
        assert_eq!(
            pick_configured_auth_default(
                &auth,
                &catalog,
                &FileConfig::default(),
                &FileConfig::default()
            ),
            None
        );

        let mut custom_glob = FileConfig {
            provider: Some("my-gw".to_owned()),
            model: Some("custom-chat".to_owned()),
            ..FileConfig::default()
        };
        custom_glob.models.insert(
            "custom-chat".to_owned(),
            CustomModelConfig {
                provider: Some("my-gw".to_owned()),
                protocol: Some(WireProtocol::OpenAiChat),
                base_url: Some("https://gw.example/v1".to_owned()),
                ..CustomModelConfig::default()
            },
        );
        let cli_model = Cli::parse_from(["medal", "--model", "custom-chat"]);
        let resolved_custom = resolve_config_with_auth(
            &cli_model,
            Some(custom_glob),
            None,
            &catalog,
            false,
            &auth,
            |_| None,
        )
        .unwrap();
        assert_eq!(resolved_custom.catalog_entry.provider_id, "my-gw");
        assert_eq!(resolved_custom.model_id, "custom-chat");

        let glob_ds = FileConfig {
            provider: Some("deepseek".to_owned()),
            model: Some("deepseek-reasoner".to_owned()),
            ..FileConfig::default()
        };
        let env_map = HashMap::from([
            ("MEDAL_PROVIDER", "deepseek"),
            ("DEEPSEEK_API_KEY", "sk-ds-env"),
        ]);
        let bare_cli = Cli::parse_from(["medal"]);
        let env_ds = resolve_config_with_auth(
            &bare_cli,
            Some(glob_ds),
            None,
            &catalog,
            false,
            &AuthStore::default(),
            |k| env_map.get(k).map(|v| (*v).to_owned()),
        )
        .unwrap();
        assert_eq!(env_ds.catalog_entry.provider_id, "deepseek");
        assert_eq!(env_ds.model_id, "deepseek-reasoner");

        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[tui]\n# keep sibling tui comment\nmouse_scroll = true\n",
        )
        .unwrap();
        let next = FileConfig {
            tui: Some(TuiFileConfig {
                fullscreen: Some(true),
                ..TuiFileConfig::default()
            }),
            ..FileConfig::default()
        };
        edit_config_field(&path, "tui", Some("fullscreen"), &next).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.contains("# keep sibling tui comment"));
        assert!(raw.contains("mouse_scroll = true"));
        assert!(raw.contains("fullscreen = true"));
    }

    #[test]
    fn keyless_lan_gateway_builds_provider_while_keyless_openrouter_default_is_rejected() {
        let catalog = ModelCatalog::builtin();
        let cli_lan = Cli::parse_from([
            "medal",
            "--provider",
            "openai",
            "--model",
            "gpt-6.3-astra",
            "--base-url",
            "http://192.168.1.50:11434/v1",
        ]);
        let resolved_lan = resolve_config_with_auth(
            &cli_lan,
            None,
            None,
            &catalog,
            false,
            &AuthStore::default(),
            |_| None,
        )
        .unwrap();
        assert_eq!(
            resolved_lan.api_key_source,
            ApiKeySource::KeylessLocalGateway
        );
        assert!(
            crate::wiring::build_provider(&resolved_lan).is_ok(),
            "keyless custom LAN gateway must build provider"
        );

        let cli_spoofed = Cli::parse_from([
            "medal",
            "--provider",
            "openai",
            "--model",
            "gpt-6.3-astra",
            "--base-url",
            "https://api.openai.com/v1",
        ]);
        let resolved_official = resolve_config_with_auth(
            &cli_spoofed,
            None,
            None,
            &catalog,
            false,
            &AuthStore::default(),
            |_| None,
        )
        .unwrap();
        assert_eq!(resolved_official.api_key_source, ApiKeySource::Missing);
        assert!(
            crate::wiring::build_provider(&resolved_official).is_err(),
            "official endpoint without API key must fail to build provider"
        );
    }

    #[test]
    fn resolves_native_gemini_ollama_and_bedrock_credentials() {
        let catalog = ModelCatalog::builtin();

        // 1. Gemini 模型自动推断 google 提供商与 GEMINI_API_KEY
        let cli_gem = Cli::parse_from(["medal", "--model", "gemini-2.5-pro"]);
        let resolved_gem = resolve_config_with_auth(
            &cli_gem,
            None,
            None,
            &catalog,
            false,
            &AuthStore::default(),
            |name| (name == "GEMINI_API_KEY").then(|| "AIza-test-gemini-key-12345".to_owned()),
        )
        .unwrap();
        assert_eq!(
            resolved_gem.catalog_entry.protocol,
            WireProtocol::GoogleGemini
        );
        assert!(matches!(
            resolved_gem.api_key_source,
            ApiKeySource::EnvVar { ref var_name, .. } if var_name == "GEMINI_API_KEY"
        ));

        // 2. 原生 Ollama 默认无需 API Key 即可构建
        let cli_ollama = Cli::parse_from(["medal", "--provider", "ollama", "--model", "qwen3:32b"]);
        let resolved_ollama = resolve_config_with_auth(
            &cli_ollama,
            None,
            None,
            &catalog,
            false,
            &AuthStore::default(),
            |_| None,
        )
        .unwrap();
        assert_eq!(
            resolved_ollama.catalog_entry.protocol,
            WireProtocol::OllamaNative
        );
        assert_eq!(
            resolved_ollama.api_key_source,
            ApiKeySource::KeylessLocalGateway
        );
        assert!(crate::wiring::build_provider(&resolved_ollama).is_ok());

        // 3. AWS Bedrock 识别 AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY
        let cli_br = Cli::parse_from([
            "medal",
            "--provider",
            "bedrock",
            "--model",
            "anthropic.claude-3-7-sonnet-20250219-v1:0",
        ]);
        let resolved_br = resolve_config_with_auth(
            &cli_br,
            None,
            None,
            &catalog,
            false,
            &AuthStore::default(),
            |name| match name {
                "AWS_ACCESS_KEY_ID" => Some("AKIAIOSFODNN7EXAMPLE".to_owned()),
                "AWS_SECRET_ACCESS_KEY" => Some("wJalrXUtnFEMI/K7MDENG/bPxRfiCY".to_owned()),
                _ => None,
            },
        )
        .unwrap();
        assert_eq!(resolved_br.catalog_entry.protocol, WireProtocol::AwsBedrock);
        assert!(matches!(
            resolved_br.api_key_source,
            ApiKeySource::EnvVar { ref var_name, .. } if var_name == "AWS_ACCESS_KEY_ID"
        ));
    }

    #[test]
    fn debug_impl_redacts_api_key_sensitive_headers_and_proxy_credentials() {
        let cli = Cli::parse_from(["medal", "--model", "claude-sonnet-5-6"]);
        let mut glob = FileConfig {
            proxy_url: Some(
                "http://alice:super-secret-proxy-pass@proxy.corp.local:8080".to_owned(),
            ),
            ..FileConfig::default()
        };
        glob.extra_headers.insert(
            "Authorization".to_owned(),
            "Bearer top-secret-header-token".to_owned(),
        );
        glob.extra_headers
            .insert("X-Tenant-Id".to_owned(), "team-platform".to_owned());

        let env_map = HashMap::from([("ANTHROPIC_API_KEY", "sk-ant-live-secret-999999")]);
        let resolved = resolve_config(
            &cli,
            Some(glob.clone()),
            None,
            &ModelCatalog::builtin(),
            false,
            |k| env_map.get(k).map(|v| (*v).to_owned()),
        )
        .unwrap();

        let dbg_resolved = format!("{resolved:?}");
        assert!(!dbg_resolved.contains("sk-ant-live-secret-999999"));
        assert!(!dbg_resolved.contains("top-secret-header-token"));
        assert!(!dbg_resolved.contains("super-secret-proxy-pass"));
        assert!(dbg_resolved.contains("<redacted>"));
        assert!(dbg_resolved.contains("team-platform"));

        let dbg_file = format!("{glob:?}");
        assert!(!dbg_file.contains("top-secret-header-token"));
        assert!(!dbg_file.contains("super-secret-proxy-pass"));

        // When api_key is absent, Debug prints None (not <redacted>)
        let keyless =
            resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |_| None).unwrap();
        let dbg_keyless = format!("{keyless:?}");
        assert!(dbg_keyless.contains("api_key: None"));
    }

    #[test]
    fn detects_unknown_config_keys_and_surfaces_in_resolved_config() {
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            r##"
model = "claude-sonnet-5-6"
max_turns = 20

[tui]
live_thinking = true

[tui.theme]
preset = "dark"
bogus_color = "#ff00ff"

[sandbox_policy]
unknown_sbx_opt = true

[models."my-model"]
protocol = "open_ai_chat"
extra_bad_field = 123
"##,
        )
        .unwrap();

        let loaded = load_toml_file(&cfg_path).unwrap().unwrap();
        assert!(
            loaded
                .unknown_key_warnings
                .iter()
                .any(|w| w.contains("max_turns") && w.contains("max_turn_steps"))
        );
        assert!(
            loaded
                .unknown_key_warnings
                .iter()
                .any(|w| w.contains("tui.live_thinking"))
        );
        assert!(
            loaded
                .unknown_key_warnings
                .iter()
                .any(|w| w.contains("tui.theme.bogus_color"))
        );
        assert!(
            loaded
                .unknown_key_warnings
                .iter()
                .any(|w| w.contains("sandbox_policy.unknown_sbx_opt"))
        );
        assert!(
            loaded
                .unknown_key_warnings
                .iter()
                .any(|w| w.contains("models.my-model.extra_bad_field"))
        );

        let cli = Cli::parse_from(["medal"]);
        let resolved = resolve_config(
            &cli,
            Some(loaded),
            None,
            &ModelCatalog::builtin(),
            false,
            |_| None,
        )
        .unwrap();
        assert_eq!(resolved.config_warnings.len(), 5);
    }

    #[test]
    fn merges_enterprise_network_config_and_builds_http_client_config() {
        let raw = r#"
model = "corp-llm"
api_version = "2023-06-01"
ca_cert_path = "/etc/ssl/corp-ca.pem"
proxy_url = "http://proxy.internal:3128"
connect_timeout_secs = 30
idle_timeout_secs = 300
request_timeout_secs = 900

[extra_headers]
X-Corp-Env = "prod"
X-Override = "from-global"

[models."corp-llm"]
protocol = "open_ai_chat"
base_url = "https://llm.internal/v1"
idle_timeout_secs = 600

[models."corp-llm".extra_headers]
X-Override = "from-model"
X-Model-Tag = "v2"
"#;
        let parsed: FileConfig = toml::from_str(raw).unwrap();
        let cli = Cli::parse_from(["medal"]);
        let resolved = resolve_config(
            &cli,
            Some(parsed),
            None,
            &ModelCatalog::builtin(),
            false,
            |_| None,
        )
        .unwrap();

        let http = resolved.http_client_config();
        assert_eq!(http.connect_timeout, Duration::from_secs(30));
        assert_eq!(http.idle_timeout, Duration::from_secs(600));
        assert_eq!(http.request_timeout, Some(Duration::from_secs(900)));
        assert_eq!(http.api_version.as_deref(), Some("2023-06-01"));
        assert_eq!(
            http.ca_cert_path.as_deref(),
            Some(Path::new("/etc/ssl/corp-ca.pem"))
        );
        assert_eq!(
            http.proxy_url.as_deref(),
            Some("http://proxy.internal:3128")
        );
        assert_eq!(
            http.extra_headers.get("X-Corp-Env").map(String::as_str),
            Some("prod")
        );
        assert_eq!(
            http.extra_headers.get("X-Override").map(String::as_str),
            Some("from-model")
        );
        assert_eq!(
            http.extra_headers.get("X-Model-Tag").map(String::as_str),
            Some("v2")
        );
    }

    #[test]
    fn tui_theme_and_show_live_thinking_parse_and_persist_preserving_comments() {
        let dir = tempdir().unwrap();
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(
            &cfg_path,
            "# user comment\n[tui]\nfullscreen = false\n[tui.theme]\npreset = \"light\"\naccent = \"#112233\"\n",
        )
        .unwrap();

        let loaded = load_toml_file(&cfg_path).unwrap().unwrap();
        assert_eq!(loaded.unknown_key_warnings, Vec::<String>::new());
        let cli = Cli::parse_from(["medal"]);
        let resolved = resolve_config(
            &cli,
            Some(loaded),
            None,
            &ModelCatalog::builtin(),
            false,
            |_| None,
        )
        .unwrap();
        assert_eq!(resolved.tui_theme.preset, medal_tui::ThemePreset::Light);
        assert_eq!(resolved.tui_theme.accent.as_deref(), Some("#112233"));
        assert!(!resolved.show_live_thinking);

        let updated = persist_tui_setting_show_live_thinking(&cfg_path, true).unwrap();
        assert_eq!(
            updated.tui.as_ref().and_then(|t| t.show_live_thinking),
            Some(true)
        );
        let raw_after = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(raw_after.contains("# user comment"));
        assert!(raw_after.contains("show_live_thinking = true"));
        assert!(raw_after.contains("preset = \"light\""));
    }

    #[test]
    fn project_config_trust_loader_persists_digest_and_invalidates_on_edit() {
        let dir = tempdir().unwrap();
        let home = dir.path().join("home");
        let ws = dir.path().join("workspace");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        let proj_path = ws.join(".medal.toml");
        std::fs::write(&proj_path, "model = \"deepseek-flash\"\n").unwrap();

        // Untrusted initially
        let (cfg0, trusted0) = load_project_config_with_trust(&ws, &home, false, true).unwrap();
        assert!(cfg0.is_none());
        assert!(!trusted0);

        // Explicit trust records SHA-256 digest
        let (cfg1, trusted1) = load_project_config_with_trust(&ws, &home, true, true).unwrap();
        assert!(trusted1);
        assert_eq!(cfg1.unwrap().model.as_deref(), Some("deepseek-flash"));

        // Subsequent run without flag auto-trusts while SHA-256 matches
        let (cfg2, trusted2) = load_project_config_with_trust(&ws, &home, false, true).unwrap();
        assert!(trusted2);
        assert_eq!(cfg2.unwrap().model.as_deref(), Some("deepseek-flash"));

        // Editing .medal.toml invalidates trust immediately
        std::fs::write(&proj_path, "model = \"deepseek-flash\"\nsandbox = false\n").unwrap();
        let (cfg3, trusted3) = load_project_config_with_trust(&ws, &home, false, true).unwrap();
        assert!(cfg3.is_none());
        assert!(!trusted3);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn resume_guardrail_and_tui_expand_config_parse_with_zero_unknown_key_warnings() {
        let raw = r"
max_turn_steps = 0
max_subagent_steps = 0
max_turn_duration_secs = 0
subagent_timeout_secs = 0
max_provider_retries = 7
max_token_continuations = 4
max_todo_closure_nudges = 3
doom_loop_warn_threshold = 2
doom_loop_break_threshold = 6
max_consecutive_error_steps = 10
synthesize_on_max_steps = false
strict_read_before_edit = false

[resume]
restore_model = true
restore_effort = false
restore_mode = true
restore_bypass_modes = false

[tui.expand]
peek_command_lines = 12
peek_output_lines = 30
peek_output_step = 40
peek_output_max_lines = 160
";
        let warnings = detect_unknown_config_keys(raw, "config.toml");
        assert!(
            warnings.is_empty(),
            "expected zero unknown-key warnings, got: {warnings:?}"
        );

        let parsed: FileConfig = toml::from_str(raw).unwrap();
        let cli = Cli::parse_from(["medal"]);
        let resolved = resolve_config(
            &cli,
            Some(parsed),
            None,
            &ModelCatalog::builtin(),
            false,
            |_| None,
        )
        .unwrap();

        assert_eq!(resolved.max_turn_steps, None);
        assert_eq!(resolved.max_subagent_steps, None);
        assert_eq!(resolved.max_turn_duration_secs, None);
        assert_eq!(resolved.subagent_timeout_secs, None);
        assert_eq!(resolved.max_provider_retries, 7);
        assert_eq!(resolved.max_token_continuations, 4);
        assert_eq!(resolved.max_todo_closure_nudges, 3);
        assert_eq!(resolved.doom_loop_warn_threshold, 2);
        assert_eq!(resolved.doom_loop_break_threshold, 6);
        assert_eq!(resolved.max_consecutive_error_steps, 10);
        assert!(!resolved.synthesize_on_max_steps);
        assert!(!resolved.strict_read_before_edit);
        assert!(resolved.resume.restore_model);
        assert!(!resolved.resume.restore_effort);
        assert!(resolved.resume.restore_mode);
        assert!(!resolved.resume.restore_bypass_modes);
        assert_eq!(resolved.tui_expand.peek_command_lines, 12);
        assert_eq!(resolved.tui_expand.peek_output_lines, 30);
        assert_eq!(resolved.tui_expand.peek_output_step, 40);
        assert_eq!(resolved.tui_expand.peek_output_max_lines, 160);

        // Verify defaults when omitted + CLI --max-turn-steps 0 override + --effort off
        let default_cli = Cli::parse_from(["medal", "--effort", "off"]);
        let default_resolved = resolve_config(
            &default_cli,
            None,
            None,
            &ModelCatalog::builtin(),
            false,
            |_| None,
        )
        .unwrap();
        assert_eq!(default_resolved.max_turn_steps, None);
        assert_eq!(default_resolved.max_subagent_steps, None);
        assert_eq!(default_resolved.max_turn_duration_secs, None);
        assert_eq!(default_resolved.subagent_timeout_secs, Some(600));
        assert_eq!(default_resolved.max_provider_retries, 5);
        assert_eq!(default_resolved.max_token_continuations, 3);
        assert_eq!(default_resolved.max_todo_closure_nudges, 2);
        assert_eq!(default_resolved.doom_loop_warn_threshold, 3);
        assert_eq!(default_resolved.doom_loop_break_threshold, 5);
        assert_eq!(default_resolved.max_consecutive_error_steps, 8);
        assert!(default_resolved.synthesize_on_max_steps);
        assert!(default_resolved.strict_read_before_edit);
        assert_eq!(default_resolved.resume, ResumeConfig::default());
        assert_eq!(default_resolved.thinking, ThinkingConfig::disabled());
        assert!(default_resolved.explicit_cli_effort);
        assert_eq!(default_resolved.max_tokens, 32_768);

        // CLI --max-turn-steps 0 overrides positive file config to unlimited (None)
        let cli_zero = Cli::parse_from(["medal", "--max-turn-steps", "0"]);
        let glob_capped = FileConfig {
            max_turn_steps: Some(15),
            ..FileConfig::default()
        };
        let zero_resolved = resolve_config(
            &cli_zero,
            Some(glob_capped),
            None,
            &ModelCatalog::builtin(),
            false,
            |_| None,
        )
        .unwrap();
        assert_eq!(zero_resolved.max_turn_steps, None);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn resolve_resumed_session_settings_precedence_fork_and_bypass_modes() {
        use medal_protocol::{EntryPayload, TodoStatus};

        let sid = SessionId::new();
        let e1 = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/tmp/ws".to_owned()),
                thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::High)),
                policy_mode: Some(PolicyMode::AutoEdit),
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            2_000,
            EntryPayload::TodoListUpdated {
                items: vec![TodoItem {
                    id: "t1".to_owned(),
                    content: "early task".to_owned(),
                    status: TodoStatus::InProgress,
                }],
            },
        );
        let e3 = SessionEntry::new(
            Some(e2.id),
            3_000,
            EntryPayload::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "gpt-6.3-astra".to_owned(),
                provider: Some("openai".to_owned()),
            },
        );
        let e4 = SessionEntry::new(
            Some(e3.id),
            4_000,
            EntryPayload::ThinkingChanged {
                thinking: ThinkingConfig::disabled(),
            },
        );
        let e5 = SessionEntry::new(
            Some(e4.id),
            5_000,
            EntryPayload::PolicyModeChanged {
                previous: PolicyMode::AutoEdit,
                current: PolicyMode::BypassApprovals,
            },
        );
        let entries = vec![e1.clone(), e2.clone(), e3, e4, e5];

        // 1. Default [resume] auto-restores model, provider, disabled thinking, and BypassApprovals
        let full = resolve_resumed_session_settings(
            sid,
            entries.clone(),
            None,
            &ResumeConfig::default(),
            ResumeCliOverrides::default(),
        )
        .unwrap();
        assert_eq!(full.provider.as_deref(), Some("openai"));
        assert_eq!(full.model.as_deref(), Some("gpt-6.3-astra"));
        assert_eq!(full.thinking, Some(ThinkingConfig::disabled()));
        assert_eq!(full.policy_mode, Some(PolicyMode::BypassApprovals));
        assert_eq!(full.todos.len(), 1);
        assert_eq!(full.warnings, Vec::<String>::new());

        // 2. restore_bypass_modes = false clamps BypassApprovals -> Standard with warning
        let clamped_cfg = ResumeConfig {
            restore_bypass_modes: false,
            ..ResumeConfig::default()
        };
        let clamped = resolve_resumed_session_settings(
            sid,
            entries.clone(),
            None,
            &clamped_cfg,
            ResumeCliOverrides::default(),
        )
        .unwrap();
        assert_eq!(clamped.policy_mode, Some(PolicyMode::Standard));
        assert_eq!(clamped.warnings.len(), 1);
        assert!(clamped.warnings[0].contains("clamped"));

        // 3. --sandbox read-only forces Plan regardless of saved mode
        let ro = resolve_resumed_session_settings(
            sid,
            entries.clone(),
            None,
            &ResumeConfig::default(),
            ResumeCliOverrides {
                read_only: true,
                ..ResumeCliOverrides::default()
            },
        )
        .unwrap();
        assert_eq!(ro.policy_mode, Some(PolicyMode::Plan));

        // 4. Explicit CLI overrides suppress restored model/effort/mode
        let explicit = resolve_resumed_session_settings(
            sid,
            entries.clone(),
            None,
            &ResumeConfig::default(),
            ResumeCliOverrides {
                read_only: false,
                sandbox_enabled: true,
                explicit_model: true,
                explicit_provider: false,
                explicit_effort: true,
                explicit_mode: true,
            },
        )
        .unwrap();
        assert_eq!(explicit.provider, None);
        assert_eq!(explicit.model, None);
        assert_eq!(explicit.thinking, None);
        assert_eq!(explicit.policy_mode, None);

        // 5. H1: BypassApprovals clamps to Standard when sandbox_enabled == false, restores when true
        let no_sandbox = resolve_resumed_session_settings(
            sid,
            entries.clone(),
            None,
            &ResumeConfig::default(),
            ResumeCliOverrides {
                sandbox_enabled: false,
                ..ResumeCliOverrides::default()
            },
        )
        .unwrap();
        assert_eq!(no_sandbox.policy_mode, Some(PolicyMode::Standard));
        assert_eq!(no_sandbox.warnings.len(), 1);
        assert!(no_sandbox.warnings[0].contains("OS sandbox"));

        // 6. Forking to e2 reads pre-e3 model/provider/thinking/policy_mode
        let forked = resolve_resumed_session_settings(
            sid,
            entries,
            Some(e2.id),
            &ResumeConfig::default(),
            ResumeCliOverrides::default(),
        )
        .unwrap();
        assert_eq!(forked.provider.as_deref(), Some("anthropic"));
        assert_eq!(forked.model.as_deref(), Some("claude-sonnet-5-6"));
        assert_eq!(
            forked.thinking,
            Some(ThinkingConfig::adaptive(ReasoningEffort::High))
        );
        assert_eq!(forked.policy_mode, Some(PolicyMode::AutoEdit));
        assert_eq!(forked.todos.len(), 1);
    }

    #[test]
    fn env_model_and_provider_set_new_session_defaults_without_blocking_resume() {
        let catalog = ModelCatalog::builtin();
        let cli = Cli::parse_from(["medal", "--no-sandbox"]);
        let glob = FileConfig {
            provider: Some("anthropic".to_owned()),
            model: Some("claude-sonnet-5-6".to_owned()),
            ..FileConfig::default()
        };
        let env_map = HashMap::from([
            ("MEDAL_PROVIDER", "deepseek"),
            ("MEDAL_MODEL", "deepseek-flash"),
            ("DEEPSEEK_API_KEY", "sk-ds-env"),
        ]);
        let resolved = resolve_config_with_auth(
            &cli,
            Some(glob),
            None,
            &catalog,
            false,
            &AuthStore::default(),
            |k| env_map.get(k).map(|v| (*v).to_owned()),
        )
        .unwrap();

        // MEDAL_PROVIDER / MEDAL_MODEL override config.toml for new sessions
        assert_eq!(resolved.catalog_entry.provider_id, "deepseek");
        assert_eq!(resolved.model_id, "deepseek-flash");
        // But they do NOT set explicit_cli_model / explicit_cli_provider, so --resume still restores saved session model/provider!
        assert!(!resolved.explicit_cli_model);
        assert!(!resolved.explicit_cli_provider);

        let sid = SessionId::new();
        let root = SessionEntry::new(
            None,
            1_000,
            medal_protocol::EntryPayload::SessionCreated {
                model: "gpt-6.3-astra".to_owned(),
                provider: Some("openai".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let resumed = resolve_resumed_session_settings(
            sid,
            vec![root],
            None,
            &resolved.resume,
            ResumeCliOverrides {
                read_only: resolved.read_only,
                sandbox_enabled: resolved.sandbox_enabled,
                explicit_model: resolved.explicit_cli_model,
                explicit_provider: resolved.explicit_cli_provider,
                explicit_effort: resolved.explicit_cli_effort,
                explicit_mode: resolved.explicit_cli_mode,
            },
        )
        .unwrap();
        assert_eq!(resumed.provider.as_deref(), Some("openai"));
        assert_eq!(resumed.model.as_deref(), Some("gpt-6.3-astra"));
    }
}
