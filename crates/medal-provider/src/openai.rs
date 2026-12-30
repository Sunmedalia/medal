//! OpenAI Chat Completions 及其兼容生态（DeepSeek、OpenRouter、Ollama、vLLM）流式适配器。
//!
//! 除传统 OpenAI 端点外，通过声明式方言枚举覆盖全部主流差异：
//! - **系统角色开关**：`"system"` vs `"developer"`（新版 OpenAI 推理模型）；
//! - **推理参数与历史回传**：支持 `reasoning_effort` 或 DeepSeek `thinking: { "type": "enabled" }`，
//!   并在配置 [`ReasoningHistoryPolicy::PreserveReasoningContent`] 时自动在 `Role::Assistant`
//!   回传 `reasoning_content`（解决 DeepSeek V4.1 Flash 在多轮工具调用时丢思考报错 HTTP 400 的问题）；
//! - **采样温度护栏**：支持推理模式自动省略 `temperature`；
//! - **`cached_tokens` 去重换算**与工具调用按 `index` 增量拼接。

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    BoxStream, CoreError, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities,
    ProviderError, ReasoningEffort,
};
use medal_protocol::{ContentBlock, Role, StopReason, TokenUsage, ToolCallId};
use serde_json::{Value, json};

use crate::http::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_SSE_IDLE_TIMEOUT, HttpClientConfig, MAX_ERROR_BODY_BYTES,
    apply_safe_extra_headers, build_http_client_for_url_with_config, classify_http_error,
    classify_stream_error, drive_sse_stream_with_options, join_text_blocks, join_thinking_blocks,
    map_reqwest_error, normalize_tool_use_input, read_bounded_text_lossy, redact_headers_for_debug,
    redact_url_for_debug, render_tool_output_with_status, resolve_media_to_data_url,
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
        let url = crate::gateway::endpoint(&self.config.base_url, "chat/completions")?;
        let config = self.config.clone();
        let body =
            crate::http::encode_request(move || build_request_body(&request, &config)).await?;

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

        Ok(drive_sse_stream_with_options(
            response,
            OpenAiSseParser::default(),
            self.config.idle_timeout,
            |parser, _evt, data| parser.feed(data),
            OpenAiSseParser::finish_on_eof,
        ))
    }
}

// =============================================================================
// 纯函数线协议构造（Build Request Body）
// =============================================================================

/// 将标准 [`ModelRequest`] 转换为 OpenAI Chat Completions JSON 请求体。
pub(crate) fn build_request_body(request: &ModelRequest, config: &OpenAiConfig) -> Value {
    let mut wire_messages = Vec::new();
    if !request.system_prompt.is_empty() {
        wire_messages.push(json!({
            "role": config.system_role.as_str(),
            "content": request.system_prompt
        }));
    }

    for msg in &request.messages {
        append_wire_message(msg, config, &mut wire_messages);
    }

    let mut root = serde_json::Map::new();
    root.insert("model".to_owned(), json!(request.model));
    root.insert("messages".to_owned(), Value::Array(wire_messages));
    root.insert("stream".to_owned(), json!(true));

    let max_field = match config.max_tokens_field {
        MaxTokensField::MaxTokens => "max_tokens",
        MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
    };
    root.insert(max_field.to_owned(), json!(request.max_tokens));

    if config.include_stream_usage {
        root.insert(
            "stream_options".to_owned(),
            json!({ "include_usage": true }),
        );
    }

    match config.reasoning_style {
        ChatReasoningStyle::ReasoningEffort => {
            if let Some(effort) = request.thinking.effort {
                root.insert(
                    "reasoning_effort".to_owned(),
                    json!(normalize_openai_chat_effort(effort)),
                );
            }
        }
        ChatReasoningStyle::DeepSeekThinking => {
            let mode_str = if request.thinking.is_enabled() {
                "enabled"
            } else {
                "disabled"
            };
            root.insert("thinking".to_owned(), json!({ "type": mode_str }));
        }
        ChatReasoningStyle::None => {}
    }

    let allow_temp = match config.temperature_policy {
        TemperaturePolicy::AlwaysSend => true,
        TemperaturePolicy::OmitWhenReasoning => {
            !request.thinking.is_enabled()
                && config.max_tokens_field != MaxTokensField::MaxCompletionTokens
        }
        TemperaturePolicy::AlwaysOmit => false,
    };
    if allow_temp && let Some(temp) = request.temperature {
        root.insert("temperature".to_owned(), json!(temp));
    }

    if config.send_prompt_cache_key
        && request.enable_prompt_cache
        && let Some(key) = &request.cache_key
    {
        root.insert("prompt_cache_key".to_owned(), json!(key));
    }

    if !request.tools.is_empty() {
        let tools_json: Vec<Value> = request
            .tools
            .iter()
            .map(|spec| {
                json!({
                    "type": "function",
                    "function": {
                        "name": spec.name,
                        "description": spec.description,
                        "parameters": spec.input_schema
                    }
                })
            })
            .collect();
        root.insert("tools".to_owned(), Value::Array(tools_json));
    }

    Value::Object(root)
}

