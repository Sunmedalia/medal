//! 原生 Anthropic Messages API（`/v1/messages`）流式适配器，完整对齐 2026-10-21 协议规范。
//!
//! # 协议细节与代际兼容处理
//! - **现代协议（默认 `2026-10-21` + Claude 5.6）**：使用 `Authorization: Bearer` 鉴权、
//!   `thinking: { "type": "adaptive", "display": ... }` 与顶层 `output_config.effort`
//!   控制五档推理深度，并严格省略已移除的 `temperature` 字段避免触发 HTTP 400；
//! - **经典兼容（`2023-06-01` 与 DeepSeek Anthropic 兼容端点）**：支持 `x-api-key`、
//!   `thinking: { "type": "enabled", "budget_tokens": ... }`，以及可选回传无签名 `thinking` 块；
//! - **Prompt Cache 断点与 TTL 优化**：支持 `Standard`（5m）与 `Extended`（`ttl: "1h"`）断点；
//! - **连续 `"user"` 消息自动合并**与 **完整 7 种 `stop_reason`**（含 `refusal`、`pause_turn`、
//!   以及将 `model_context_window_exceeded` 映射为 [`ProviderError::ContextOverflow`] 触发自动压缩重试）。

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    BoxStream, CacheTtl, CoreError, ModelProvider, ModelRequest, ModelStreamEvent,
    ProviderCapabilities, ProviderError, ReasoningEffort, ThinkingMode,
};
use medal_protocol::{ContentBlock, Role, StopReason, TokenUsage, ToolCallId};
use serde_json::{Value, json};

use crate::http::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_SSE_IDLE_TIMEOUT, HttpClientConfig, MAX_ERROR_BODY_BYTES,
    apply_safe_extra_headers, build_http_client_for_url_with_config, classify_http_error,
    classify_stream_error, drive_sse_stream_with_options, looks_like_context_overflow,
    map_reqwest_error, normalize_tool_use_input, read_bounded_text_lossy, redact_headers_for_debug,
    redact_url_for_debug, render_tool_output_text, resolve_media_to_base64,
};

/// Anthropic 请求鉴权头传输方式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AnthropicAuth {
    /// 2026-10-21 新版默认鉴权方式：`Authorization: Bearer <token>`。
    #[default]
    Bearer,
    /// 传统鉴权方式：`x-api-key: <token>`（适用于 `2023-06-01` 或老旧网关）。
    ApiKeyHeader,
}

/// [`AnthropicProvider`] 连接配置与协议方言开关（自定义 `Debug` 自动脱敏密钥）。
#[derive(Clone, PartialEq, Eq)]
pub struct AnthropicConfig {
    /// API 密钥（`Bearer` 或 `x-api-key`）。
    pub api_key: String,
    /// API 基础 URL（默认 `https://api.anthropic.com`）。
    pub base_url: String,
    /// `anthropic-version` 请求头（默认 `2026-10-21`）。
    pub api_version: String,
    /// 鉴权请求头模式。
    pub auth: AnthropicAuth,
    /// 附加的 `anthropic-beta` 特性标识列表（发送时自动按 `,` 拼接）。
    pub beta_headers: Vec<String>,
    /// 额外透传 HTTP 请求头（使用 `BTreeMap` 保持确定性）。
    pub extra_headers: BTreeMap<String, String>,
    /// 是否强制省略 `temperature` 字段（`2026-10-21` 协议全局禁传采样参数，开启可防止 HTTP 400）。
    pub omit_temperature: bool,
    /// 是否允许回传不带加密 `signature` 的 `thinking` 块（适配 DeepSeek Anthropic 兼容端点）。
    pub allow_unsigned_thinking: bool,
    /// HTTP 建立连接超时。
    pub connect_timeout: Duration,
    /// SSE 相邻实质数据帧之间的空闲超时（同时作为 HTTP 读超时）。
    pub idle_timeout: Duration,
    /// 可选单次请求总超时（默认 `None`）。
    pub request_timeout: Option<Duration>,
    /// 可选企业私有根 CA 证书 PEM 文件路径。
    pub ca_cert_path: Option<PathBuf>,
    /// 可选显式代理 URL（支持 `http://`/`https://`/`socks5h://`）。
    pub proxy_url: Option<String>,
    /// 声明给运行时的模型能力画像。
    pub capabilities: ProviderCapabilities,
}

impl AnthropicConfig {
    /// 使用指定 API Key 构造面向 Claude 5.6 与 `2026-10-21` 协议的现代配置。
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: "https://api.anthropic.com".to_owned(),
            api_version: "2026-10-21".to_owned(),
            auth: AnthropicAuth::Bearer,
            beta_headers: Vec::new(),
            extra_headers: BTreeMap::new(),
            omit_temperature: true,
            allow_unsigned_thinking: false,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            request_timeout: None,
            ca_cert_path: None,
            proxy_url: None,
            capabilities: ProviderCapabilities::claude_5_6(),
        }
    }

    /// 构造兼容传统 `2023-06-01` 版本（`x-api-key` + `budget_tokens` + 允许 `temperature`）的配置。
    pub fn legacy_2023(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: "https://api.anthropic.com".to_owned(),
            api_version: "2023-06-01".to_owned(),
            auth: AnthropicAuth::ApiKeyHeader,
            beta_headers: Vec::new(),
            extra_headers: BTreeMap::new(),
            omit_temperature: false,
            allow_unsigned_thinking: false,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            request_timeout: None,
            ca_cert_path: None,
            proxy_url: None,
            capabilities: ProviderCapabilities::default(),
        }
    }

    /// 构造面向 DeepSeek 官方 Anthropic 兼容端点（`https://api.deepseek.com/anthropic`）的预设。
    ///
    /// 设计意图：开启 `allow_unsigned_thinking`，避免工具循环第二轮因缺少 `thinking` 块被 DeepSeek 拒收。
    pub fn deepseek_anthropic(api_key: impl Into<String>) -> Self {
        Self {
            api_key: api_key.into(),
            base_url: "https://api.deepseek.com/anthropic".to_owned(),
            api_version: "2023-06-01".to_owned(),
            auth: AnthropicAuth::Bearer,
            beta_headers: Vec::new(),
            extra_headers: BTreeMap::new(),
            omit_temperature: false,
            allow_unsigned_thinking: true,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            request_timeout: None,
            ca_cert_path: None,
            proxy_url: None,
            capabilities: ProviderCapabilities::deepseek_v4_1_flash(),
        }
    }

    /// 链式覆盖服务端点 URL（适用于代理网关或兼容端点）。
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// 链式覆盖 `anthropic-version` 头。
    #[must_use]
    pub fn with_api_version(mut self, api_version: impl Into<String>) -> Self {
        self.api_version = api_version.into();
        self
    }

    /// 链式覆盖鉴权头模式。
    #[must_use]
    pub const fn with_auth(mut self, auth: AnthropicAuth) -> Self {
        self.auth = auth;
        self
    }

    /// 追加一个 `anthropic-beta` 特性标识（自动去重）。
    #[must_use]
    pub fn with_beta_header(mut self, beta: impl Into<String>) -> Self {
        let val = beta.into();
        if !val.trim().is_empty() && !self.beta_headers.contains(&val) {
            self.beta_headers.push(val);
        }
        self
    }

    /// 设置是否强制省略 `temperature` 字段。
    #[must_use]
    pub const fn with_omit_temperature(mut self, omit: bool) -> Self {
        self.omit_temperature = omit;
        self
    }

    /// 设置是否允许回传无签名的 `thinking` 块。
    #[must_use]
    pub const fn with_allow_unsigned_thinking(mut self, allow: bool) -> Self {
        self.allow_unsigned_thinking = allow;
        self
    }

    /// 链式设置建连超时。
    #[must_use]
    pub const fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// 链式设置 SSE 流式空闲超时。
    #[must_use]
    pub const fn with_idle_timeout(mut self, timeout: Duration) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// 链式设置可选单次请求总超时。
    #[must_use]
    pub const fn with_request_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// 链式合并透传 HTTP 请求头。
    #[must_use]
    pub fn with_extra_headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.extra_headers.extend(headers);
        self
    }

    /// 链式设置自定义企业 CA 证书 PEM 路径。
    #[must_use]
    pub fn with_ca_cert_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.ca_cert_path = Some(path.into());
        self
    }

    /// 链式设置显式代理地址。
    #[must_use]
    pub fn with_proxy_url(mut self, proxy_url: impl Into<String>) -> Self {
        let trimmed = proxy_url.into();
        if !trimmed.trim().is_empty() {
            self.proxy_url = Some(trimmed);
        }
        self
    }

    /// 批量应用共享 [`HttpClientConfig`] 中的企业网络、超时、透传头与可选 API 版本设置。
    #[must_use]
    pub fn with_http_config(mut self, http: &HttpClientConfig) -> Self {
        self.connect_timeout = http.connect_timeout;
        self.idle_timeout = http.idle_timeout;
        self.request_timeout = http.request_timeout;
        self.extra_headers.extend(http.extra_headers.clone());
        if let Some(version) = &http.api_version {
            self.api_version.clone_from(version);
        }
        if let Some(ca) = &http.ca_cert_path {
            self.ca_cert_path = Some(ca.clone());
        }
        if let Some(proxy) = &http.proxy_url {
            self.proxy_url = Some(proxy.clone());
        }
        self
    }

    fn http_client_config(&self) -> HttpClientConfig {
        HttpClientConfig {
            connect_timeout: self.connect_timeout,
            idle_timeout: self.idle_timeout,
            request_timeout: self.request_timeout,
            extra_headers: self.extra_headers.clone(),
            api_version: Some(self.api_version.clone()),
            ca_cert_path: self.ca_cert_path.clone(),
            proxy_url: self.proxy_url.clone(),
        }
    }

    fn downgraded_to_legacy_2023(&self) -> Self {
        let mut legacy = self.clone();
        "2023-06-01".clone_into(&mut legacy.api_version);
        legacy.auth = AnthropicAuth::ApiKeyHeader;
        legacy
    }
}

