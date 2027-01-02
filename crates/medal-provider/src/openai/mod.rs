//! OpenAI Chat Completions 及其兼容生态（DeepSeek、OpenRouter、Ollama、vLLM）流式适配器。
//!
//! 除传统 OpenAI 端点外，通过声明式方言枚举覆盖全部主流差异：
//! - **系统角色开关**：`"system"` vs `"developer"`（新版 OpenAI 推理模型）；
//! - **推理参数与历史回传**：支持 `reasoning_effort` 或 DeepSeek `thinking: { "type": "enabled" }`，
//!   并在配置 [`ReasoningHistoryPolicy::PreserveReasoningContent`] 时自动在 `Role::Assistant`
//!   回传 `reasoning_content`（解决 DeepSeek V4.1 Flash 在多轮工具调用时丢思考报错 HTTP 400 的问题）；
//! - **采样温度护栏**：支持推理模式自动省略 `temperature`；
//! - **`cached_tokens` 去重换算**与工具调用按 `index` 增量拼接。

mod request;
mod stream;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    BoxStream, CoreError, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities,
    ProviderError,
};

pub(crate) use self::request::{build_request_body, encode_request_body};
pub(crate) use self::stream::OpenAiSseParser;
use crate::http::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_SSE_IDLE_TIMEOUT, HttpClientConfig, MAX_ERROR_BODY_BYTES,
    apply_safe_extra_headers, build_http_client_for_url_with_config, classify_http_error,
    drive_sse_stream_with_options_into, map_reqwest_error, read_bounded_text_lossy,
    redact_headers_for_debug, redact_url_for_debug,
};

/// 发送系统提示词时使用的角色名。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SystemRole {
    /// 经典 `"system"`（DeepSeek、OpenRouter、Ollama 等兼容端点通用）。
    #[default]
    System,
    /// OpenAI 新一代模型使用的 `"developer"` 角色。
    Developer,
}

impl SystemRole {
    const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Developer => "developer",
        }
    }
}

/// 限制最大输出长度时使用的请求字段名。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MaxTokensField {
    /// 通用 `"max_tokens"`。
    #[default]
    MaxTokens,
    /// OpenAI 推理模型要求使用的 `"max_completion_tokens"`。
    MaxCompletionTokens,
}

/// Chat Completions 协议下发送推理开关/强度的线格式方言。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ChatReasoningStyle {
    /// 发送顶层 `"reasoning_effort": "low"|"medium"|...`。
    #[default]
    ReasoningEffort,
    /// 发送 DeepSeek 样式的 `"thinking": { "type": "enabled"|"disabled" }`。
    DeepSeekThinking,
    /// 不发送任何推理字段（适用于纯对话/不支持推理开关的网关）。
    None,
}

/// 是否向线协议发送 `temperature` 字段的策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum TemperaturePolicy {
    /// 只要请求里携带了 `temperature` 就始终发送。
    AlwaysSend,
    /// 当开启推理思考或使用 `max_completion_tokens` 时自动省略 `temperature`（默认安全策略）。
    #[default]
    OmitWhenReasoning,
    /// 永远不发送 `temperature`。
    AlwaysOmit,
}

/// 在多轮工具循环中回传 `Role::Assistant` 时是否附带历史推理内容。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReasoningHistoryPolicy {
    /// 不在 `messages` 中回传历史推理文本（OpenAI Chat 默认行为）。
    #[default]
    Drop,
    /// 在助手消息中回传 `"reasoning_content"` 字段（DeepSeek V4.1 Flash + Tool Calling 必需）。
    PreserveReasoningContent,
}

