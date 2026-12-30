//! 四级配置加载、合并与优先级解析（`CLI > 项目 .medal.toml > 全局 ~/.medal/config.toml > 模型目录/内置默认`）。

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use medal_core::{CacheTtl, ContextBudget, PolicyRule, ReasoningEffort, ThinkingConfig};
use medal_protocol::PolicyMode;
#[cfg(test)]
use medal_protocol::{SessionEntry, SessionId, TodoItem};
use medal_provider::{CatalogModelEntry, HttpClientConfig, ModelCatalog, WireProtocol};
use serde::{Deserialize, Serialize};

use crate::auth::{AuthStore, normalize_provider_id};
use crate::catalog_cache::{default_catalog_cache_path, default_medal_home, default_session_dir};
use crate::cli::{Cli, SandboxModeArg};
use crate::error::CliError;
use crate::memory::{MemoryFile, compose_system_prompt, discover_memory_files};
pub use crate::prompt::DEFAULT_SYSTEM_PROMPT;
use crate::prompt::compose_default_base_prompt;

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

pub use medal_app::resume::{ResumeConfig, ResumeFileConfig};
pub use medal_app::sandbox::{SandboxPolicyConfig, SandboxPreferences};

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

pub use medal_app::credentials::ApiKeySource;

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

mod keys;
pub use keys::detect_unknown_config_keys;

mod files;
pub(crate) use files::{edit_config_field, edit_config_fields};
pub use files::{
    load_project_config_with_trust, load_toml_file, load_toml_file_lenient,
    persist_tui_setting_show_live_thinking, persist_tui_theme, save_toml_file,
};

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

pub use medal_app::settings::{parse_effort, parse_policy_mode, parse_thinking_spec};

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
    let thinking = medal_app::settings::model_thinking(
        &entry.model_id,
        entry.capabilities.supports_thinking,
        explicit_effort,
    );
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

pub(crate) fn credential_target(
    entry: &CatalogModelEntry,
) -> medal_app::credentials::CredentialTarget<'_> {
    let endpoint = entry.base_url.as_deref();
    medal_app::credentials::CredentialTarget {
        provider_id: &entry.provider_id,
        protocol: entry.protocol,
        base_url: endpoint,
        env_vars: &entry.env_vars,
        local_or_lan: endpoint
            .is_some_and(|url| medal_provider::is_local_or_lan_base_url(url.trim_end_matches('/'))),
    }
}

pub(crate) fn resolve_api_key_with_source(
    configured_env: Option<&str>,
    entry: &CatalogModelEntry,
    catalog_default_base: Option<&str>,
    auth: &AuthStore,
    env_lookup: &impl Fn(&str) -> Option<String>,
) -> (Option<String>, ApiKeySource) {
    let target = credential_target(entry);
    medal_app::credentials::resolve_api_key_with_source(
        configured_env,
        target,
        catalog_default_base,
        auth,
        env_lookup,
    )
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

pub use medal_app::resume::{
    ResumeCliOverrides, ResumedSessionSettings, resolve_resumed_session_settings,
};

#[cfg(test)]
mod tests;