impl fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers = redact_headers_for_debug(&self.extra_headers);
        let redacted_proxy = self.proxy_url.as_deref().map(redact_url_for_debug);
        f.debug_struct("AnthropicConfig")
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("api_version", &self.api_version)
            .field("auth", &self.auth)
            .field("beta_headers", &self.beta_headers)
            .field("extra_headers", &redacted_headers)
            .field("omit_temperature", &self.omit_temperature)
            .field("allow_unsigned_thinking", &self.allow_unsigned_thinking)
            .field("connect_timeout", &self.connect_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("ca_cert_path", &self.ca_cert_path)
            .field("proxy_url", &redacted_proxy)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

/// 原生对接 Anthropic Messages API 的 [`ModelProvider`] 实现。
#[derive(Clone)]
pub struct AnthropicProvider {
    config: AnthropicConfig,
    client: reqwest::Client,
    downgraded_legacy: Arc<AtomicBool>,
}

impl fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("config", &self.config)
            .field(
                "downgraded_legacy",
                &self.downgraded_legacy.load(Ordering::Relaxed),
            )
            .finish_non_exhaustive()
    }
}

impl AnthropicProvider {
    /// 创建 [`AnthropicProvider`] 实例并初始化复用 HTTP 连接池。
    pub fn new(config: AnthropicConfig) -> Result<Self, CoreError> {
        if config.base_url.trim().is_empty() {
            return Err(CoreError::Config {
                message: "anthropic base_url must not be empty".to_owned(),
            });
        }
        let client =
            build_http_client_for_url_with_config(&config.http_client_config(), &config.base_url)?;
        Self::with_client(config, client)
    }

    /// 使用调用方提供的共享 [`reqwest::Client`] 构造 [`AnthropicProvider`]，实现跨模型/子代理连接池复用。
    pub fn with_client(
        config: AnthropicConfig,
        client: reqwest::Client,
    ) -> Result<Self, CoreError> {
        if config.base_url.trim().is_empty() {
            return Err(CoreError::Config {
                message: "anthropic base_url must not be empty".to_owned(),
            });
        }
        Ok(Self {
            config,
            client,
            downgraded_legacy: Arc::new(AtomicBool::new(false)),
        })
    }

    /// 返回底层共享 [`reqwest::Client`] 引用，供子代理等场景复用连接池。
    pub const fn client(&self) -> &reqwest::Client {
        &self.client
    }
}

#[async_trait]
impl ModelProvider for AnthropicProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        self.config.capabilities.clone()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        let url = crate::gateway::anthropic_endpoint(&self.config.base_url, "messages")?;

        let request = Arc::new(request);
        let prepare = |cfg: &AnthropicConfig| {
            let request = Arc::clone(&request);
            let config = cfg.clone();
            crate::http::encode_request(move || build_request_body(&request, &config))
        };
        let send_with_config = |cfg: &AnthropicConfig, body: Vec<u8>| {
            let mut req_builder = self
                .client
                .post(url.clone())
                .header("anthropic-version", cfg.api_version.as_str())
                .header("content-type", "application/json");
            if let Some(req_timeout) = cfg.request_timeout {
                req_builder = req_builder.timeout(req_timeout);
            }
            req_builder = match cfg.auth {
                AnthropicAuth::Bearer => req_builder.bearer_auth(&cfg.api_key),
                AnthropicAuth::ApiKeyHeader => req_builder.header("x-api-key", &cfg.api_key),
            };
            if !cfg.beta_headers.is_empty() {
                req_builder = req_builder.header("anthropic-beta", cfg.beta_headers.join(","));
            }
            req_builder = apply_safe_extra_headers(req_builder, &cfg.extra_headers);
            req_builder.body(body).send()
        };

        let response = if self.downgraded_legacy.load(Ordering::Acquire) {
            let legacy_cfg = self.config.downgraded_to_legacy_2023();
            let legacy_body = prepare(&legacy_cfg).await?;
            let resp = send_with_config(&legacy_cfg, legacy_body)
                .await
                .map_err(map_reqwest_error)?;
            if !resp.status().is_success() {
                let status = resp.status();
                let headers = resp.headers().clone();
                let err_body = read_bounded_text_lossy(resp, MAX_ERROR_BODY_BYTES).await;
                return Err(classify_http_error(status, &headers, &err_body));
            }
            resp
        } else {
            let body = prepare(&self.config).await?;
            let resp = send_with_config(&self.config, body)
                .await
                .map_err(map_reqwest_error)?;

            if resp.status().is_success() {
                resp
            } else {
                let status = resp.status();
                let headers = resp.headers().clone();
                let err_body = read_bounded_text_lossy(resp, MAX_ERROR_BODY_BYTES).await;

                // 先读取有界错误体再决定是否降级：仅在鉴权/版本/现代专有字段不兼容时尝试
                // 2023-06-01 + x-api-key 回退，绝不对 context overflow 或工具 Schema 错误盲目重试。
                if self.config.api_version == "2026-10-21"
                    && self.config.auth == AnthropicAuth::Bearer
                    && !self.config.api_key.trim().is_empty()
                    && should_attempt_legacy_2023_fallback(status, &err_body)
                {
                    let legacy_cfg = self.config.downgraded_to_legacy_2023();
                    let legacy_body = prepare(&legacy_cfg).await?;
                    if let Ok(fallback) = send_with_config(&legacy_cfg, legacy_body).await
                        && fallback.status().is_success()
                    {
                        self.downgraded_legacy.store(true, Ordering::Release);
                        fallback
                    } else {
                        return Err(classify_http_error(status, &headers, &err_body));
                    }
                } else {
                    return Err(classify_http_error(status, &headers, &err_body));
                }
            }
        };

        Ok(drive_sse_stream_with_options(
            response,
            AnthropicSseParser::default(),
            self.config.idle_timeout,
            AnthropicSseParser::feed,
            AnthropicSseParser::finish_on_eof,
        ))
    }
}

// =============================================================================
// 纯函数线协议构造（Build Request Body）
// =============================================================================

struct WireMessage {
    role: &'static str,
    blocks: Vec<Value>,
}

fn should_attempt_legacy_2023_fallback(status: reqwest::StatusCode, err_body: &str) -> bool {
    if looks_like_context_overflow(err_body) {
        return false;
    }
    match status.as_u16() {
        401 | 403 => true,
        400 => {
            let lower = err_body.to_ascii_lowercase();
            lower.contains("anthropic-version")
                || lower.contains("anthropic_version")
                || lower.contains("unsupported version")
                || lower.contains("invalid version")
                || lower.contains("2026-10-21")
                || lower.contains("adaptive")
                || lower.contains("output_config")
                || lower.contains("effort")
                || lower.contains("ttl")
                || lower.contains("extra inputs")
                || lower.contains("x-api-key")
        }
        _ => false,
    }
}

fn parse_api_version_date(api_version: &str) -> Option<(u32, u32, u32)> {
    let trimmed = api_version.trim();
    // 支持纯 "YYYY-MM-DD" 与云厂商前缀形式（如 "bedrock-2023-05-31"、"vertex-2023-10-16"）
    let date_str = match trimmed.len().cmp(&10) {
        std::cmp::Ordering::Equal => trimmed,
        std::cmp::Ordering::Greater => {
            let split_at = trimmed.len() - 10;
            let prefix = trimmed.get(..split_at)?;
            if !prefix.ends_with('-') {
                return None;
            }
            trimmed.get(split_at..)?
        }
        std::cmp::Ordering::Less => return None,
    };

    let bytes = date_str.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return None;
    }
    let year: u32 = date_str[0..4].parse().ok()?;
    let month: u32 = date_str[5..7].parse().ok()?;
    let day: u32 = date_str[8..10].parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    Some((year, month, day))
}