fn append_openai_user_message(blocks: &[ContentBlock], wire_messages: &mut Vec<Value>) {
    let has_media = blocks.iter().any(|b| {
        matches!(
            b,
            ContentBlock::Image { .. } | ContentBlock::Document { .. }
        )
    });
    if has_media {
        let mut parts = Vec::new();
        for block in blocks {
            match block {
                ContentBlock::Text { text } if !text.is_empty() => {
                    parts.push(json!({ "type": "text", "text": text }));
                }
                ContentBlock::Image {
                    media_type,
                    source,
                    detail,
                } => {
                    if let Some(url) = resolve_media_to_data_url(media_type, source) {
                        let mut img = serde_json::Map::new();
                        img.insert("url".to_owned(), json!(url));
                        if let Some(d) = detail {
                            img.insert("detail".to_owned(), json!(d));
                        }
                        parts.push(json!({
                            "type": "image_url",
                            "image_url": Value::Object(img)
                        }));
                    }
                }
                ContentBlock::Document {
                    media_type,
                    source,
                    title,
                    extracted_text,
                } => {
                    if media_type.eq_ignore_ascii_case("application/pdf")
                        && let Some(data_url) = resolve_media_to_data_url(media_type, source)
                    {
                        parts.push(json!({
                            "type": "file",
                            "file": {
                                "filename": title.as_deref().unwrap_or("document.pdf"),
                                "file_data": data_url
                            }
                        }));
                    } else if let Some(text) = extracted_text {
                        let label = title.as_deref().unwrap_or(media_type.as_str());
                        parts.push(json!({
                            "type": "text",
                            "text": format!("[Document: {label}]\n{text}")
                        }));
                    }
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            wire_messages.push(json!({ "role": "user", "content": parts }));
        }
    } else {
        let text = join_text_blocks(blocks);
        if !text.is_empty() {
            wire_messages.push(json!({ "role": "user", "content": text }));
        }
    }
}

fn append_wire_message(
    msg: &medal_protocol::Message,
    config: &OpenAiConfig,
    wire_messages: &mut Vec<Value>,
) {
    match msg.role {
        Role::System => {
            let text = join_text_blocks(&msg.content);
            if !text.is_empty() {
                wire_messages.push(json!({
                    "role": config.system_role.as_str(),
                    "content": text
                }));
            }
        }
        Role::User => append_openai_user_message(&msg.content, wire_messages),
        Role::Assistant => {
            let text = join_text_blocks(&msg.content);
            let tool_calls: Vec<Value> = msg
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, name, input } => Some(json!({
                        "id": id.as_str(),
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": normalize_tool_use_input(input).to_string()
                        }
                    })),
                    _ => None,
                })
                .collect();

            let mut obj = serde_json::Map::new();
            obj.insert("role".to_owned(), json!("assistant"));

            if config.reasoning_history == ReasoningHistoryPolicy::PreserveReasoningContent {
                let reasoning = join_thinking_blocks(&msg.content);
                if !reasoning.is_empty() {
                    obj.insert("reasoning_content".to_owned(), json!(reasoning));
                }
            }

            if tool_calls.is_empty() {
                obj.insert("content".to_owned(), json!(text));
            } else {
                let content_val = if text.is_empty() {
                    Value::Null
                } else {
                    json!(text)
                };
                obj.insert("content".to_owned(), content_val);
                obj.insert("tool_calls".to_owned(), Value::Array(tool_calls));
            }
            wire_messages.push(Value::Object(obj));
        }
        Role::Tool => {
            // OpenAI 协议要求每条 tool_result 作为一条独立 `"role": "tool"` 消息发送，
            // 且无原生 is_error 字段，故在 is_error=true 时显式附加 [ERROR] 前缀；
            // 若工具结果包含图片附件，随后追加一条含 image_url 的用户视觉补丁消息。
            let mut deferred_media_parts = Vec::new();
            for block in &msg.content {
                if let ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } = block
                {
                    wire_messages.push(json!({
                        "role": "tool",
                        "tool_call_id": tool_use_id.as_str(),
                        "content": render_tool_output_with_status(content, *is_error)
                    }));
                    for item in content {
                        if let medal_protocol::ToolOutputBlock::Image {
                            media_type, source, ..
                        } = item
                            && let Some(url) = resolve_media_to_data_url(media_type, source)
                        {
                            deferred_media_parts.push(json!({
                                "type": "image_url",
                                "image_url": { "url": url }
                            }));
                        }
                    }
                }
            }
            if !deferred_media_parts.is_empty() {
                deferred_media_parts.insert(
                    0,
                    json!({ "type": "text", "text": "Attached image(s) returned by tool output:" }),
                );
                wire_messages.push(json!({ "role": "user", "content": deferred_media_parts }));
            }
        }
    }
}

