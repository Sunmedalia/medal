//! 配置文件与运行时解析配置的核心数据结构、脱敏 `Debug` 实现与路径默认值。

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use medal_core::{CacheTtl, ContextBudget, PolicyRule, ThinkingConfig};
use medal_protocol::PolicyMode;
use medal_provider::{CatalogModelEntry, HttpClientConfig, WireProtocol};
use serde::{Deserialize, Serialize};

use crate::catalog_cache::{default_medal_home, default_session_dir};
use crate::error::CliError;
use crate::memory::MemoryFile;
use crate::skills::Skill;
use crate::{LaunchOptions, SandboxMode};

use super::{
    ApiKeySource, ResumeConfig, ResumeFileConfig, SandboxPolicyConfig, SandboxPreferences,
    parse_policy_mode,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<crate::reviewer::ApprovalConfig>,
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
    /// 默认策略模式（支持 `"standard"` / `"plan"` / `"auto-edit"` / `"auto"` / `"yolo"`，兼容历史旧名）。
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
    /// 是否自动发现跨生态 Agent Skills（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load_skills: Option<bool>,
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
            .field("approval", &self.approval.as_ref().map(|a| &a.provider))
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
            .field("load_skills", &self.load_skills)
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
    pub status_bar: Option<medal_protocol::preferences::StatusBarConfig>,
    /// 自定义终端语义配色主题配置（`[tui.theme]`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<medal_protocol::preferences::ThemeConfig>,
    /// 渐进式工具命令/输出展开行数配置（`[tui.expand]`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expand: Option<medal_protocol::preferences::ExpandConfig>,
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
    pub status_bar: medal_protocol::preferences::StatusBarConfig,
    /// 当前生效的终端配色主题配置。
    pub theme: medal_protocol::preferences::ThemeConfig,
    /// 当前生效的工具命令/输出渐进式展开配置。
    pub expand: medal_protocol::preferences::ExpandConfig,
}

impl Default for TuiPreferences {
    fn default() -> Self {
        Self {
            fullscreen: false,
            mouse_scroll: true,
            markdown_line_numbers: true,
            show_live_thinking: false,
            status_bar: medal_protocol::preferences::StatusBarConfig::default(),
            theme: medal_protocol::preferences::ThemeConfig::default(),
            expand: medal_protocol::preferences::ExpandConfig::default(),
        }
    }
}

impl TuiPreferences {
    /// 按 `CLI > 项目 .medal.toml > 全局 config.toml > 默认值` 合并 `[tui]` 偏好。
    pub fn merge(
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
    pub fn matches_provider(&self, selected: Option<&str>) -> bool {
        match (selected, self.provider.as_deref()) {
            (Some(selected), Some(configured)) => selected.eq_ignore_ascii_case(configured.trim()),
            _ => true,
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
    pub approval: crate::reviewer::ApprovalConfig,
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
    /// 是否启用跨生态 Agent Skills 发现。
    pub load_skills: bool,
    /// 已发现的用户与项目 Agent Skills 清单。
    pub skills: Vec<Skill>,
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
    pub security: SecurityOverrides,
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
    /// 本次启动是否通过 CLI 显式指定了 `--approver`。
    pub explicit_cli_approver: Option<String>,
    /// 是否启用 OS 级沙箱。
    pub sandbox_enabled: bool,
    /// 合并后的 OS 沙箱细粒度加固与实用化偏好设置。
    pub sandbox_prefs: SandboxPreferences,
    /// 是否输出 ANSI 彩色样式。
    pub use_color: bool,
    /// 合并后的 TUI 全屏、滚动、行号、主题、展开与状态栏偏好设置。
    pub tui: TuiPreferences,
    /// 生效的 `[tui.theme]` 配色主题配置（与 `tui.theme` 同步）。
    pub tui_theme: medal_protocol::preferences::ThemeConfig,
    /// 生效的 `[tui.expand]` 工具渐进展开配置（与 `tui.expand` 同步）。
    pub tui_expand: medal_protocol::preferences::ExpandConfig,
    /// 是否默认展开实时思考预览（与 `tui.show_live_thinking` 同步）。
    pub show_live_thinking: bool,
    /// 解析全局/项目 `config.toml` 时捕获的未知字段或拼写告警列表。
    pub config_warnings: Vec<String>,
}

impl ResolvedConfig {
    /// 返回位于工作区根目录之外的已发现 Skill 物理目录（供沙箱注册为只读白名单，避免覆盖工作区写权限）。
    pub fn external_skill_roots(&self) -> Vec<PathBuf> {
        if !self.load_skills {
            return Vec::new();
        }
        let canon_ws = std::fs::canonicalize(&self.workspace_root)
            .unwrap_or_else(|_| self.workspace_root.clone());
        let mut roots = Vec::new();
        for skill in &self.skills {
            if skill.builtin_content.is_some() {
                continue;
            }
            if !skill.dir.starts_with(&canon_ws)
                && !canon_ws.starts_with(&skill.dir)
                && skill.dir.is_dir()
                && !roots.contains(&skill.dir)
            {
                roots.push(skill.dir.clone());
            }
        }
        roots
    }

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
            .field("approval", &self.approval.provider)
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
            .field("load_skills", &self.load_skills)
            .field("skills", &self.skills)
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
            .field("explicit_cli_approver", &self.explicit_cli_approver)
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

pub fn resolve_session_dir(
    cli: &LaunchOptions,
    global: Option<&FileConfig>,
    project: Option<&FileConfig>,
) -> PathBuf {
    cli.session_dir
        .clone()
        .or_else(|| project.and_then(|cfg| cfg.session_dir.clone()))
        .or_else(|| global.and_then(|cfg| cfg.session_dir.clone()))
        .unwrap_or_else(default_session_dir)
}

#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)]
pub struct SecurityOverrides {
    pub sandbox: Option<bool>,
    mode: Option<PolicyMode>,
    pub fullscreen: bool,
    pub no_skills: bool,
    cli_max_turn_steps: Option<usize>,
}

impl SecurityOverrides {
    pub(super) fn from_cli(cli: &LaunchOptions) -> Self {
        let sandbox =
            if cli.no_sandbox || matches!(cli.sandbox, Some(SandboxMode::DangerFullAccess)) {
                Some(false)
            } else if cli.full_auto || cli.sandbox.is_some() {
                Some(true)
            } else {
                None
            };
        let mode = if matches!(cli.sandbox, Some(SandboxMode::ReadOnly)) {
            Some(PolicyMode::Plan)
        } else if cli.yolo {
            Some(PolicyMode::Yolo)
        } else {
            cli.mode
                .or_else(|| cli.full_auto.then_some(PolicyMode::BypassApprovals))
        };
        Self {
            sandbox,
            mode,
            fullscreen: cli.fullscreen,
            no_skills: cli.no_skills,
            cli_max_turn_steps: cli.max_turns,
        }
    }

    pub fn sandbox_enabled(self, proj: &FileConfig, glob: &FileConfig) -> bool {
        self.sandbox
            .or(proj.sandbox)
            .or(glob.sandbox)
            .unwrap_or(true)
    }

    pub fn max_turn_steps(self, proj: &FileConfig, glob: &FileConfig) -> Option<usize> {
        self.cli_max_turn_steps
            .or(proj.max_turn_steps)
            .or(glob.max_turn_steps)
            .filter(|&n| n > 0)
    }

    pub fn policy(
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