fn is_legacy_2023_api_version(api_version: &str) -> bool {
    parse_api_version_date(api_version).is_none_or(|date| date < (2026, 10, 21))
}

fn is_ephemeral_system_reminder_block(block: &Value) -> bool {
    block["type"].as_str() == Some("text")
        && block["text"]
            .as_str()
            .is_some_and(|t| t.trim_start().starts_with("<system_reminder>"))
}

fn is_thinking_block(block: &Value) -> bool {
    matches!(
        block["type"].as_str(),
        Some("thinking" | "redacted_thinking")
    )
}

fn is_cacheable_block(block: &Value) -> bool {
    !is_thinking_block(block)
}

fn place_user_cache_breakpoint(
    wire_msgs: &mut [WireMessage],
    ttl: CacheTtl,
    allow_extended_ttl: bool,
) {
    let Some(last_user_idx) = wire_msgs.iter().rposition(|m| m.role == "user") else {
        return;
    };

    let last_is_reminder = wire_msgs[last_user_idx]
        .blocks
        .last()
        .is_some_and(is_ephemeral_system_reminder_block);

    if !last_is_reminder {
        if let Some(last_block) = wire_msgs[last_user_idx].blocks.last_mut() {
            attach_cache_control(last_block, ttl, allow_extended_ttl);
        }
        return;
    }

    // 跳过末尾临时注入的 `<system_reminder>` 块，将断点精准放在紧邻其前的稳定内容块上，
    // 保障 `/plan` 多步工具循环实现 100% 消息级 Prompt Cache 命中。
    if let Some(target_block) = wire_msgs[last_user_idx]
        .blocks
        .iter_mut()
        .rev()
        .skip_while(|b| is_ephemeral_system_reminder_block(b))
        .find(|b| is_cacheable_block(b))
    {
        attach_cache_control(target_block, ttl, allow_extended_ttl);
        return;
    }

    // 若最后一条 user 消息仅包含 `<system_reminder>`，回退到前一条消息的最后一个可缓存内容块。
    for prev_msg in wire_msgs[..last_user_idx].iter_mut().rev() {
        if let Some(target_block) = prev_msg
            .blocks
            .iter_mut()
            .rev()
            .find(|b| is_cacheable_block(b))
        {
            attach_cache_control(target_block, ttl, allow_extended_ttl);
            return;
        }
    }
}

fn allows_extended_cache_ttl(config: &AnthropicConfig) -> bool {
    !is_legacy_2023_api_version(&config.api_version)
        || config
            .beta_headers
            .iter()
            .any(|h| h.to_ascii_lowercase().contains("extended-cache-ttl"))
}

fn normalize_anthropic_effort(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        // Anthropic 2026-10-21 支持 low/medium/high/max，未定义 xhigh 时降级为 high
        ReasoningEffort::High | ReasoningEffort::XHigh => "high",
        ReasoningEffort::Max => "max",
    }
}

/// 将标准 [`ModelRequest`] 转换为 Anthropic Messages API JSON 请求体。
pub(crate) fn build_request_body(request: &ModelRequest, config: &AnthropicConfig) -> Value {
    let allow_extended_ttl = allows_extended_cache_ttl(config);
    let mut wire_msgs: Vec<WireMessage> = Vec::new();
    for msg in &request.messages {
        let (wire_role, blocks) = convert_message(msg, config.allow_unsigned_thinking);
        if blocks.is_empty() {
            continue;
        }
        // 设计意图：合并连续同角色消息（如 ToolResult 后紧跟用户 Steer 插话），满足 Anthropic 交替约束；
        // 但若连续两条 assistant 消息合并会把 `thinking`/`redacted_thinking` 置于非思考块之后，
        // 则插入最小合成 user 消息保持角色交替与 Anthropic thinking 块前置不变量（避免 HTTP 400）。
        if wire_msgs.last().is_some_and(|prev| prev.role == wire_role) {
            let breaks_thinking_order = wire_role == "assistant"
                && wire_msgs
                    .last()
                    .is_some_and(|prev| prev.blocks.iter().any(|b| !is_thinking_block(b)))
                && blocks.iter().any(is_thinking_block);
            if breaks_thinking_order {
                wire_msgs.push(WireMessage {
                    role: "user",
                    blocks: vec![json!({ "type": "text", "text": "Continue." })],
                });
                wire_msgs.push(WireMessage {
                    role: wire_role,
                    blocks,
                });
            } else if let Some(prev) = wire_msgs.last_mut() {
                prev.blocks.extend(blocks);
            }
        } else {
            wire_msgs.push(WireMessage {
                role: wire_role,
                blocks,
            });
        }
    }

    if request.enable_prompt_cache {
        place_user_cache_breakpoint(&mut wire_msgs, request.cache_ttl, allow_extended_ttl);
    }

    let messages_json: Vec<Value> = wire_msgs
        .into_iter()
        .map(|m| json!({ "role": m.role, "content": m.blocks }))
        .collect();

    let mut root = serde_json::Map::new();
    root.insert("model".to_owned(), json!(request.model));
    root.insert("max_tokens".to_owned(), json!(request.max_tokens));
    root.insert("stream".to_owned(), json!(true));
    root.insert("messages".to_owned(), Value::Array(messages_json));

    append_system_and_tools(&mut root, request, allow_extended_ttl);
    append_thinking_and_sampling(&mut root, request, config);

    Value::Object(root)
}

fn append_system_and_tools(
    root: &mut serde_json::Map<String, Value>,
    request: &ModelRequest,
    allow_extended_ttl: bool,
) {
    if !request.system_prompt.is_empty() {
        let sys_val = if request.enable_prompt_cache {
            json!([{
                "type": "text",
                "text": request.system_prompt,
                "cache_control": cache_control_value(request.cache_ttl, allow_extended_ttl)
            }])
        } else {
            json!(request.system_prompt)
        };
        root.insert("system".to_owned(), sys_val);
    }

    if !request.tools.is_empty() {
        let mut tools_json: Vec<Value> = request
            .tools
            .iter()
            .map(|spec| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "input_schema": spec.input_schema,
                })
            })
            .collect();
        if request.enable_prompt_cache
            && let Some(last_tool) = tools_json.last_mut()
        {
            attach_cache_control(last_tool, request.cache_ttl, allow_extended_ttl);
        }
        root.insert("tools".to_owned(), Value::Array(tools_json));
    }
}

fn append_thinking_and_sampling(
    root: &mut serde_json::Map<String, Value>,
    request: &ModelRequest,
    config: &AnthropicConfig,
) {
    let is_legacy = is_legacy_2023_api_version(&config.api_version);

    match request.thinking.mode {
        ThinkingMode::Adaptive { display } => {
            // 2023-06-01 不支持 thinking.type: "adaptive"，降级时必须剥离避免 HTTP 400。
            if !is_legacy {
                root.insert(
                    "thinking".to_owned(),
                    json!({
                        "type": "adaptive",
                        "display": display.as_str()
                    }),
                );
            }
        }
        ThinkingMode::Budget { budget_tokens } => {
            // Anthropic 强制要求 1024 <= budget_tokens < max_tokens；若 max_tokens <= 1024 则省略 thinking 防 400。
            if request.max_tokens > 1_024 {
                let max_budget = request.max_tokens - 1;
                let budget = budget_tokens.clamp(1_024, max_budget);
                root.insert(
                    "thinking".to_owned(),
                    json!({ "type": "enabled", "budget_tokens": budget }),
                );
            }
        }
        // 设计意图：Claude 5.6 思考常开，传入 {"type": "disabled"} 会返回 HTTP 400，故省略即可。
        ThinkingMode::Disabled => {}
    }

    if !is_legacy && let Some(effort) = request.thinking.effort {
        root.insert(
            "output_config".to_owned(),
            json!({ "effort": normalize_anthropic_effort(effort) }),
        );
    }

    // 设计意图：2026-10-21 协议全局禁传采样参数；传统版本在开启 thinking 时同样必须省略 temperature。
    if !config.omit_temperature
        && !root.contains_key("thinking")
        && let Some(temp) = request.temperature
    {
        root.insert("temperature".to_owned(), json!(temp));
    }
}