fn normalize_openai_chat_effort(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        // OpenAI Chat Completions 仅接受 low / medium / high，不支持 xhigh / max
        ReasoningEffort::High | ReasoningEffort::XHigh | ReasoningEffort::Max => "high",
    }
}

// =============================================================================
// 纯函数 SSE 流解析器（OpenAiSseParser）
// =============================================================================

#[derive(Debug, Clone)]
struct OpenAiToolCallSlot {
    id: ToolCallId,
    name: String,
    args_buf: String,
    started: bool,
}

#[derive(Debug)]
pub(crate) struct OpenAiSseParser {
    synthetic_prefix: String,
    call_order: Vec<ToolCallId>,
    calls_by_id: BTreeMap<ToolCallId, OpenAiToolCallSlot>,
    active_by_index: BTreeMap<usize, ToolCallId>,
    last_active_call: Option<ToolCallId>,
    finish_reason: Option<StopReason>,
    done_emitted: bool,
}

impl Default for OpenAiSseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenAiSseParser {
    pub(crate) fn new() -> Self {
        Self {
            synthetic_prefix: format!("{:016x}", fastrand::u64(..)),
            call_order: Vec::new(),
            calls_by_id: BTreeMap::new(),
            active_by_index: BTreeMap::new(),
            last_active_call: None,
            finish_reason: None,
            done_emitted: false,
        }
    }
    pub(crate) fn feed(&mut self, data: &str) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }

        if trimmed == "[DONE]" {
            return Ok(self.flush_done());
        }

        let chunk: Value =
            serde_json::from_str(trimmed).map_err(|err| ProviderError::StreamCorrupted {
                message: format!("invalid OpenAI SSE JSON chunk: {err}"),
            })?;

        if let Some(err_obj) = chunk.get("error").filter(|v| !v.is_null()) {
            let err_type = err_obj["type"].as_str().unwrap_or("");
            let err_code = err_obj["code"].as_str().unwrap_or("");
            let status = err_obj["code"]
                .as_u64()
                .or_else(|| err_obj["status"].as_u64())
                .and_then(|v| u16::try_from(v).ok());
            let msg = err_obj["message"]
                .as_str()
                .unwrap_or("OpenAI stream error")
                .to_owned();
            return Err(classify_stream_error(err_type, err_code, status, msg));
        }

        let mut out = Vec::new();

        if let Some(choice) = chunk["choices"].as_array().and_then(|arr| arr.first()) {
            self.extract_choice_events(choice, &mut out)?;
        }

        if let Some(usage) = chunk.get("usage").filter(|v| !v.is_null()) {
            let prompt_tokens = usage["prompt_tokens"].as_u64().unwrap_or(0);
            let output_tokens = usage["completion_tokens"].as_u64().unwrap_or(0);
            let cached_tokens = usage["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or(0);
            // 设计意图：OpenAI 的 prompt_tokens 已包含 cached_tokens，必须减去以避免 total_input_tokens 双倍计费。
            out.push(ModelStreamEvent::Usage(TokenUsage {
                input_tokens: prompt_tokens.saturating_sub(cached_tokens),
                output_tokens,
                cache_read_tokens: cached_tokens,
                cache_write_tokens: 0,
            }));
        }

        Ok(out)
    }

    fn extract_choice_events(
        &mut self,
        choice: &Value,
        out: &mut Vec<ModelStreamEvent>,
    ) -> Result<(), ProviderError> {
        let delta = &choice["delta"];

        if let Some(reasoning) = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .and_then(Value::as_str)
            && !reasoning.is_empty()
        {
            out.push(ModelStreamEvent::ThinkingDelta(reasoning.to_owned()));
        }

        if let Some(text) = delta["content"].as_str()
            && !text.is_empty()
        {
            out.push(ModelStreamEvent::TextDelta(text.to_owned()));
        }

        if let Some(tool_calls) = delta["tool_calls"].as_array() {
            for tc in tool_calls {
                self.extract_tool_call_delta(tc, out)?;
            }
        }

        if let Some(reason) = choice["finish_reason"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            self.finish_reason = Some(map_finish_reason(reason));
        }

        Ok(())
    }

    fn resolve_tool_call_id(&mut self, tc: &Value) -> Result<ToolCallId, ProviderError> {
        let wire_idx = tc["index"].as_u64().and_then(|i| usize::try_from(i).ok());
        let raw_id = tc["id"].as_str().map(str::trim).filter(|s| !s.is_empty());

        // 优先按显式 `id` 分槽（解决兼容网关省略 `index` 或并行调用重复返回 `index: 0` 导致的串槽覆盖），
        // 续片无 `id` 时回退到 `active_by_index[idx]` 或 `last_active_call`。
        let call_id = if let Some(id_str) = raw_id {
            let parsed_id =
                ToolCallId::new(id_str).map_err(|err| ProviderError::StreamCorrupted {
                    message: format!("invalid tool_call id: {err}"),
                })?;
            self.ensure_tool_call_slot(&parsed_id);
            parsed_id
        } else if let Some(existing) = wire_idx
            .and_then(|idx| self.active_by_index.get(&idx))
            .cloned()
        {
            existing
        } else if wire_idx.is_none()
            && let Some(existing) = self.last_active_call.clone()
        {
            existing
        } else {
            let synth_idx = wire_idx.unwrap_or(self.call_order.len());
            let synth_id = ToolCallId::new(format!("call_{}_{synth_idx}", self.synthetic_prefix))
                .map_err(|err| ProviderError::StreamCorrupted {
                message: format!("invalid synthetic tool_call id: {err}"),
            })?;
            self.ensure_tool_call_slot(&synth_id);
            synth_id
        };

        if let Some(idx) = wire_idx {
            self.active_by_index.insert(idx, call_id.clone());
        }
        self.last_active_call = Some(call_id.clone());
        Ok(call_id)
    }

    fn ensure_tool_call_slot(&mut self, id: &ToolCallId) {
        if !self.calls_by_id.contains_key(id) {
            self.call_order.push(id.clone());
            self.calls_by_id.insert(
                id.clone(),
                OpenAiToolCallSlot {
                    id: id.clone(),
                    name: String::new(),
                    args_buf: String::new(),
                    started: false,
                },
            );
        }
    }

    fn extract_tool_call_delta(
        &mut self,
        tc: &Value,
        out: &mut Vec<ModelStreamEvent>,
    ) -> Result<(), ProviderError> {
        let call_id = self.resolve_tool_call_id(tc)?;
        let name_chunk = tc["function"]["name"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let args_chunk = tc["function"]["arguments"]
            .as_str()
            .filter(|s| !s.is_empty());

        if let Some(slot) = self.calls_by_id.get_mut(&call_id) {
            if slot.name.is_empty()
                && let Some(name) = name_chunk
            {
                name.clone_into(&mut slot.name);
                if slot.started {
                    // `function.name` 在后续分片才到达：补发一次 `ToolCallStart` 供上层补全工具名。
                    out.push(ModelStreamEvent::ToolCallStart {
                        id: slot.id.clone(),
                        name: slot.name.clone(),
                    });
                }
            }

            if !slot.started && (!slot.name.is_empty() || args_chunk.is_some()) {
                slot.started = true;
                out.push(ModelStreamEvent::ToolCallStart {
                    id: slot.id.clone(),
                    name: slot.name.clone(),
                });
            }

            if let Some(args_delta) = args_chunk {
                slot.args_buf.push_str(args_delta);
                out.push(ModelStreamEvent::ToolCallArgsDelta {
                    id: slot.id.clone(),
                    delta: args_delta.to_owned(),
                });
            }
        }
        Ok(())
    }

    /// 流正常 EOF 时：仅当服务端已明确回报 `finish_reason` 却省略 `data: [DONE]` 才补发收尾事件；
    /// 若中途断流（`finish_reason` 为 `None`），则不补发 `Done`，使上层按异常截断报错。
    pub(crate) fn finish_on_eof(&mut self) -> Vec<ModelStreamEvent> {
        if self.done_emitted || self.finish_reason.is_none() {
            return Vec::new();
        }
        self.flush_done()
    }

    fn flush_done(&mut self) -> Vec<ModelStreamEvent> {
        if self.done_emitted {
            return Vec::new();
        }
        self.done_emitted = true;
        let had_tool_calls = !self.calls_by_id.is_empty();
        self.active_by_index.clear();
        self.last_active_call = None;

        // 部分 OpenAI 兼容网关在流式返回 tool_calls 时误报 finish_reason="stop"，自动修正为 ToolUse。
        let stop_reason = match (self.finish_reason, had_tool_calls) {
            (None | Some(StopReason::EndTurn), true) => StopReason::ToolUse,
            (Some(reason), _) => reason,
            (None, false) => StopReason::EndTurn,
        };

        let mut out = Vec::new();
        if stop_reason == StopReason::MaxTokens {
            // `finish_reason == "length"` 触发输出截断时，仅为参数已构成完整 JSON 对象的调用
            // 补发 `ToolCallEnd`；截断/非法 JSON 调用保留未闭合状态，使上层
            // `StreamAccumulator::drop_incomplete_tool_calls()` 精准丢弃截断调用而非误伤同轮完整并行调用。
            for id in std::mem::take(&mut self.call_order) {
                if let Some(slot) = self.calls_by_id.remove(&id)
                    && serde_json::from_str::<Value>(&slot.args_buf).is_ok_and(|v| v.is_object())
                {
                    if !slot.started {
                        out.push(ModelStreamEvent::ToolCallStart {
                            id: slot.id.clone(),
                            name: slot.name,
                        });
                    }
                    out.push(ModelStreamEvent::ToolCallEnd { id: slot.id });
                }
            }
        } else {
            for id in std::mem::take(&mut self.call_order) {
                if let Some(slot) = self.calls_by_id.remove(&id) {
                    if !slot.started {
                        out.push(ModelStreamEvent::ToolCallStart {
                            id: slot.id.clone(),
                            name: slot.name,
                        });
                    }
                    out.push(ModelStreamEvent::ToolCallEnd { id: slot.id });
                }
            }
        }
        out.push(ModelStreamEvent::Done { stop_reason });
        out
    }
}