/// [`OpenAiProvider`] 连接与方言配置（自定义 `Debug` 自动脱敏密钥）。
#[derive(Clone, PartialEq, Eq)]
pub struct OpenAiConfig {
    /// 可选 Bearer Token（本地 Ollama / vLLM 可置为 `None`）。
    pub api_key: Option<String>,
    /// API 基础 URL（默认 `https://api.openai.com/v1`）。
    pub base_url: String,
    /// 可选组织 ID 请求头（`OpenAI-Organization`）。
    pub organization: Option<String>,
    /// 额外透传 HTTP 请求头（使用 `BTreeMap` 保持确定性）。
    pub extra_headers: BTreeMap<String, String>,
    /// 系统提示词线协议角色名（`system` vs `developer`）。
    pub system_role: SystemRole,
    /// 输出上限字段名（`max_tokens` vs `max_completion_tokens`）。
    pub max_tokens_field: MaxTokensField,
    /// 推理参数线格式方言。
    pub reasoning_style: ChatReasoningStyle,
    /// `temperature` 发送策略。
    pub temperature_policy: TemperaturePolicy,
    /// 历史助手推理块回传策略。
    pub reasoning_history: ReasoningHistoryPolicy,
    /// 是否在流式请求中附带 `stream_options.include_usage` 以回收 Token 计费。
    pub include_stream_usage: bool,
    /// 当请求携带 `cache_key` 且开启缓存时，是否发送 `prompt_cache_key`。
    pub send_prompt_cache_key: bool,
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

impl OpenAiConfig {
    /// 使用 API Key 构造默认 OpenAI Chat Completions 配置。
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: Some(api_key.into()),
            base_url: "https://api.openai.com/v1".to_owned(),
            organization: None,
            extra_headers: BTreeMap::new(),
            system_role: SystemRole::System,
            max_tokens_field: MaxTokensField::MaxTokens,
            reasoning_style: ChatReasoningStyle::ReasoningEffort,
            temperature_policy: TemperaturePolicy::OmitWhenReasoning,
            reasoning_history: ReasoningHistoryPolicy::Drop,
            include_stream_usage: true,
            send_prompt_cache_key: true,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            request_timeout: None,
            ca_cert_path: None,
            proxy_url: None,
            capabilities: ProviderCapabilities::default(),
        }
    }

    /// 构造面向 DeepSeek 官方端点（如 `deepseek-flash` / DeepSeek-V4.1-Flash-1214）的预设配置。
    ///
    /// 自动开启 [`ReasoningHistoryPolicy::PreserveReasoningContent`] 与
    /// [`ChatReasoningStyle::DeepSeekThinking`]，避免多轮工具调用时丢失推理上下文报 HTTP 400。
    pub fn deepseek(api_key: impl Into<String>) -> Self {
        Self {
            api_key: Some(api_key.into()),
            base_url: "https://api.deepseek.com".to_owned(),
            organization: None,
            extra_headers: BTreeMap::new(),
            system_role: SystemRole::System,
            max_tokens_field: MaxTokensField::MaxTokens,
            reasoning_style: ChatReasoningStyle::DeepSeekThinking,
            temperature_policy: TemperaturePolicy::OmitWhenReasoning,
            reasoning_history: ReasoningHistoryPolicy::PreserveReasoningContent,
            include_stream_usage: true,
            send_prompt_cache_key: false,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            request_timeout: None,
            ca_cert_path: None,
            proxy_url: None,
            capabilities: ProviderCapabilities::deepseek_v4_1_flash(),
        }
    }

    /// 构造无密钥本地推理服务配置（例如 Ollama `http://localhost:11434/v1` 或 vLLM）。
    pub fn local(base_url: impl Into<String>) -> Self {
        Self {
            api_key: None,
            base_url: base_url.into(),
            organization: None,
            extra_headers: BTreeMap::new(),
            system_role: SystemRole::System,
            max_tokens_field: MaxTokensField::MaxTokens,
            reasoning_style: ChatReasoningStyle::None,
            temperature_policy: TemperaturePolicy::AlwaysSend,
            reasoning_history: ReasoningHistoryPolicy::Drop,
            include_stream_usage: true,
            send_prompt_cache_key: false,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            request_timeout: None,
            ca_cert_path: None,
            proxy_url: None,
            capabilities: ProviderCapabilities {
                supports_prompt_cache: false,
                ..ProviderCapabilities::default()
            },
        }
    }

    /// 链式覆盖端点 URL（兼容 DeepSeek / OpenRouter / Fireworks / 自建网关）。
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// 链式设置系统提示词角色名。
    #[must_use]
    pub const fn with_system_role(mut self, role: SystemRole) -> Self {
        self.system_role = role;
        self
    }

    /// 链式设置最大输出 Token 字段名。
    #[must_use]
    pub const fn with_max_tokens_field(mut self, field: MaxTokensField) -> Self {
        self.max_tokens_field = field;
        self
    }

    /// 链式设置推理参数格式方言。
    #[must_use]
    pub const fn with_reasoning_style(mut self, style: ChatReasoningStyle) -> Self {
        self.reasoning_style = style;
        self
    }

    /// 链式设置历史助手推理块回传策略。
    #[must_use]
    pub const fn with_reasoning_history(mut self, history: ReasoningHistoryPolicy) -> Self {
        self.reasoning_history = history;
        self
    }

    /// 链式设置采样温度发送策略。
    #[must_use]
    pub const fn with_temperature_policy(mut self, policy: TemperaturePolicy) -> Self {
        self.temperature_policy = policy;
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

    /// 链式设置企业私有 CA 证书 PEM 路径。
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

    /// 批量应用共享 [`HttpClientConfig`] 中的超时、企业网络与透传头设置。
    #[must_use]
    pub fn with_http_config(mut self, http: &HttpClientConfig) -> Self {
        self.connect_timeout = http.connect_timeout;
        self.idle_timeout = http.idle_timeout;
        self.request_timeout = http.request_timeout;
        self.extra_headers.extend(http.extra_headers.clone());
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
            api_version: None,
            ca_cert_path: self.ca_cert_path.clone(),
            proxy_url: self.proxy_url.clone(),
        }
    }
}