fn convert_message(
    msg: &medal_protocol::Message,
    allow_unsigned_thinking: bool,
) -> (&'static str, Vec<Value>) {
    let wire_role = match msg.role {
        Role::Assistant => "assistant",
        Role::System | Role::User | Role::Tool => "user",
    };

    let mut blocks = Vec::new();
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } if !text.is_empty() => {
                blocks.push(json!({ "type": "text", "text": text }));
            }
            ContentBlock::Image {
                media_type, source, ..
            } => {
                if let Some(block) = encode_anthropic_image(media_type, source) {
                    blocks.push(block);
                }
            }
            ContentBlock::Document {
                media_type,
                source,
                title,
                extracted_text,
            } => {
                if let Some(block) = encode_anthropic_document(
                    media_type,
                    source,
                    title.as_deref(),
                    extracted_text.as_deref(),
                ) {
                    blocks.push(block);
                }
            }
            ContentBlock::Thinking {
                text,
                signature,
                redacted,
            } => {
                if *redacted {
                    blocks.push(json!({
                        "type": "redacted_thinking",
                        "data": signature.as_deref().unwrap_or_default()
                    }));
                } else if let Some(sig) = signature {
                    blocks.push(json!({
                        "type": "thinking",
                        "thinking": text,
                        "signature": sig
                    }));
                } else if allow_unsigned_thinking && !text.is_empty() {
                    blocks.push(json!({
                        "type": "thinking",
                        "thinking": text
                    }));
                }
            }
            ContentBlock::ToolUse { id, name, input } => {
                // Anthropic 严格要求 tool_use.input 必须为 JSON object；共享辅助函数包装非法值防 400 死锁。
                let wire_input = normalize_tool_use_input(input);
                blocks.push(json!({
                    "type": "tool_use",
                    "id": id.as_str(),
                    "name": name,
                    "input": wire_input.as_ref()
                }));
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let wire_content = encode_anthropic_tool_result_content(content);
                blocks.push(json!({
                    "type": "tool_result",
                    "tool_use_id": tool_use_id.as_str(),
                    "content": wire_content,
                    "is_error": is_error
                }));
            }
            _ => {}
        }
    }

    (wire_role, blocks)
}

fn encode_anthropic_image(media_type: &str, source: &medal_protocol::MediaSource) -> Option<Value> {
    match source {
        medal_protocol::MediaSource::Url { url } => Some(json!({
            "type": "image",
            "source": { "type": "url", "url": url }
        })),
        other => resolve_media_to_base64(other).map(|data| {
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": media_type,
                    "data": data
                }
            })
        }),
    }
}

fn encode_anthropic_document(
    media_type: &str,
    source: &medal_protocol::MediaSource,
    title: Option<&str>,
    extracted_text: Option<&str>,
) -> Option<Value> {
    if media_type.eq_ignore_ascii_case("application/pdf")
        && let Some(data) = resolve_media_to_base64(source)
    {
        let mut obj = serde_json::Map::new();
        obj.insert("type".to_owned(), json!("document"));
        obj.insert(
            "source".to_owned(),
            json!({
                "type": "base64",
                "media_type": "application/pdf",
                "data": data
            }),
        );
        if let Some(t) = title {
            obj.insert("title".to_owned(), json!(t));
        }
        return Some(Value::Object(obj));
    }
    extracted_text.map(|text| {
        let heading = title.unwrap_or(media_type);
        json!({ "type": "text", "text": format!("[Document: {heading}]\n{text}") })
    })
}

fn encode_anthropic_tool_result_content(blocks: &[medal_protocol::ToolOutputBlock]) -> Value {
    let has_media = blocks.iter().any(|b| {
        matches!(
            b,
            medal_protocol::ToolOutputBlock::Image { .. }
                | medal_protocol::ToolOutputBlock::Resource {
                    source: Some(_),
                    ..
                }
        )
    });
    if !has_media {
        return json!(render_tool_output_text(blocks));
    }
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            medal_protocol::ToolOutputBlock::Text { text } if !text.is_empty() => {
                parts.push(json!({ "type": "text", "text": text }));
            }
            medal_protocol::ToolOutputBlock::Image {
                media_type, source, ..
            } => {
                if let Some(img) = encode_anthropic_image(media_type, source) {
                    parts.push(img);
                }
            }
            medal_protocol::ToolOutputBlock::Resource {
                uri,
                media_type,
                title,
                text,
                source,
            } => {
                if let Some(src) = source
                    && let Some(doc) = encode_anthropic_document(
                        media_type,
                        src,
                        title.as_deref().or(Some(uri.as_str())),
                        text.as_deref(),
                    )
                {
                    parts.push(doc);
                } else if let Some(body) = text {
                    parts.push(json!({ "type": "text", "text": body }));
                }
            }
            medal_protocol::ToolOutputBlock::TruncatedNotice {
                original_bytes,
                kept_bytes,
                spill_path,
            } => {
                let notice =
                    render_tool_output_text(&[medal_protocol::ToolOutputBlock::TruncatedNotice {
                        original_bytes: *original_bytes,
                        kept_bytes: *kept_bytes,
                        spill_path: spill_path.clone(),
                    }]);
                parts.push(json!({ "type": "text", "text": notice }));
            }
            _ => {}
        }
    }
    Value::Array(parts)
}

fn cache_control_value(ttl: CacheTtl, allow_extended_ttl: bool) -> Value {
    match ttl {
        CacheTtl::Extended if allow_extended_ttl => {
            json!({ "type": "ephemeral", "ttl": "1h" })
        }
        CacheTtl::Standard | CacheTtl::Extended => json!({ "type": "ephemeral" }),
    }
}

fn attach_cache_control(val: &mut Value, ttl: CacheTtl, allow_extended_ttl: bool) {
    if let Some(obj) = val.as_object_mut() {
        obj.insert(
            "cache_control".to_owned(),
            cache_control_value(ttl, allow_extended_ttl),
        );
    }
}

// =============================================================================
// 纯函数 SSE 流解析器（AnthropicSseParser）
// =============================================================================

#[derive(Debug, Clone)]
enum ActiveBlock {
    Text,
    Thinking,
    ToolUse(ToolCallId),
    Other,
}

/// 纯增量 Anthropic SSE 状态机，便于独立离线验证分片事件与错误映射。
#[derive(Debug, Default)]
pub(crate) struct AnthropicSseParser {
    blocks: BTreeMap<usize, ActiveBlock>,
    stop_reason: Option<StopReason>,
    /// 已通过 `Usage` 事件上报过的累计 `output_tokens`，防止 `message_delta` 累计值被重复累加。
    emitted_output_tokens: u64,
    done_emitted: bool,
}

impl AnthropicSseParser {
    pub(crate) fn feed(
        &mut self,
        event_name: &str,
        data: &str,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let trimmed = data.trim();
        if trimmed.is_empty() || event_name == "ping" {
            return Ok(Vec::new());
        }

        let payload: Value =
            serde_json::from_str(trimmed).map_err(|err| ProviderError::StreamCorrupted {
                message: format!("invalid Anthropic SSE JSON on '{event_name}': {err}"),
            })?;

        // 兼容省略 `event:` 行或统一发送 `event: message` 的网关/代理：回退读取 `payload["type"]`。
        let effective_event = if event_name.is_empty() || event_name == "message" {
            payload["type"].as_str().unwrap_or("")
        } else {
            event_name
        };

        match effective_event {
            "error" => Err(parse_stream_error(&payload)),
            "message_start" => Ok(self.handle_message_start(&payload)),
            "content_block_start" => self.handle_block_start(&payload),
            "content_block_delta" => self.handle_block_delta(&payload),
            "content_block_stop" => Ok(self.handle_block_stop(&payload)),
            "message_delta" => self.handle_message_delta(&payload),
            "message_stop" => {
                if self.done_emitted {
                    Ok(Vec::new())
                } else {
                    self.done_emitted = true;
                    Ok(vec![ModelStreamEvent::Done {
                        stop_reason: self.stop_reason.unwrap_or(StopReason::EndTurn),
                    }])
                }
            }
            _ => Ok(Vec::new()),
        }
    }

    fn handle_block_start(
        &mut self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let index = usize::try_from(payload["index"].as_u64().unwrap_or(0)).unwrap_or(0);
        let block = &payload["content_block"];
        let kind = block["type"].as_str().unwrap_or("");
        let mut out = Vec::new();

        match kind {
            "text" => {
                self.blocks.insert(index, ActiveBlock::Text);
                if let Some(initial) = block["text"].as_str()
                    && !initial.is_empty()
                {
                    out.push(ModelStreamEvent::TextDelta(initial.to_owned()));
                }
            }
            "thinking" => {
                self.blocks.insert(index, ActiveBlock::Thinking);
                if let Some(initial) = block["thinking"].as_str()
                    && !initial.is_empty()
                {
                    out.push(ModelStreamEvent::ThinkingDelta(initial.to_owned()));
                }
            }
            "redacted_thinking" => {
                self.blocks.insert(index, ActiveBlock::Other);
                out.push(ModelStreamEvent::RedactedThinking);
                if let Some(sig) = block["data"].as_str()
                    && !sig.is_empty()
                {
                    out.push(ModelStreamEvent::ThinkingSignature(sig.to_owned()));
                }
            }
            "tool_use" => {
                let raw_id = block["id"].as_str().unwrap_or("");
                let call_id =
                    ToolCallId::new(raw_id).map_err(|err| ProviderError::StreamCorrupted {
                        message: format!("missing or invalid tool_use id: {err}"),
                    })?;
                let name = block["name"].as_str().unwrap_or("").to_owned();
                self.blocks
                    .insert(index, ActiveBlock::ToolUse(call_id.clone()));
                out.push(ModelStreamEvent::ToolCallStart { id: call_id, name });
            }
            _ => {
                self.blocks.insert(index, ActiveBlock::Other);
            }
        }

        Ok(out)
    }