fn map_finish_reason(raw: &str) -> StopReason {
    match raw {
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "content_filter" => StopReason::Refusal,
        _ => StopReason::EndTurn,
    }
}

#[cfg(test)]
mod tests {
    use medal_core::{CacheTtl, ReasoningEffort, ThinkingConfig, ToolRegistry};
    use medal_protocol::{CapabilityKind, ConcurrencySafety, Message, ToolSpec};

    use super::*;

    #[test]
    fn wire_builder_respects_developer_role_completion_tokens_effort_and_cache_key() {
        let mut reg = ToolRegistry::new();
        reg.register(std::sync::Arc::new(StubSpecTool)).unwrap();

        let call_a = ToolCallId::new("call_a").unwrap();
        let call_b = ToolCallId::new("call_b").unwrap();

        let req = ModelRequest {
            model: "gpt-6.2-sol".to_owned(),
            system_prompt: "You are concise.".to_owned(),
            messages: vec![
                Message::user_text("read two files"),
                Message::assistant(vec![
                    ContentBlock::ToolUse {
                        id: call_a.clone(),
                        name: "read_file".to_owned(),
                        input: json!({"path": "a.rs"}),
                    },
                    ContentBlock::ToolUse {
                        id: call_b.clone(),
                        name: "read_file".to_owned(),
                        input: json!({"path": "b.rs"}),
                    },
                ]),
                Message::tool_results(vec![
                    ContentBlock::tool_result_text(call_a, "content a", false),
                    ContentBlock::tool_result_text(call_b, "content b", true),
                ]),
            ],
            tools: reg.specs(),
            max_tokens: 2048,
            temperature: Some(0.1),
            thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Standard,
            cache_key: Some("session-xyz".to_owned()),
        };

        let cfg = OpenAiConfig::new("sk-secret")
            .with_system_role(SystemRole::Developer)
            .with_max_tokens_field(MaxTokensField::MaxCompletionTokens);
        let debug_str = format!("{cfg:?}");
        assert!(!debug_str.contains("sk-secret"));
        assert!(debug_str.contains("<redacted>"));

        let body = build_request_body(&req, &cfg);
        assert_eq!(body["max_completion_tokens"], 2048);
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["reasoning_effort"], "high");
        assert!(body.get("temperature").is_none());
        assert_eq!(body["prompt_cache_key"], "session-xyz");
        assert_eq!(body["stream_options"]["include_usage"], true);

        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 5);
        assert_eq!(msgs[0]["role"], "developer");
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "call_a");
        assert_eq!(msgs[3]["content"], "content a");
        assert_eq!(msgs[4]["role"], "tool");
        assert_eq!(msgs[4]["tool_call_id"], "call_b");
        assert_eq!(msgs[4]["content"], "[ERROR]\ncontent b");
    }

    #[test]
    fn deepseek_v4_1_flash_preserves_reasoning_content_across_tool_calls() {
        let cfg = OpenAiConfig::deepseek("sk-ds-secret");
        let call_id = ToolCallId::new("call_ds_1").unwrap();

        let req = ModelRequest {
            model: "deepseek-flash".to_owned(),
            system_prompt: "You are a coding agent.".to_owned(),
            messages: vec![
                Message::user_text("inspect Cargo.toml"),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        text: "step 1: read Cargo.toml".to_owned(),
                        signature: None,
                        redacted: false,
                    },
                    ContentBlock::ToolUse {
                        id: call_id.clone(),
                        name: "read_file".to_owned(),
                        input: json!({"path": "Cargo.toml"}),
                    },
                ]),
                Message::tool_results(vec![ContentBlock::tool_result_text(call_id, "ok", false)]),
            ],
            tools: Vec::new(),
            max_tokens: 4096,
            temperature: Some(0.7),
            thinking: ThinkingConfig::adaptive(ReasoningEffort::Medium),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Standard,
            cache_key: Some("session-1".to_owned()),
        };

        let body = build_request_body(&req, &cfg);
        assert_eq!(body["thinking"]["type"], "enabled");
        assert!(body.get("temperature").is_none());
        assert!(body.get("prompt_cache_key").is_none());

        let assistant_msg = &body["messages"][2];
        assert_eq!(assistant_msg["role"], "assistant");
        assert_eq!(
            assistant_msg["reasoning_content"],
            "step 1: read Cargo.toml"
        );
        assert_eq!(assistant_msg["tool_calls"][0]["id"], "call_ds_1");
    }

    #[test]
    fn sse_parser_handles_reasoning_multi_tool_calls_cached_usage_and_done() {
        let mut parser = OpenAiSseParser::default();
        let chunks = [
            r#"{"choices":[{"index":0,"delta":{"reasoning_content":"analyzing "}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"content":"Let me run tools."}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_0","type":"function","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_1","type":"function","function":{"name":"glob","arguments":"{\"pattern\":\"*.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            r#"{"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":42,"prompt_tokens_details":{"cached_tokens":750}}}"#,
            "[DONE]",
        ];

        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(parser.feed(chunk).unwrap());
        }

        assert!(events.contains(&ModelStreamEvent::ThinkingDelta("analyzing ".to_owned())));
        assert!(events.contains(&ModelStreamEvent::TextDelta("Let me run tools.".to_owned())));
        assert!(events.contains(&ModelStreamEvent::ToolCallStart {
            id: ToolCallId::new("call_0").unwrap(),
            name: "read_file".to_owned(),
        }));
        assert!(events.contains(&ModelStreamEvent::ToolCallArgsDelta {
            id: ToolCallId::new("call_0").unwrap(),
            delta: "\"a.rs\"}".to_owned(),
        }));
        assert!(events.contains(&ModelStreamEvent::ToolCallEnd {
            id: ToolCallId::new("call_0").unwrap(),
        }));
        assert!(events.contains(&ModelStreamEvent::ToolCallEnd {
            id: ToolCallId::new("call_1").unwrap(),
        }));
        assert!(events.contains(&ModelStreamEvent::Usage(TokenUsage {
            input_tokens: 250,
            output_tokens: 42,
            cache_read_tokens: 750,
            cache_write_tokens: 0,
        })));
        assert_eq!(
            events.last(),
            Some(&ModelStreamEvent::Done {
                stop_reason: StopReason::ToolUse
            })
        );
    }

    #[test]
    fn sse_parser_handles_eof_without_done_and_promotes_stop_with_tool_calls() {
        // 1. 收到明确 finish_reason 但网关漏发 [DONE]：EOF 正常补发 Done
        let mut clean_eof = OpenAiSseParser::default();
        let _ = clean_eof
            .feed(r#"{"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#)
            .unwrap();
        assert_eq!(
            clean_eof.finish_on_eof(),
            vec![ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn
            }]
        );

        // 2. 流式返回 tool_calls 但兼容网关误报 finish_reason="stop"：升级为 ToolUse
        let mut misreported = OpenAiSseParser::default();
        let _ = misreported
            .feed(r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_x","type":"function","function":{"name":"read_file","arguments":"{}"}}]}}]}"#)
            .unwrap();
        let _ = misreported
            .feed(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#)
            .unwrap();
        let done_events = misreported.finish_on_eof();
        assert_eq!(
            done_events.last(),
            Some(&ModelStreamEvent::Done {
                stop_reason: StopReason::ToolUse
            })
        );

        // 3. 中途断流（无 finish_reason 且无 [DONE]）：绝不补发 Done
        let mut truncated = OpenAiSseParser::default();
        let _ = truncated
            .feed(r#"{"choices":[{"index":0,"delta":{"content":"partial"}}]}"#)
            .unwrap();
        assert_eq!(truncated.finish_on_eof(), [] as [ModelStreamEvent; 0]);

        // 4. 空字符串 finish_reason="" 不得视为有效结束原因（防早断流伪成功）
        let mut empty_finish = OpenAiSseParser::default();
        let _ = empty_finish
            .feed(r#"{"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":""}]}"#)
            .unwrap();
        assert_eq!(empty_finish.finish_on_eof(), [] as [ModelStreamEvent; 0]);

        // 5. 畸形非对象 ToolUse::input 回传时应包裹为合法 JSON 对象字符串而非裸字符串
        let cfg = OpenAiConfig::new("sk-test");
        let bad_req = ModelRequest {
            model: "gpt-4o".to_owned(),
            system_prompt: String::new(),
            messages: vec![
                Message::user_text("hi"),
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: ToolCallId::new("call_bad").unwrap(),
                        name: "edit_file".to_owned(),
                        input: Value::String("{broken".to_owned()),
                    }],
                },
            ],
            tools: Vec::new(),
            max_tokens: 128,
            temperature: None,
            thinking: ThinkingConfig::disabled(),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };
        let body = build_request_body(&bad_req, &cfg);
        let raw_args = body["messages"][1]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        let parsed_args: Value = serde_json::from_str(raw_args).unwrap();
        assert!(
            parsed_args.is_object(),
            "expected JSON object, got {raw_args}"
        );
        assert_eq!(parsed_args["_invalid_input"], "{broken");
    }

    #[test]
    fn encodes_multimodal_user_images_pdfs_and_tool_result_images() {
        let call_id = ToolCallId::new("call_oa_mm").unwrap();
        let req = ModelRequest {
            model: "gpt-4o".to_owned(),
            system_prompt: String::new(),
            messages: vec![
                Message::new(
                    Role::User,
                    vec![
                        ContentBlock::text("Inspect"),
                        ContentBlock::image_base64("image/png", "iVBORw0KGgo="),
                        ContentBlock::document_base64(
                            "application/pdf",
                            "JVBERi0=",
                            Some("doc.pdf".to_owned()),
                            None,
                        ),
                    ],
                ),
                Message::assistant(vec![ContentBlock::ToolUse {
                    id: call_id.clone(),
                    name: "read_file".to_owned(),
                    input: json!({"path": "img.png"}),
                }]),
                Message::tool_results(vec![ContentBlock::ToolResult {
                    tool_use_id: call_id,
                    content: vec![
                        medal_protocol::ToolOutputBlock::text("img.png"),
                        medal_protocol::ToolOutputBlock::image_base64(
                            "image/png",
                            "AAAA",
                            Some("img.png".to_owned()),
                        ),
                    ],
                    is_error: false,
                }]),
            ],
            tools: Vec::new(),
            max_tokens: 512,
            temperature: None,
            thinking: ThinkingConfig::disabled(),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };

        let body = build_request_body(&req, &OpenAiConfig::new("sk-test"));
        assert_eq!(body["messages"][0]["content"][1]["type"], "image_url");
        assert!(
            body["messages"][0]["content"][1]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert_eq!(body["messages"][0]["content"][2]["type"], "file");
        assert_eq!(body["messages"][2]["role"], "tool");
        // 工具返回的图片应通过紧随其后的 user 视觉补丁消息送达模型
        assert_eq!(body["messages"][3]["role"], "user");
        assert_eq!(body["messages"][3]["content"][1]["type"], "image_url");
    }

    #[test]
    fn sse_parser_handles_delayed_function_name_duplicate_index_and_stream_errors() {
        // 1. function.name 在后续分片到达（分片 1 无 name 仅有 id，分片 2 补齐 name 与参数）
        let mut delayed = OpenAiSseParser::default();
        let mut ev1 = Vec::new();
        for chunk in [
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_late","type":"function","function":{"name":"","arguments":""}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ] {
            ev1.extend(delayed.feed(chunk).unwrap());
        }
        assert_eq!(
            ev1,
            vec![
                ModelStreamEvent::ToolCallStart {
                    id: ToolCallId::new("call_late").unwrap(),
                    name: "read_file".to_owned(),
                },
                ModelStreamEvent::ToolCallArgsDelta {
                    id: ToolCallId::new("call_late").unwrap(),
                    delta: r#"{"path":"a.rs"}"#.to_owned(),
                },
                ModelStreamEvent::ToolCallEnd {
                    id: ToolCallId::new("call_late").unwrap(),
                },
                ModelStreamEvent::Done {
                    stop_reason: StopReason::ToolUse,
                },
            ]
        );

        // 1b. 参数先到、name 后到的极端分片顺序：补发带 name 的 ToolCallStart
        let mut args_first = OpenAiSseParser::default();
        let mut ev1b = Vec::new();
        for chunk in [
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_af","function":{"arguments":"{\"k\":"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"grep","arguments":"1}"}}]}}]}"#,
            "[DONE]",
        ] {
            ev1b.extend(args_first.feed(chunk).unwrap());
        }
        assert!(ev1b.contains(&ModelStreamEvent::ToolCallStart {
            id: ToolCallId::new("call_af").unwrap(),
            name: "grep".to_owned(),
        }));

        // 2. 并行工具调用重复 index: 0（或省略 index）按 id 正确分槽不互相覆盖
        let mut dup_idx = OpenAiSseParser::default();
        let mut ev2 = Vec::new();
        for chunk in [
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_p1","function":{"name":"read_file","arguments":"{\"path\":\"1.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_p2","function":{"name":"read_file","arguments":"{\"path\":\"2.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"id":"call_p3","function":{"name":"glob","arguments":"{\"pattern\":\"*.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
            "[DONE]",
        ] {
            ev2.extend(dup_idx.feed(chunk).unwrap());
        }
        for id_str in ["call_p1", "call_p2", "call_p3"] {
            let id = ToolCallId::new(id_str).unwrap();
            assert!(
                ev2.contains(&ModelStreamEvent::ToolCallEnd { id }),
                "missing ToolCallEnd for {id_str}: {ev2:?}"
            );
        }

        // 3. 流内错误精确分类（server_error / overloaded_error / rate_limit_error / context_length）
        let mut err_parser = OpenAiSseParser::default();
        assert!(matches!(
            err_parser
                .feed(r#"{"error":{"type":"server_error","message":"backend boom"}}"#)
                .unwrap_err(),
            ProviderError::Transient { .. }
        ));
        assert!(matches!(
            err_parser
                .feed(r#"{"error":{"type":"overloaded_error","message":"at capacity"}}"#)
                .unwrap_err(),
            ProviderError::Transient {
                status: Some(529),
                ..
            }
        ));
        assert!(matches!(
            err_parser
                .feed(r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#)
                .unwrap_err(),
            ProviderError::RateLimited { .. }
        ));
        assert!(matches!(
            err_parser
                .feed(r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#)
                .unwrap_err(),
            ProviderError::ContextOverflow { .. }
        ));
    }

    #[test]
    fn normalizes_xhigh_and_max_effort_to_high_for_openai_chat() {
        let cfg = OpenAiConfig::new("sk-test");
        for effort in [ReasoningEffort::XHigh, ReasoningEffort::Max] {
            let req = ModelRequest {
                model: "o3-mini".to_owned(),
                system_prompt: String::new(),
                messages: vec![Message::user_text("hi")],
                tools: Vec::new(),
                max_tokens: 1024,
                temperature: None,
                thinking: ThinkingConfig::adaptive(effort),
                enable_prompt_cache: false,
                cache_ttl: CacheTtl::Standard,
                cache_key: None,
            };
            let body = build_request_body(&req, &cfg);
            assert_eq!(body["reasoning_effort"], "high");
        }
    }

    #[test]
    fn max_tokens_leaves_tool_calls_unclosed_and_synthetic_ids_are_unique_across_parsers() {
        // 1. finish_reason == "length" 时不得补发 ToolCallEnd，防止上层把截断参数当作空对象执行
        let mut trunc = OpenAiSseParser::new();
        let mut evts = Vec::new();
        for chunk in [
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_trunc","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"a.rs\",\"content\":\"part"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}"#,
            "[DONE]",
        ] {
            evts.extend(trunc.feed(chunk).unwrap());
        }
        assert!(evts.iter().any(|e| matches!(
            e,
            ModelStreamEvent::ToolCallStart { id, name }
                if id.as_str() == "call_trunc" && name == "write_file"
        )));
        assert!(
            !evts
                .iter()
                .any(|e| matches!(e, ModelStreamEvent::ToolCallEnd { .. })),
            "MaxTokens must not emit ToolCallEnd for truncated calls: {evts:?}"
        );
        assert_eq!(
            evts.last(),
            Some(&ModelStreamEvent::Done {
                stop_reason: StopReason::MaxTokens
            })
        );

        // 1b. 并行两路工具调用中，call 0 参数为完整 JSON 对象而 call 1 截断时：
        //     仅 call 0 发射 ToolCallEnd，call 1 保持未闭合由上层丢弃。
        let mut parallel_trunc = OpenAiSseParser::new();
        let mut p_evts = Vec::new();
        for chunk in [
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_ok","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_cut","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"b"}}]}}]}"#,
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}"#,
            "[DONE]",
        ] {
            p_evts.extend(parallel_trunc.feed(chunk).unwrap());
        }
        assert!(
            p_evts.iter().any(
                |e| matches!(e, ModelStreamEvent::ToolCallEnd { id } if id.as_str() == "call_ok")
            ),
            "complete parallel call must emit ToolCallEnd on MaxTokens: {p_evts:?}"
        );
        assert!(
            !p_evts.iter().any(
                |e| matches!(e, ModelStreamEvent::ToolCallEnd { id } if id.as_str() == "call_cut")
            ),
            "truncated parallel call must not emit ToolCallEnd on MaxTokens: {p_evts:?}"
        );
        assert_eq!(
            p_evts.last(),
            Some(&ModelStreamEvent::Done {
                stop_reason: StopReason::MaxTokens
            })
        );

        // 2. 两个独立 parser 在网关省略 tool_call id 时必须生成互不冲突的唯一合成 ID
        let mut p1 = OpenAiSseParser::new();
        let mut p2 = OpenAiSseParser::new();
        let chunk_no_id = r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"type":"function","function":{"name":"read_file","arguments":"{}"}}]}}]}"#;
        let ev1 = p1.feed(chunk_no_id).unwrap();
        let ev2 = p2.feed(chunk_no_id).unwrap();
        let id1 = ev1
            .iter()
            .find_map(|e| match e {
                ModelStreamEvent::ToolCallStart { id, .. } => Some(id.as_str().to_owned()),
                _ => None,
            })
            .unwrap();
        let id2 = ev2
            .iter()
            .find_map(|e| match e {
                ModelStreamEvent::ToolCallStart { id, .. } => Some(id.as_str().to_owned()),
                _ => None,
            })
            .unwrap();
        assert!(id1.starts_with("call_") && id1.ends_with("_0"), "{id1}");
        assert!(id2.starts_with("call_") && id2.ends_with("_0"), "{id2}");
        assert_ne!(
            id1, id2,
            "synthetic IDs across parser instances must not collide"
        );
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