impl fmt::Debug for OpenAiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers = redact_headers_for_debug(&self.extra_headers);
        let redacted_proxy = self.proxy_url.as_deref().map(redact_url_for_debug);
        f.debug_struct("OpenAiConfig")
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("base_url", &self.base_url)
            .field("organization", &self.organization)
            .field("extra_headers", &redacted_headers)
            .field("system_role", &self.system_role)
            .field("max_tokens_field", &self.max_tokens_field)
            .field("reasoning_style", &self.reasoning_style)
            .field("temperature_policy", &self.temperature_policy)
            .field("reasoning_history", &self.reasoning_history)
            .field("include_stream_usage", &self.include_stream_usage)
            .field("send_prompt_cache_key", &self.send_prompt_cache_key)
            .field("connect_timeout", &self.connect_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("ca_cert_path", &self.ca_cert_path)
            .field("proxy_url", &redacted_proxy)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

/// 原生对接 OpenAI Chat Completions 及兼容接口的 [`ModelProvider`] 实现。
#[derive(Clone)]
pub struct OpenAiProvider {
    config: OpenAiConfig,
    client: reqwest::Client,
}

impl fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl OpenAiProvider {
    /// 创建 [`OpenAiProvider`] 实例并初始化连接池。
    pub fn new(config: OpenAiConfig) -> Result<Self, CoreError> {
        if config.base_url.trim().is_empty() {
            return Err(CoreError::Config {
                message: "openai base_url must not be empty".to_owned(),
            });
        }
        let client =
            build_http_client_for_url_with_config(&config.http_client_config(), &config.base_url)?;
        Self::with_client(config, client)
    }

    /// 使用调用方提供的共享 [`reqwest::Client`] 构造 [`OpenAiProvider`]，复用连接池。
    pub fn with_client(config: OpenAiConfig, client: reqwest::Client) -> Result<Self, CoreError> {
        if config.base_url.trim().is_empty() {
            return Err(CoreError::Config {
                message: "openai base_url must not be empty".to_owned(),
            });
        }
        Ok(Self { config, client })
    }

    /// 返回底层共享 [`reqwest::Client`] 引用。
    pub const fn client(&self) -> &reqwest::Client {
        &self.client
    }
}

#[async_trait]
impl ModelProvider for OpenAiProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        self.config.capabilities.clone()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        self.stream_shared(Arc::new(request)).await
    }

    async fn stream_shared(
        &self,
        request: Arc<ModelRequest>,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        let url = crate::gateway::endpoint(&self.config.base_url, "chat/completions")?;
        let config = self.config.clone();
        let body =
            crate::http::encode_request_bytes(move || encode_request_body(&request, &config))
                .await?;

        let mut req_builder = self
            .client
            .post(url)
            .header("content-type", "application/json");
        if let Some(req_timeout) = self.config.request_timeout {
            req_builder = req_builder.timeout(req_timeout);
        }

        if let Some(key) = &self.config.api_key
            && !key.is_empty()
        {
            req_builder = req_builder.bearer_auth(key);
        }
        if let Some(org) = &self.config.organization {
            req_builder = req_builder.header("OpenAI-Organization", org);
        }
        req_builder = apply_safe_extra_headers(req_builder, &self.config.extra_headers);

        let response = req_builder
            .body(body)
            .send()
            .await
            .map_err(map_reqwest_error)?;

        let status = response.status();
        if !status.is_success() {
            let headers = response.headers().clone();
            let err_body = read_bounded_text_lossy(response, MAX_ERROR_BODY_BYTES).await;
            return Err(classify_http_error(status, &headers, &err_body));
        }

        Ok(drive_sse_stream_with_options_into(
            response,
            OpenAiSseParser::default(),
            self.config.idle_timeout,
            |parser, _evt, data, out| parser.feed_into(data, out),
            OpenAiSseParser::finish_on_eof,
        ))
    }
}