    fn handle_block_delta(&self, payload: &Value) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let index = usize::try_from(payload["index"].as_u64().unwrap_or(0)).unwrap_or(0);
        let delta = &payload["delta"];
        let kind = delta["type"].as_str().unwrap_or("");

        match kind {
            "text_delta" => Ok(delta["text"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| vec![ModelStreamEvent::TextDelta(s.to_owned())])
                .unwrap_or_default()),
            "thinking_delta" => Ok(delta["thinking"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| vec![ModelStreamEvent::ThinkingDelta(s.to_owned())])
                .unwrap_or_default()),
            "signature_delta" => Ok(delta["signature"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| vec![ModelStreamEvent::ThinkingSignature(s.to_owned())])
                .unwrap_or_default()),
            "input_json_delta" => {
                let Some(ActiveBlock::ToolUse(call_id)) = self.blocks.get(&index) else {
                    return Err(ProviderError::StreamCorrupted {
                        message: format!("received input_json_delta for non-tool block {index}"),
                    });
                };
                Ok(delta["partial_json"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(|s| {
                        vec![ModelStreamEvent::ToolCallArgsDelta {
                            id: call_id.clone(),
                            delta: s.to_owned(),
                        }]
                    })
                    .unwrap_or_default())
            }
            _ => Ok(Vec::new()),
        }
    }

    fn handle_block_stop(&mut self, payload: &Value) -> Vec<ModelStreamEvent> {
        let index = usize::try_from(payload["index"].as_u64().unwrap_or(0)).unwrap_or(0);
        match self.blocks.remove(&index) {
            Some(ActiveBlock::ToolUse(id)) => vec![ModelStreamEvent::ToolCallEnd { id }],
            _ => Vec::new(),
        }
    }

    fn handle_message_delta(
        &mut self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        if let Some(reason_str) = payload["delta"]["stop_reason"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if reason_str == "model_context_window_exceeded" {
                return Err(ProviderError::ContextOverflow {
                    prompt_tokens: None,
                    limit: None,
                    message: "Anthropic stopped with model_context_window_exceeded".to_owned(),
                });
            }
            self.stop_reason = Some(map_stop_reason(reason_str));
        }

        let mut out = Vec::new();
        if let Some(usage_obj) = payload["usage"].as_object() {
            let cumulative_output = usage_obj
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let delta_output = cumulative_output.saturating_sub(self.emitted_output_tokens);
            if delta_output > 0 {
                self.emitted_output_tokens = cumulative_output;
                out.push(ModelStreamEvent::Usage(TokenUsage {
                    input_tokens: 0,
                    output_tokens: delta_output,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }));
            }
        }
        Ok(out)
    }

    fn handle_message_start(&mut self, payload: &Value) -> Vec<ModelStreamEvent> {
        let Some(usage) = payload["message"]["usage"].as_object() else {
            return Vec::new();
        };
        let initial_output = usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        self.emitted_output_tokens = self.emitted_output_tokens.max(initial_output);
        let parsed = TokenUsage {
            input_tokens: usage
                .get("input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            output_tokens: initial_output,
            cache_read_tokens: usage
                .get("cache_read_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            cache_write_tokens: usage
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        };
        vec![ModelStreamEvent::Usage(parsed)]
    }

    /// 流正常 EOF 兜底：当代理在 `message_delta` 之后、`message_stop` 之前断开连接，且所有已开启的
    /// content block 均已收到 `content_block_stop` 时，优雅补发 `Done { stop_reason }`；
    /// 若仍有未闭合内容块或未收到 `stop_reason`，则不伪造 `Done`，交由上层按截断流处理。
    pub(crate) fn finish_on_eof(&mut self) -> Vec<ModelStreamEvent> {
        if self.done_emitted || !self.blocks.is_empty() {
            return Vec::new();
        }
        let Some(stop_reason) = self.stop_reason else {
            return Vec::new();
        };
        self.done_emitted = true;
        vec![ModelStreamEvent::Done { stop_reason }]
    }
}

fn parse_stream_error(payload: &Value) -> ProviderError {
    let err_type = payload["error"]["type"].as_str().unwrap_or("api_error");
    let err_code = payload["error"]["code"].as_str().unwrap_or("");
    let status = payload["error"]["status"]
        .as_u64()
        .and_then(|v| u16::try_from(v).ok());
    let message = payload["error"]["message"]
        .as_str()
        .unwrap_or("Anthropic stream error")
        .to_owned();

    classify_stream_error(err_type, err_code, status, message)
}

fn map_stop_reason(raw: &str) -> StopReason {
    match raw {
        "tool_use" => StopReason::ToolUse,
        "max_tokens" => StopReason::MaxTokens,
        "stop_sequence" => StopReason::StopSequence,
        "refusal" => StopReason::Refusal,
        "pause_turn" => StopReason::PauseTurn,
        _ => StopReason::EndTurn,
    }
}

#[cfg(test)]
mod tests {
    use medal_core::{ReasoningEffort, ThinkingConfig, ThinkingDisplay, ToolRegistry};
    use medal_protocol::{CapabilityKind, ConcurrencySafety, Message, ToolSpec};

    use super::*;

    #[test]
    fn modern_2026_10_21_wire_builder_uses_adaptive_effort_omits_temperature_and_sets_1h_ttl() {
        let mut reg = ToolRegistry::new();
        reg.register(std::sync::Arc::new(StubSpecTool)).unwrap();

        let call_id = ToolCallId::new("toolu_1").unwrap();
        let req = ModelRequest {
            model: "claude-opus-5-6".to_owned(),
            system_prompt: "You are medal.".to_owned(),
            messages: vec![
                Message::user_text("hi"),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        text: "step".to_owned(),
                        signature: Some("sig_abc".to_owned()),
                        redacted: false,
                    },
                    ContentBlock::ToolUse {
                        id: call_id.clone(),
                        name: "read_file".to_owned(),
                        input: json!({"path": "Cargo.toml"}),
                    },
                ]),
                Message::tool_results(vec![ContentBlock::tool_result_text(call_id, "ok", false)]),
                Message::user_text("steer guidance"),
            ],
            tools: reg.specs(),
            max_tokens: 16_000,
            temperature: Some(0.2),
            thinking: ThinkingConfig::adaptive_with_display(
                ReasoningEffort::High,
                ThinkingDisplay::Summarized,
            ),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Extended,
            cache_key: None,
        };

        let cfg = AnthropicConfig::new("sk-ant-secret");
        assert!(format!("{cfg:?}").contains("<redacted>"));
        assert_eq!(cfg.api_version, "2026-10-21");
        assert_eq!(cfg.auth, AnthropicAuth::Bearer);

        let body = build_request_body(&req, &cfg);
        assert!(body.get("temperature").is_none());
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["thinking"]["display"], "summarized");
        assert_eq!(body["output_config"]["effort"], "high");

        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["system"][0]["cache_control"]["ttl"], "1h");
        assert_eq!(body["tools"][0]["cache_control"]["ttl"], "1h");

        // Role::Tool 与后续 Steer UserMessage 应合并为同一条 user 消息，且尾块带 1h cache 断点
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[2]["role"], "user");
        let last_user_blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(last_user_blocks.len(), 2);
        assert_eq!(last_user_blocks[0]["type"], "tool_result");
        assert_eq!(last_user_blocks[1]["cache_control"]["ttl"], "1h");
    }

    #[test]
    fn legacy_2023_supports_budget_mode_and_temperature_when_thinking_disabled() {
        let cfg = AnthropicConfig::legacy_2023("sk-ant-old");

        let budget_req = ModelRequest {
            model: "claude-sonnet-4-20250514".to_owned(),
            system_prompt: String::new(),
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            max_tokens: 4096,
            temperature: Some(0.5),
            thinking: ThinkingConfig::budget(2048),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };
        let budget_body = build_request_body(&budget_req, &cfg);
        assert_eq!(budget_body["thinking"]["type"], "enabled");
        assert_eq!(budget_body["thinking"]["budget_tokens"], 2048);
        assert!(budget_body.get("temperature").is_none());

        let plain_req = ModelRequest {
            thinking: ThinkingConfig::disabled(),
            ..budget_req
        };
        let plain_body = build_request_body(&plain_req, &cfg);
        assert!(plain_body.get("thinking").is_none());
        assert_eq!(plain_body["temperature"], 0.5);
    }

    #[test]
    fn deepseek_anthropic_compat_preserves_unsigned_thinking_across_tool_calls() {
        let cfg = AnthropicConfig::deepseek_anthropic("sk-ds-secret");
        let call_id = ToolCallId::new("toolu_ds_1").unwrap();
        let req = ModelRequest {
            model: "deepseek-flash".to_owned(),
            system_prompt: "sys".to_owned(),
            messages: vec![
                Message::user_text("check file"),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        text: "unsigned chain of thought".to_owned(),
                        signature: None,
                        redacted: false,
                    },
                    ContentBlock::ToolUse {
                        id: call_id.clone(),
                        name: "read_file".to_owned(),
                        input: json!({"path": "lib.rs"}),
                    },
                ]),
                Message::tool_results(vec![ContentBlock::tool_result_text(call_id, "ok", false)]),
            ],
            tools: Vec::new(),
            max_tokens: 4096,
            temperature: None,
            thinking: ThinkingConfig::budget(2048),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };

        let body = build_request_body(&req, &cfg);
        let assistant_blocks = body["messages"][1]["content"].as_array().unwrap();
        assert_eq!(assistant_blocks[0]["type"], "thinking");
        assert_eq!(assistant_blocks[0]["thinking"], "unsigned chain of thought");
        assert!(assistant_blocks[0].get("signature").is_none());
    }

    #[test]
    fn sse_parser_handles_thinking_refusal_pause_turn_and_context_overflow() {
        let mut parser = AnthropicSseParser::default();
        let frames = [
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":120,"cache_read_input_tokens":800,"cache_creation_input_tokens":50,"output_tokens":1}}}"#,
            ),
            ("ping", r#"{"type":"ping"}"#),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"let me check"}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_part1_"}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_part2"}}"#,
            ),
            (
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            (
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"pause_turn"},"usage":{"output_tokens":45}}"#,
            ),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ];

        let mut collected = Vec::new();
        for (evt, data) in frames {
            collected.extend(parser.feed(evt, data).unwrap());
        }
        assert!(collected.contains(&ModelStreamEvent::ThinkingSignature(
            "sig_part1_".to_owned()
        )));
        assert!(collected.contains(&ModelStreamEvent::ThinkingSignature("sig_part2".to_owned())));
        assert_eq!(
            collected.last(),
            Some(&ModelStreamEvent::Done {
                stop_reason: StopReason::PauseTurn
            })
        );

        let mut refusal_parser = AnthropicSseParser::default();
        refusal_parser
            .feed(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"refusal"}}"#,
            )
            .unwrap();
        let refusal_done = refusal_parser
            .feed("message_stop", r#"{"type":"message_stop"}"#)
            .unwrap();
        assert_eq!(
            refusal_done,
            vec![ModelStreamEvent::Done {
                stop_reason: StopReason::Refusal
            }]
        );

        let mut overflow_parser = AnthropicSseParser::default();
        let err = overflow_parser
            .feed(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"model_context_window_exceeded"}}"#,
            )
            .unwrap_err();
        assert!(err.is_context_overflow());
    }

    #[test]
    fn malformed_non_object_tool_use_input_is_wrapped_as_json_object() {
        let cfg = AnthropicConfig::new("sk-ant-test");
        let req = ModelRequest {
            model: "claude-sonnet-5-6".to_owned(),
            system_prompt: String::new(),
            messages: vec![
                Message::user_text("fix it"),
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: ToolCallId::new("call_bad").unwrap(),
                        name: "edit_file".to_owned(),
                        input: Value::String("{broken json".to_owned()),
                    }],
                },
                Message {
                    role: Role::Tool,
                    content: vec![ContentBlock::tool_result_text(
                        ToolCallId::new("call_bad").unwrap(),
                        "invalid tool JSON arguments",
                        true,
                    )],
                },
            ],
            tools: Vec::new(),
            max_tokens: 1024,
            temperature: None,
            thinking: medal_core::ThinkingConfig::disabled(),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };
        let body = build_request_body(&req, &cfg);
        let tool_input = &body["messages"][1]["content"][0]["input"];
        assert!(tool_input.is_object(), "expected object, got {tool_input}");
        assert_eq!(tool_input["_invalid_input"], "{broken json");
    }

    #[tokio::test]
    async fn anthropic_dedups_v1_path_and_falls_back_to_legacy_auth_headers() {
        use futures::StreamExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for idx in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                // base_url 末尾已有 /v1 时不得拼出 /v1/v1/messages
                assert!(req.starts_with("post /v1/messages "), "{req}");
                if idx == 0 {
                    assert!(req.contains("anthropic-version: 2026-10-21"), "{req}");
                    assert!(req.contains("authorization: bearer sk-legacy"), "{req}");
                    let body =
                        r#"{"error":{"type":"authentication_error","message":"use x-api-key"}}"#;
                    let raw = format!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(raw.as_bytes()).await.unwrap();
                } else {
                    assert!(req.contains("anthropic-version: 2023-06-01"), "{req}");
                    assert!(req.contains("x-api-key: sk-legacy"), "{req}");
                    let body = "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
                    let raw = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(raw.as_bytes()).await.unwrap();
                }
                stream.shutdown().await.unwrap();
            }
        });

        let provider = AnthropicProvider::new(
            AnthropicConfig::new("sk-legacy").with_base_url(format!("http://{addr}/v1")),
        )
        .unwrap();
        let req = ModelRequest {
            model: "claude-sonnet-5-6".to_owned(),
            system_prompt: String::new(),
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            max_tokens: 128,
            temperature: None,
            thinking: medal_core::ThinkingConfig::disabled(),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };
        let mut stream = provider.stream(req).await.unwrap();
        let mut saw_done = false;
        while let Some(evt) = stream.next().await {
            if matches!(evt.unwrap(), ModelStreamEvent::Done { .. }) {
                saw_done = true;
            }
        }
        assert!(saw_done);
    }

    #[test]
    fn encodes_multimodal_images_pdfs_and_tool_result_images() {
        let call_id = ToolCallId::new("call_mm").unwrap();
        let req = ModelRequest {
            model: "claude-sonnet-5-6".to_owned(),
            system_prompt: String::new(),
            messages: vec![
                Message::new(
                    Role::User,
                    vec![
                        ContentBlock::text("Check screenshot and PDF"),
                        ContentBlock::image_base64("image/png", "iVBORw0KGgo="),
                        ContentBlock::document_base64(
                            "application/pdf",
                            "JVBERi0xLjQ=",
                            Some("spec.pdf".to_owned()),
                            None,
                        ),
                    ],
                ),
                Message::assistant(vec![ContentBlock::ToolUse {
                    id: call_id.clone(),
                    name: "read_file".to_owned(),
                    input: json!({"path": "chart.png"}),
                }]),
                Message::tool_results(vec![ContentBlock::ToolResult {
                    tool_use_id: call_id,
                    content: vec![
                        medal_protocol::ToolOutputBlock::text("chart.png (image/png)"),
                        medal_protocol::ToolOutputBlock::image_base64(
                            "image/png",
                            "iVBORw0KGgo=",
                            Some("chart.png".to_owned()),
                        ),
                    ],
                    is_error: false,
                }]),
            ],
            tools: Vec::new(),
            max_tokens: 1024,
            temperature: None,
            thinking: ThinkingConfig::disabled(),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };

        let body = build_request_body(&req, &AnthropicConfig::new("sk-test"));
        assert_eq!(body["messages"][0]["content"][1]["type"], "image");
        assert_eq!(
            body["messages"][0]["content"][1]["source"]["media_type"],
            "image/png"
        );
        assert_eq!(body["messages"][0]["content"][2]["type"], "document");
        assert_eq!(
            body["messages"][0]["content"][2]["source"]["media_type"],
            "application/pdf"
        );
        let tr_content = body["messages"][2]["content"][0]["content"]
            .as_array()
            .unwrap();
        assert_eq!(tr_content[0]["type"], "text");
        assert_eq!(tr_content[1]["type"], "image");
    }

    #[test]
    fn message_event_fallback_exact_output_tokens_and_stream_error_classification() {
        let mut parser = AnthropicSseParser::default();
        let frames = [
            (
                "message",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":100,"output_tokens":4,"cache_read_input_tokens":20,"cache_creation_input_tokens":10}}}"#,
            ),
            (
                "message",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            ),
            (
                "message",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#,
            ),
            (
                "message",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":45}}"#,
            ),
            ("message", r#"{"type":"message_stop"}"#),
        ];

        let mut total_usage = TokenUsage::default();
        let mut text = String::new();
        let mut saw_done = false;
        for (evt, data) in frames {
            for ev in parser.feed(evt, data).unwrap() {
                match ev {
                    ModelStreamEvent::Usage(u) => total_usage.accumulate(&u),
                    ModelStreamEvent::TextDelta(t) => text.push_str(&t),
                    ModelStreamEvent::Done {
                        stop_reason: StopReason::EndTurn,
                    } => saw_done = true,
                    _ => {}
                }
            }
        }
        assert_eq!(text, "hello");
        assert!(saw_done);
        // message_start(4) + message_delta(cumulative 45 -> delta 41) == 45，绝不双计为 49
        assert_eq!(total_usage.output_tokens, 45);
        assert_eq!(total_usage.input_tokens, 100);
        assert_eq!(total_usage.cache_read_tokens, 20);
        assert_eq!(total_usage.cache_write_tokens, 10);

        let mut err_parser = AnthropicSseParser::default();
        assert!(matches!(
            err_parser
                .feed(
                    "message",
                    r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#
                )
                .unwrap_err(),
            ProviderError::Transient {
                status: Some(529),
                ..
            }
        ));
        assert!(matches!(
            err_parser
                .feed(
                    "error",
                    r#"{"type":"error","error":{"type":"server_error","message":"oops"}}"#
                )
                .unwrap_err(),
            ProviderError::Transient { .. }
        ));
        assert!(matches!(
            err_parser
                .feed(
                    "error",
                    r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#
                )
                .unwrap_err(),
            ProviderError::RateLimited { .. }
        ));
    }

    #[test]
    fn enforces_budget_tokens_below_max_tokens_and_rebuilds_legacy_2023_body() {
        let legacy_cfg = AnthropicConfig::legacy_2023("sk-old");

        // budget_tokens >= max_tokens 自动钳位为 max_tokens - 1
        let clamped_req = ModelRequest {
            model: "claude-sonnet-4".to_owned(),
            system_prompt: "sys".to_owned(),
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            max_tokens: 2048,
            temperature: None,
            thinking: ThinkingConfig::budget(4096),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Extended,
            cache_key: None,
        };
        let clamped_body = build_request_body(&clamped_req, &legacy_cfg);
        assert_eq!(clamped_body["thinking"]["budget_tokens"], 2047);
        // 2023-06-01 未配 extended-cache-ttl beta 头时必须剥离 ttl: "1h"
        assert!(
            clamped_body["system"][0]["cache_control"]
                .get("ttl")
                .is_none()
        );

        // 配了 extended-cache-ttl beta 头时保留 ttl: "1h"
        let beta_legacy = legacy_cfg
            .clone()
            .with_beta_header("extended-cache-ttl-2025-04-11");
        let beta_body = build_request_body(&clamped_req, &beta_legacy);
        assert_eq!(beta_body["system"][0]["cache_control"]["ttl"], "1h");

        // max_tokens <= 1024 时关闭 budget thinking，防止 Anthropic 400
        let tiny_req = ModelRequest {
            max_tokens: 1024,
            ..clamped_req.clone()
        };
        let tiny_body = build_request_body(&tiny_req, &legacy_cfg);
        assert!(tiny_body.get("thinking").is_none());

        // 2023-06-01 剥离 adaptive thinking 与 output_config.effort
        let adaptive_req = ModelRequest {
            max_tokens: 4096,
            thinking: ThinkingConfig::adaptive(ReasoningEffort::XHigh),
            ..clamped_req
        };
        let legacy_adaptive = build_request_body(&adaptive_req, &legacy_cfg);
        assert!(legacy_adaptive.get("thinking").is_none());
        assert!(legacy_adaptive.get("output_config").is_none());

        // 2026-10-21 将不支持的 XHigh 规范化为 "high"，Max 保持为 "max"
        let modern_cfg = AnthropicConfig::new("sk-modern");
        let modern_xhigh = build_request_body(&adaptive_req, &modern_cfg);
        assert_eq!(modern_xhigh["output_config"]["effort"], "high");

        let max_req = ModelRequest {
            thinking: ThinkingConfig::adaptive(ReasoningEffort::Max),
            ..adaptive_req
        };
        let modern_max = build_request_body(&max_req, &modern_cfg);
        assert_eq!(modern_max["output_config"]["effort"], "max");
    }

    #[tokio::test]
    async fn anthropic_remembers_downgrade_rebuilds_body_and_preserves_query_params() {
        use futures::StreamExt;
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hit_count = Arc::new(AtomicUsize::new(0));
        let hit_count_bg = Arc::clone(&hit_count);

        tokio::spawn(async move {
            // 总共应仅收到 3 个请求：第 1 次 2026 失败 + 第 2 次 2023 降级成功 + 第 3 次直接走 2023（不再试 2026！）
            for idx in 0..3 {
                let (mut stream, _) = listener.accept().await.unwrap();
                hit_count_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 8192];
                let n = stream.read(&mut buf).await.unwrap();
                let raw_req = String::from_utf8_lossy(&buf[..n]).into_owned();
                let (head, body_str) = raw_req.split_once("\r\n\r\n").unwrap_or((&raw_req, ""));
                let head_lower = head.to_ascii_lowercase();
                // 必须完整保留 ?api-version=2025-01&tenant=acme 查询参数
                assert!(
                    head_lower.starts_with("post /v1/messages?api-version=2025-01&tenant=acme "),
                    "query params lost: {head}"
                );
                let parsed: Value = serde_json::from_str(body_str).unwrap();

                if idx == 0 {
                    assert!(head_lower.contains("anthropic-version: 2026-10-21"));
                    assert_eq!(parsed["thinking"]["type"], "adaptive");
                    assert_eq!(parsed["output_config"]["effort"], "high");
                    assert_eq!(parsed["system"][0]["cache_control"]["ttl"], "1h");
                    let err_body = r#"{"error":{"type":"invalid_request_error","message":"unsupported version"}}"#;
                    let resp = format!(
                        "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                        err_body.len()
                    );
                    stream.write_all(resp.as_bytes()).await.unwrap();
                } else {
                    // idx 1（首次降级）和 idx 2（记忆降级后第二次调用）都必须使用 2023-06-01 + x-api-key 且剥离不兼容字段
                    assert!(
                        head_lower.contains("anthropic-version: 2023-06-01"),
                        "{head}"
                    );
                    assert!(head_lower.contains("x-api-key: sk-downgrade"), "{head}");
                    assert!(
                        parsed.get("thinking").is_none(),
                        "adaptive thinking not stripped: {parsed}"
                    );
                    assert!(
                        parsed.get("output_config").is_none(),
                        "output_config not stripped: {parsed}"
                    );
                    assert!(
                        parsed["system"][0]["cache_control"].get("ttl").is_none(),
                        "1h ttl not stripped: {parsed}"
                    );
                    let sse = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\ndata: {\"type\":\"message_stop\"}";
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                        sse.len()
                    );
                    stream.write_all(resp.as_bytes()).await.unwrap();
                }
                stream.shutdown().await.unwrap();
            }
        });

        let provider = AnthropicProvider::new(
            AnthropicConfig::new("sk-downgrade")
                .with_base_url(format!("http://{addr}/v1?api-version=2025-01&tenant=acme")),
        )
        .unwrap();
        let req = ModelRequest {
            model: "claude-sonnet-5-6".to_owned(),
            system_prompt: "sys".to_owned(),
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            max_tokens: 4096,
            temperature: None,
            thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Extended,
            cache_key: None,
        };

        // 第 1 次调用触发降级（2 次 HTTP 往返），末尾无 \n\n 也应通过 EOF flush 正常收到 Done
        let mut s1 = provider.stream(req.clone()).await.unwrap();
        let mut done1 = false;
        while let Some(ev) = s1.next().await {
            if matches!(ev.unwrap(), ModelStreamEvent::Done { .. }) {
                done1 = true;
            }
        }
        assert!(done1);

        // 第 2 次调用直接走已记忆的 2023-06-01（仅 1 次 HTTP 往返）
        let mut s2 = provider.stream(req).await.unwrap();
        let mut done2 = false;
        while let Some(ev) = s2.next().await {
            if matches!(ev.unwrap(), ModelStreamEvent::Done { .. }) {
                done2 = true;
            }
        }
        assert!(done2);
        assert_eq!(hit_count.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn parses_prefixed_legacy_api_versions_and_places_cache_breakpoint_before_system_reminder() {
        // 1. 显式 YYYY-MM-DD 解析：bedrock/vertex 2023 版本必须识别为 legacy，现代版本识别为 modern
        assert!(is_legacy_2023_api_version("2023-06-01"));
        assert!(is_legacy_2023_api_version("bedrock-2023-05-31"));
        assert!(is_legacy_2023_api_version("vertex-2023-10-16"));
        assert!(is_legacy_2023_api_version("unknown-version"));
        assert!(!is_legacy_2023_api_version("2026-10-21"));
        assert!(!is_legacy_2023_api_version("bedrock-2026-10-21"));
        assert!(!is_legacy_2023_api_version("2027-01-01"));

        // 2. /plan 注入的 <system_reminder> 紧跟在 tool_result 之后合并到同一 user 消息时，
        //    cache_control 必须放在 tool_result 上而非临时 <system_reminder> 块上
        let cfg = AnthropicConfig::new("sk-ant-plan");
        let call_id = ToolCallId::new("toolu_plan_1").unwrap();
        let req_merged = ModelRequest {
            model: "claude-opus-5-6".to_owned(),
            system_prompt: "sys".to_owned(),
            messages: vec![
                Message::user_text("draft plan"),
                Message::assistant(vec![ContentBlock::ToolUse {
                    id: call_id.clone(),
                    name: "read_file".to_owned(),
                    input: json!({"path": "lib.rs"}),
                }]),
                Message::tool_results(vec![ContentBlock::tool_result_text(
                    call_id,
                    "file content",
                    false,
                )]),
                Message::user_text("<system_reminder>Plan mode active</system_reminder>"),
            ],
            tools: Vec::new(),
            max_tokens: 4096,
            temperature: None,
            thinking: ThinkingConfig::disabled(),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Extended,
            cache_key: None,
        };
        let body_merged = build_request_body(&req_merged, &cfg);
        let merged_blocks = body_merged["messages"][2]["content"].as_array().unwrap();
        assert_eq!(merged_blocks.len(), 2);
        assert_eq!(merged_blocks[0]["type"], "tool_result");
        assert_eq!(merged_blocks[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(merged_blocks[0]["cache_control"]["ttl"], "1h");
        assert!(
            merged_blocks[1].get("cache_control").is_none(),
            "<system_reminder> must not carry cache_control: {merged_blocks:?}"
        );

        // 3. 若最后一条 user 消息仅包含 <system_reminder>，断点回退至前一条消息的最后一个可缓存块
        let req_solo = ModelRequest {
            messages: vec![
                Message::user_text("hello"),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        text: "thought".to_owned(),
                        signature: Some("sig_1".to_owned()),
                        redacted: false,
                    },
                    ContentBlock::Text {
                        text: "answer".to_owned(),
                    },
                ]),
                Message::user_text("<system_reminder>Plan mode reminder</system_reminder>"),
            ],
            ..req_merged
        };
        let body_solo = build_request_body(&req_solo, &cfg);
        let prev_blocks = body_solo["messages"][1]["content"].as_array().unwrap();
        assert!(prev_blocks[0].get("cache_control").is_none());
        assert_eq!(prev_blocks[1]["cache_control"]["type"], "ephemeral");
        let reminder_blocks = body_solo["messages"][2]["content"].as_array().unwrap();
        assert!(reminder_blocks[0].get("cache_control").is_none());
    }

    #[tokio::test]
    async fn anthropic_does_not_downgrade_on_context_overflow_or_invalid_tool_schema() {
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        assert!(!should_attempt_legacy_2023_fallback(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000"}}"#
        ));
        assert!(!should_attempt_legacy_2023_fallback(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"invalid_request_error","message":"tools.0.input_schema: invalid JSON schema"}}"#
        ));
        assert!(should_attempt_legacy_2023_fallback(
            reqwest::StatusCode::BAD_REQUEST,
            r#"{"error":{"type":"invalid_request_error","message":"output_config: Extra inputs are not permitted"}}"#
        ));
        assert!(should_attempt_legacy_2023_fallback(
            reqwest::StatusCode::UNAUTHORIZED,
            r#"{"error":{"type":"authentication_error","message":"invalid x-api-key"}}"#
        ));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            hits_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            let err_body = r#"{"error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000"}}"#;
            let resp = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                err_body.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        });

        let provider = AnthropicProvider::new(
            AnthropicConfig::new("sk-no-downgrade").with_base_url(format!("http://{addr}")),
        )
        .unwrap();
        let req = ModelRequest {
            model: "claude-opus-5-6".to_owned(),
            system_prompt: String::new(),
            messages: vec![Message::user_text("too long")],
            tools: Vec::new(),
            max_tokens: 1024,
            temperature: None,
            thinking: ThinkingConfig::disabled(),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };
        let Err(err) = provider.stream(req).await else {
            panic!("expected context overflow error");
        };
        assert!(err.is_context_overflow(), "got: {err:?}");
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "context overflow 400 must not trigger legacy 2023 retry"
        );
    }

    #[test]
    fn finish_on_eof_completes_gracefully_after_message_delta_but_rejects_unclosed_block() {
        // 1. 代理在 content_block_stop + message_delta 后、message_stop 前断开：优雅补发 Done
        let mut clean = AnthropicSseParser::default();
        for (evt, data) in [
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}"#,
            ),
            (
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            (
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":12}}"#,
            ),
        ] {
            let _ = clean.feed(evt, data).unwrap();
        }
        assert_eq!(
            clean.finish_on_eof(),
            vec![ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn
            }]
        );
        // 重复调用幂等，不重复发 Done
        assert_eq!(clean.finish_on_eof(), []);

        // 2. 内容块尚未收到 content_block_stop 即发生 EOF：绝不伪造 Done
        let mut mid_block = AnthropicSseParser::default();
        for (evt, data) in [
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"half"}}"#,
            ),
            (
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
            ),
        ] {
            let _ = mid_block.feed(evt, data).unwrap();
        }
        assert_eq!(mid_block.finish_on_eof(), []);

        // 3. 所有块已闭合但未收到 message_delta（无 stop_reason）：绝不伪造 Done
        let mut no_reason = AnthropicSseParser::default();
        for (evt, data) in [
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            ),
            (
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
        ] {
            let _ = no_reason.feed(evt, data).unwrap();
        }
        assert_eq!(no_reason.finish_on_eof(), []);

        // 4. 空字符串或纯空白 stop_reason 不得让 finish_on_eof 伪造 Done
        for blank_reason in ["", "   "] {
            let mut blank = AnthropicSseParser::default();
            let _ = blank
                .feed(
                    "content_block_start",
                    r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
                )
                .unwrap();
            let _ = blank
                .feed(
                    "content_block_stop",
                    r#"{"type":"content_block_stop","index":0}"#,
                )
                .unwrap();
            let delta = json!({
                "type": "message_delta",
                "delta": { "stop_reason": blank_reason }
            })
            .to_string();
            let _ = blank.feed("message_delta", &delta).unwrap();
            assert_eq!(
                blank.finish_on_eof(),
                [],
                "blank stop_reason {blank_reason:?} must not allow finish_on_eof to emit Done"
            );
        }
    }

    #[test]
    fn consecutive_assistant_messages_with_thinking_insert_synthetic_user_separator() {
        let call_id = ToolCallId::new("toolu_seq_1").unwrap();
        let req = ModelRequest {
            model: "claude-sonnet-5-6".to_owned(),
            system_prompt: String::new(),
            messages: vec![
                medal_protocol::Message::user_text("start"),
                medal_protocol::Message::new(
                    Role::Assistant,
                    vec![
                        ContentBlock::Thinking {
                            text: "first thought".to_owned(),
                            signature: Some("sig_1".to_owned()),
                            redacted: false,
                        },
                        ContentBlock::Text {
                            text: "first answer".to_owned(),
                        },
                    ],
                ),
                medal_protocol::Message::new(
                    Role::Assistant,
                    vec![
                        ContentBlock::Thinking {
                            text: "second thought".to_owned(),
                            signature: Some("sig_2".to_owned()),
                            redacted: false,
                        },
                        ContentBlock::Text {
                            text: "second answer".to_owned(),
                        },
                        ContentBlock::ToolUse {
                            id: call_id,
                            name: "read_file".to_owned(),
                            input: json!({"path": "lib.rs"}),
                        },
                    ],
                ),
            ],
            tools: Vec::new(),
            max_tokens: 1024,
            temperature: None,
            thinking: medal_core::ThinkingConfig::disabled(),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };

        let body = build_request_body(&req, &AnthropicConfig::new("sk-ant-test"));
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(
            msgs.len(),
            4,
            "expected user, assistant, synthetic user, assistant: {msgs:?}"
        );
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"][0]["type"], "thinking");
        assert_eq!(msgs[1]["content"][0]["thinking"], "first thought");
        assert_eq!(msgs[1]["content"][1]["type"], "text");
        assert_eq!(msgs[1]["content"][1]["text"], "first answer");

        assert_eq!(msgs[2]["role"], "user");
        assert_eq!(
            msgs[2]["content"],
            json!([{"type": "text", "text": "Continue."}])
        );

        assert_eq!(msgs[3]["role"], "assistant");
        assert_eq!(msgs[3]["content"][0]["type"], "thinking");
        assert_eq!(msgs[3]["content"][0]["thinking"], "second thought");
        assert_eq!(msgs[3]["content"][1]["type"], "text");
        assert_eq!(msgs[3]["content"][1]["text"], "second answer");
        assert_eq!(msgs[3]["content"][2]["type"], "tool_use");
        assert_eq!(msgs[3]["content"][2]["name"], "read_file");
    }

    struct StubSpecTool;

    #[async_trait]
    impl medal_core::Tool for StubSpecTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "read_file".to_owned(),
                description: "read".to_owned(),
                input_schema: json!({"type":"object"}),
                concurrency: ConcurrencySafety::ReadOnlyParallel,
                capability: CapabilityKind::FsRead,
            }
        }

        async fn execute(
            &self,
            _ctx: medal_core::ToolContext,
            _input: Value,
        ) -> Result<medal_core::ToolOutput, medal_core::ToolError> {
            Ok(medal_core::ToolOutput::text("ok"))
        }
    }
}
