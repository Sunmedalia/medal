//! 原生 OpenAI Responses API（`/v1/responses`）流式适配器，面向 GPT-6.3 Astra / GPT-6.2 等现代模型。
//!
//! # 协议设计亮点
//! - **强类型 Item 输入输出**：将标准 [`medal_protocol::Message`] 映射为平铺的 `instructions`、
//!   `developer`/`user`/`message`、`function_call` 与 `function_call_output` 项；
//! - **无状态加密推理无损往返**：默认配置 `store: false` 并携带
//!   `include: ["reasoning.encrypted_content"]`，从 `response.output_item.done` 提取
//!   `encrypted_content` 存入 [`ContentBlock::Thinking::signature`]，并在下一轮作为
//!   `type: "reasoning"` 项原样回传，彻底兼容本地事件溯源 DAG、Fork 与 Compaction；
//! - **Prompt Cache 路由与保留控制**：映射 `prompt_cache_key` 与 `prompt_cache_retention`（`12h`）。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    BoxStream, CacheTtl, CoreError, ModelProvider, ModelRequest, ModelStreamEvent,
    ProviderCapabilities, ProviderError, ReasoningEffort, ThinkingConfig, ThinkingDisplay,
    ThinkingMode,
};
use medal_protocol::{ContentBlock, Message, Role, StopReason, TokenUsage, ToolCallId};
use serde_json::{Value, json};

use crate::http::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_SSE_IDLE_TIMEOUT, HttpClientConfig, MAX_ERROR_BODY_BYTES,
    apply_safe_extra_headers, build_http_client_for_url_with_config, classify_http_error,
    classify_stream_error, drive_sse_stream_with_options, is_openai_official_base_url,
    join_text_blocks, looks_like_context_overflow, map_reqwest_error, normalize_tool_use_input,
    read_bounded_text_lossy, redact_headers_for_debug, redact_url_for_debug,
    render_tool_output_with_status, resolve_media_to_data_url,
};

/// [`OpenAiResponsesProvider`] 连接与协议配置（自定义 `Debug` 自动脱敏密钥）。
#[derive(Clone, PartialEq, Eq)]
pub struct OpenAiResponsesConfig {
    /// 可选 Bearer Token。
    pub api_key: Option<String>,
    /// API 基础 URL（默认 `https://api.openai.com/v1`）。
    pub base_url: String,
    /// 可选组织 ID 请求头（`OpenAI-Organization`）。
    pub organization: Option<String>,
    /// 额外透传 HTTP 请求头（使用 `BTreeMap` 保持确定性）。
    pub extra_headers: BTreeMap<String, String>,
    /// 是否由服务端持久化响应状态（默认 `false` 无状态模式，保证本地 DAG/Fork/Compaction 一致性）。
    pub store: bool,
    /// 当 `store == false` 时是否请求服务端返回 `reasoning.encrypted_content` 以便下一轮无损回传。
    pub include_encrypted_reasoning: bool,
    /// 是否强制省略 `temperature`（推理模型在开启推理时传递采样温度会报错）。
    pub omit_temperature: bool,
    /// 可选基础设施服务档位（例如 `Some("fast".to_owned())`；注意 GPT-6.3 Astra 不再支持 `ultrafast`）。
    pub service_tier: Option<String>,
    /// 当请求开启 `CacheTtl::Extended` 时发送的 `prompt_cache_retention` 值（默认 `"24h"`，符合 OpenAI 官方规范）。
    pub extended_cache_retention: String,
    /// 是否发送 `prompt_cache_retention`：`None` 时仅在官方 `*.openai.com` 端点自动发送，避免第三方网关返回 400。
    pub send_extended_cache_retention: Option<bool>,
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

impl OpenAiResponsesConfig {
    /// 使用 API Key 构造面向 `gpt-6.3-astra` 与 Responses API 的默认配置。
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            api_key: Some(api_key.into()),
            base_url: "https://api.openai.com/v1".to_owned(),
            organization: None,
            extra_headers: BTreeMap::new(),
            store: false,
            include_encrypted_reasoning: true,
            omit_temperature: true,
            service_tier: None,
            extended_cache_retention: "24h".to_owned(),
            send_extended_cache_retention: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            request_timeout: None,
            ca_cert_path: None,
            proxy_url: None,
            capabilities: ProviderCapabilities::gpt_6_3_astra(),
        }
    }

    /// 链式覆盖端点 URL。
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// 链式设置 `service_tier`（如 `"fast"`）。
    #[must_use]
    pub fn with_service_tier(mut self, service_tier: impl Into<String>) -> Self {
        self.service_tier = Some(service_tier.into());
        self
    }

    /// 设置是否开启服务端状态托管。
    #[must_use]
    pub const fn with_store(mut self, store: bool) -> Self {
        self.store = store;
        self
    }

    /// 链式覆写 `CacheTtl::Extended` 对应的 `prompt_cache_retention` 值（如 `"24h"` 或 `"in_memory"`，传空串禁用）。
    #[must_use]
    pub fn with_extended_cache_retention(mut self, retention: impl Into<String>) -> Self {
        let value = retention.into();
        let enabled = !value.trim().is_empty();
        self.extended_cache_retention = value;
        self.send_extended_cache_retention = Some(enabled);
        self
    }

    /// 设置是否省略 `temperature`。
    #[must_use]
    pub const fn with_omit_temperature(mut self, omit: bool) -> Self {
        self.omit_temperature = omit;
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

impl fmt::Debug for OpenAiResponsesConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_headers = redact_headers_for_debug(&self.extra_headers);
        let redacted_proxy = self.proxy_url.as_deref().map(redact_url_for_debug);
        f.debug_struct("OpenAiResponsesConfig")
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("base_url", &self.base_url)
            .field("organization", &self.organization)
            .field("extra_headers", &redacted_headers)
            .field("store", &self.store)
            .field(
                "include_encrypted_reasoning",
                &self.include_encrypted_reasoning,
            )
            .field("omit_temperature", &self.omit_temperature)
            .field("service_tier", &self.service_tier)
            .field("extended_cache_retention", &self.extended_cache_retention)
            .field(
                "send_extended_cache_retention",
                &self.send_extended_cache_retention,
            )
            .field("connect_timeout", &self.connect_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("ca_cert_path", &self.ca_cert_path)
            .field("proxy_url", &redacted_proxy)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

/// 原生对接 OpenAI Responses API（`/v1/responses`）的 [`ModelProvider`] 实现。
#[derive(Clone)]
pub struct OpenAiResponsesProvider {
    config: OpenAiResponsesConfig,
    client: reqwest::Client,
}

impl fmt::Debug for OpenAiResponsesProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiResponsesProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl OpenAiResponsesProvider {
    /// 创建 [`OpenAiResponsesProvider`] 实例并初始化复用 HTTP 连接池。
    pub fn new(config: OpenAiResponsesConfig) -> Result<Self, CoreError> {
        if config.base_url.trim().is_empty() {
            return Err(CoreError::Config {
                message: "openai responses base_url must not be empty".to_owned(),
            });
        }
        let client =
            build_http_client_for_url_with_config(&config.http_client_config(), &config.base_url)?;
        Self::with_client(config, client)
    }

    /// 使用调用方提供的共享 [`reqwest::Client`] 构造 [`OpenAiResponsesProvider`]，复用连接池。
    pub fn with_client(
        config: OpenAiResponsesConfig,
        client: reqwest::Client,
    ) -> Result<Self, CoreError> {
        if config.base_url.trim().is_empty() {
            return Err(CoreError::Config {
                message: "openai responses base_url must not be empty".to_owned(),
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
impl ModelProvider for OpenAiResponsesProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        self.config.capabilities.clone()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        let url = crate::gateway::endpoint(&self.config.base_url, "responses")?;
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
            OpenAiResponsesSseParser::default(),
            self.config.idle_timeout,
            OpenAiResponsesSseParser::feed,
            OpenAiResponsesSseParser::finish_on_eof,
        ))
    }
}

// =============================================================================
// 纯函数线协议构造（Build Request Body）
// =============================================================================

/// 将标准 [`ModelRequest`] 转换为 OpenAI Responses API JSON 请求体。
pub(crate) fn build_request_body(request: &ModelRequest, config: &OpenAiResponsesConfig) -> Value {
    let mut root = serde_json::Map::new();
    root.insert("model".to_owned(), json!(request.model));
    root.insert("stream".to_owned(), json!(true));
    root.insert("store".to_owned(), json!(config.store));
    root.insert("max_output_tokens".to_owned(), json!(request.max_tokens));

    if !request.system_prompt.is_empty() {
        root.insert("instructions".to_owned(), json!(request.system_prompt));
    }

    root.insert(
        "input".to_owned(),
        Value::Array(build_input_items(&request.messages)),
    );

    if !request.tools.is_empty() {
        let tools_json: Vec<Value> = request
            .tools
            .iter()
            .map(|spec| {
                json!({
                    "type": "function",
                    "name": spec.name,
                    "description": spec.description,
                    "parameters": spec.input_schema
                })
            })
            .collect();
        root.insert("tools".to_owned(), Value::Array(tools_json));
    }

    if let Some(reasoning_val) = build_reasoning_object(&request.thinking, &request.model) {
        root.insert("reasoning".to_owned(), reasoning_val);
    }

    if !config.store && config.include_encrypted_reasoning {
        root.insert("include".to_owned(), json!(["reasoning.encrypted_content"]));
    }

    if request.enable_prompt_cache {
        if let Some(key) = &request.cache_key {
            root.insert("prompt_cache_key".to_owned(), json!(key));
        }
        let send_retention = config
            .send_extended_cache_retention
            .unwrap_or_else(|| is_openai_official_base_url(&config.base_url));
        if send_retention
            && request.cache_ttl == CacheTtl::Extended
            && !config.extended_cache_retention.is_empty()
        {
            root.insert(
                "prompt_cache_retention".to_owned(),
                json!(config.extended_cache_retention),
            );
        }
    }

    if let Some(tier) = &config.service_tier {
        root.insert("service_tier".to_owned(), json!(tier));
    }

    if !config.omit_temperature
        && !request.thinking.is_enabled()
        && let Some(temp) = request.temperature
    {
        root.insert("temperature".to_owned(), json!(temp));
    }

    Value::Object(root)
}

fn append_responses_user_item(blocks: &[ContentBlock], items: &mut Vec<Value>) {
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
                    parts.push(json!({ "type": "input_text", "text": text }));
                }
                ContentBlock::Image {
                    media_type,
                    source,
                    detail,
                } => {
                    if let Some(url) = resolve_media_to_data_url(media_type, source) {
                        let mut obj = serde_json::Map::new();
                        obj.insert("type".to_owned(), json!("input_image"));
                        obj.insert("image_url".to_owned(), json!(url));
                        if let Some(d) = detail {
                            obj.insert("detail".to_owned(), json!(d));
                        }
                        parts.push(Value::Object(obj));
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
                            "type": "input_file",
                            "filename": title.as_deref().unwrap_or("document.pdf"),
                            "file_data": data_url
                        }));
                    } else if let Some(text) = extracted_text {
                        let label = title.as_deref().unwrap_or(media_type.as_str());
                        parts.push(json!({
                            "type": "input_text",
                            "text": format!("[Document: {label}]\n{text}")
                        }));
                    }
                }
                _ => {}
            }
        }
        if !parts.is_empty() {
            items.push(json!({ "role": "user", "content": parts }));
        }
    } else {
        let text = join_text_blocks(blocks);
        if !text.is_empty() {
            items.push(json!({ "role": "user", "content": text }));
        }
    }
}

fn build_input_items(messages: &[Message]) -> Vec<Value> {
    let mut items = Vec::new();
    for msg in messages {
        match msg.role {
            Role::System => {
                let text = join_text_blocks(&msg.content);
                if !text.is_empty() {
                    items.push(json!({ "role": "developer", "content": text }));
                }
            }
            Role::User => append_responses_user_item(&msg.content, &mut items),
            Role::Assistant => append_assistant_items(msg, &mut items),
            Role::Tool => append_responses_tool_items(&msg.content, &mut items),
        }
    }
    items
}

fn append_responses_tool_items(blocks: &[ContentBlock], items: &mut Vec<Value>) {
    for block in blocks {
        if let ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
        } = block
        {
            let has_media = content
                .iter()
                .any(|b| matches!(b, medal_protocol::ToolOutputBlock::Image { .. }));
            if has_media {
                let mut parts = Vec::new();
                let text = render_tool_output_with_status(content, *is_error);
                if !text.is_empty() {
                    parts.push(json!({ "type": "input_text", "text": text }));
                }
                for item in content {
                    if let medal_protocol::ToolOutputBlock::Image {
                        media_type, source, ..
                    } = item
                        && let Some(url) = resolve_media_to_data_url(media_type, source)
                    {
                        parts.push(json!({
                            "type": "input_image",
                            "image_url": url
                        }));
                    }
                }
                items.push(json!({
                    "type": "function_call_output",
                    "call_id": tool_use_id.as_str(),
                    "output": parts
                }));
            } else {
                items.push(json!({
                    "type": "function_call_output",
                    "call_id": tool_use_id.as_str(),
                    "output": render_tool_output_with_status(content, *is_error)
                }));
            }
        }
    }
}

fn append_assistant_items(msg: &Message, items: &mut Vec<Value>) {
    for block in &msg.content {
        match block {
            ContentBlock::Thinking {
                text,
                signature: Some(enc),
                ..
            } => {
                let summary = if text.is_empty() {
                    Vec::new()
                } else {
                    vec![json!({ "type": "summary_text", "text": text })]
                };
                items.push(json!({
                    "type": "reasoning",
                    "summary": summary,
                    "encrypted_content": enc
                }));
            }
            ContentBlock::Text { text } if !text.is_empty() => {
                items.push(json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": text }]
                }));
            }
            ContentBlock::ToolUse { id, name, input } => {
                items.push(json!({
                    "type": "function_call",
                    "call_id": id.as_str(),
                    "name": name,
                    "arguments": normalize_tool_use_input(input).to_string()
                }));
            }
            _ => {}
        }
    }
}

fn supports_responses_xhigh(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let bare = lower.strip_prefix("openai/").unwrap_or(&lower);
    bare.starts_with("gpt-6")
        || bare.starts_with("gpt-5.2")
        || bare.starts_with("gpt-5.3")
        || bare.starts_with("gpt-5.4")
        || bare.contains("codex-max")
}

fn normalize_responses_effort(effort: ReasoningEffort, model: &str) -> &'static str {
    match effort {
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        // OpenAI Responses API 未定义 "max"，统一规范化为 "high" 避免 HTTP 400。
        ReasoningEffort::High | ReasoningEffort::Max => "high",
        ReasoningEffort::XHigh => {
            if supports_responses_xhigh(model) {
                "xhigh"
            } else {
                "high"
            }
        }
    }
}

fn build_reasoning_object(thinking: &ThinkingConfig, model: &str) -> Option<Value> {
    let mut obj = serde_json::Map::new();
    if let Some(effort) = thinking.effort {
        obj.insert(
            "effort".to_owned(),
            json!(normalize_responses_effort(effort, model)),
        );
    }
    if let ThinkingMode::Adaptive {
        display: ThinkingDisplay::Summarized,
    } = thinking.mode
    {
        obj.insert("summary".to_owned(), json!("auto"));
    }
    if obj.is_empty() {
        None
    } else {
        Some(Value::Object(obj))
    }
}

// =============================================================================
// 纯函数 SSE 流解析器（OpenAiResponsesSseParser）
// =============================================================================

#[derive(Debug, Clone)]
struct ResponsesToolCallState {
    id: ToolCallId,
    name: String,
    emitted_args: String,
    started: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OpenItemRef {
    item_id: Option<String>,
    output_index: Option<usize>,
    call_id: Option<ToolCallId>,
}

impl OpenItemRef {
    fn matches(
        &self,
        item_id: Option<&str>,
        output_index: Option<usize>,
        call_id: Option<&ToolCallId>,
    ) -> bool {
        (item_id.is_some() && self.item_id.as_deref() == item_id)
            || (output_index.is_some() && self.output_index == output_index)
            || (call_id.is_some() && self.call_id.as_ref() == call_id)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ResponsesStreamPhase {
    #[default]
    Streaming,
    /// 至少一个非推理 `output_item.done` 已完成且无挂起未完结项/文本，EOF 时可安全补发收尾 `Done`。
    CompletableOnEof,
    /// 已收到显式 `[DONE]` 哨兵帧，EOF 时可直接收尾 `Done`。
    DoneMarkerReceived,
    DoneEmitted,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum ResponsesStopHint {
    #[default]
    EndTurn,
    ToolUse,
    Refusal,
}

impl ResponsesStopHint {
    const fn to_stop_reason(self) -> StopReason {
        match self {
            Self::EndTurn => StopReason::EndTurn,
            Self::ToolUse => StopReason::ToolUse,
            Self::Refusal => StopReason::Refusal,
        }
    }
}

/// OpenAI Responses API 语义化 SSE 状态机。
#[derive(Debug, Default)]
pub(crate) struct OpenAiResponsesSseParser {
    calls_by_id: BTreeMap<ToolCallId, ResponsesToolCallState>,
    calls_by_item_id: BTreeMap<String, ToolCallId>,
    calls_by_index: BTreeMap<usize, ToolCallId>,
    open_items: Vec<OpenItemRef>,
    phase: ResponsesStreamPhase,
    stop_hint: ResponsesStopHint,
    saw_completed_non_reasoning_item: bool,
    has_open_text: bool,
    has_open_reasoning_text: bool,
}

impl OpenAiResponsesSseParser {
    fn mark_streaming_active(&mut self) {
        if self.phase == ResponsesStreamPhase::CompletableOnEof {
            self.phase = ResponsesStreamPhase::Streaming;
        }
    }

    fn note_tool_call(&mut self) {
        if self.stop_hint == ResponsesStopHint::EndTurn {
            self.stop_hint = ResponsesStopHint::ToolUse;
        }
    }

    fn note_refusal(&mut self) {
        self.stop_hint = ResponsesStopHint::Refusal;
    }

    fn has_open_items_or_text(&self) -> bool {
        self.has_open_text
            || self.has_open_reasoning_text
            || !self.open_items.is_empty()
            || !self.calls_by_id.is_empty()
    }

    pub(crate) fn feed(
        &mut self,
        event_name: &str,
        data: &str,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        if trimmed == "[DONE]" {
            if self.phase != ResponsesStreamPhase::DoneEmitted {
                self.phase = ResponsesStreamPhase::DoneMarkerReceived;
            }
            return Ok(Vec::new());
        }

        let payload: Value =
            serde_json::from_str(trimmed).map_err(|err| ProviderError::StreamCorrupted {
                message: format!("invalid OpenAI Responses SSE JSON on '{event_name}': {err}"),
            })?;

        // 兼容省略 `event:` 行或统一使用 `event: message` 的网关/代理：回退读取 `payload["type"]`。
        let kind = if event_name.is_empty() || event_name == "message" {
            payload["type"].as_str().unwrap_or("")
        } else {
            event_name
        };

        match kind {
            "response.output_item.added" => self.handle_output_item_added(&payload),
            "response.output_text.delta" => {
                let evts = extract_delta(&payload, ModelStreamEvent::TextDelta);
                if !evts.is_empty() {
                    self.has_open_text = true;
                    self.mark_streaming_active();
                }
                Ok(evts)
            }
            "response.output_text.done" | "response.refusal.done" => {
                self.has_open_text = false;
                Ok(Vec::new())
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let evts = extract_delta(&payload, ModelStreamEvent::ThinkingDelta);
                if !evts.is_empty() {
                    self.has_open_reasoning_text = true;
                    self.mark_streaming_active();
                }
                Ok(evts)
            }
            "response.refusal.delta" => {
                self.note_refusal();
                let evts = extract_delta(&payload, ModelStreamEvent::TextDelta);
                if !evts.is_empty() {
                    self.has_open_text = true;
                    self.mark_streaming_active();
                }
                Ok(evts)
            }
            "response.function_call_arguments.delta" => {
                self.mark_streaming_active();
                self.handle_func_args_delta(&payload)
            }
            "response.function_call_arguments.done" => Ok(self.handle_func_args_done(&payload)),
            "response.output_item.done" => self.handle_output_item_done(&payload),
            "response.completed" | "response.done" => Ok(self.handle_completed(&payload)),
            "response.incomplete" => self.handle_incomplete(&payload),
            "response.failed" | "error" => Err(parse_responses_error(&payload)),
            _ => Ok(Vec::new()),
        }
    }

    /// 流正常 EOF 兜底：仅当收到 `[DONE]`，或至少一个非推理输出项已完成且无任何挂起未完结项/文本时
    /// 才补发收尾 `Done`；若仅推理完成或中途断流则绝不伪造成功。
    pub(crate) fn finish_on_eof(&mut self) -> Vec<ModelStreamEvent> {
        let can_complete = match self.phase {
            ResponsesStreamPhase::DoneMarkerReceived => true,
            ResponsesStreamPhase::CompletableOnEof => {
                self.saw_completed_non_reasoning_item && !self.has_open_items_or_text()
            }
            ResponsesStreamPhase::Streaming | ResponsesStreamPhase::DoneEmitted => false,
        };
        if !can_complete {
            return Vec::new();
        }
        self.phase = ResponsesStreamPhase::DoneEmitted;
        let mut out = Vec::new();
        self.flush_open_tool_calls(&mut out);
        out.push(ModelStreamEvent::Done {
            stop_reason: self.stop_hint.to_stop_reason(),
        });
        out
    }

    fn lookup_call_id(&self, payload: &Value) -> Option<ToolCallId> {
        let by_item = payload["item_id"]
            .as_str()
            .and_then(|id| self.calls_by_item_id.get(id));
        let by_idx = payload["output_index"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|idx| self.calls_by_index.get(&idx));
        by_item.or(by_idx).cloned()
    }

    fn append_missing_args(
        slot: &mut ResponsesToolCallState,
        final_args: &str,
        out: &mut Vec<ModelStreamEvent>,
    ) {
        if final_args.is_empty() {
            return;
        }
        if slot.emitted_args.is_empty() {
            final_args.clone_into(&mut slot.emitted_args);
            out.push(ModelStreamEvent::ToolCallArgsDelta {
                id: slot.id.clone(),
                delta: final_args.to_owned(),
            });
        } else if let Some(suffix) = final_args.strip_prefix(&slot.emitted_args)
            && !suffix.is_empty()
        {
            final_args.clone_into(&mut slot.emitted_args);
            out.push(ModelStreamEvent::ToolCallArgsDelta {
                id: slot.id.clone(),
                delta: suffix.to_owned(),
            });
        }
    }

    fn handle_output_item_added(
        &mut self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        self.mark_streaming_active();
        let item = &payload["item"];
        let item_id = item["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let output_index = payload["output_index"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok());
        let call_id_opt = item["call_id"]
            .as_str()
            .and_then(|cid| ToolCallId::new(cid).ok());
        if item_id.is_some() || output_index.is_some() || call_id_opt.is_some() {
            let item_ref = OpenItemRef {
                item_id: item_id.clone(),
                output_index,
                call_id: call_id_opt,
            };
            if !self.open_items.iter().any(|existing| {
                existing.matches(
                    item_ref.item_id.as_deref(),
                    item_ref.output_index,
                    item_ref.call_id.as_ref(),
                )
            }) {
                self.open_items.push(item_ref);
            }
        }

        if item["type"].as_str() != Some("function_call") {
            return Ok(Vec::new());
        }

        let raw_call_id = item["call_id"]
            .as_str()
            .or_else(|| item["id"].as_str())
            .unwrap_or("");
        let call_id =
            ToolCallId::new(raw_call_id).map_err(|err| ProviderError::StreamCorrupted {
                message: format!("missing or invalid Responses function_call id: {err}"),
            })?;
        let name = item["name"].as_str().unwrap_or("").to_owned();

        if let Some(ref id_str) = item_id {
            self.calls_by_item_id
                .insert(id_str.clone(), call_id.clone());
        }
        if let Some(idx) = output_index {
            self.calls_by_index.insert(idx, call_id.clone());
        }

        self.note_tool_call();
        let mut out = vec![ModelStreamEvent::ToolCallStart {
            id: call_id.clone(),
            name: name.clone(),
        }];
        let mut state = ResponsesToolCallState {
            id: call_id.clone(),
            name,
            emitted_args: String::new(),
            started: true,
        };
        if let Some(initial_args) = item["arguments"].as_str()
            && !initial_args.is_empty()
        {
            Self::append_missing_args(&mut state, initial_args, &mut out);
        }
        self.calls_by_id.insert(call_id, state);
        Ok(out)
    }

    fn handle_func_args_delta(
        &mut self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let delta = payload["delta"].as_str().unwrap_or("");
        if delta.is_empty() {
            return Ok(Vec::new());
        }

        let Some(call_id) = self.lookup_call_id(payload) else {
            return Err(ProviderError::StreamCorrupted {
                message: "received function_call_arguments.delta for unknown tool item".to_owned(),
            });
        };

        if let Some(slot) = self.calls_by_id.get_mut(&call_id) {
            slot.emitted_args.push_str(delta);
        }

        Ok(vec![ModelStreamEvent::ToolCallArgsDelta {
            id: call_id,
            delta: delta.to_owned(),
        }])
    }

    fn handle_func_args_done(&mut self, payload: &Value) -> Vec<ModelStreamEvent> {
        let final_args = payload["arguments"].as_str().unwrap_or("");
        if final_args.is_empty() {
            return Vec::new();
        }
        let Some(call_id) = self.lookup_call_id(payload) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(slot) = self.calls_by_id.get_mut(&call_id) {
            Self::append_missing_args(slot, final_args, &mut out);
        }
        out
    }

    fn handle_output_item_done(
        &mut self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let item = &payload["item"];
        let item_type = item["type"].as_str().unwrap_or("");
        let item_incomplete = item
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| s != "completed");
        let done_item_id = item["id"].as_str().filter(|s| !s.is_empty());
        let done_output_idx = payload["output_index"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok());
        let done_call_id = item["call_id"]
            .as_str()
            .and_then(|cid| ToolCallId::new(cid).ok());
        if !item_incomplete
            && let Some(pos) = self.open_items.iter().position(|entry| {
                entry.matches(done_item_id, done_output_idx, done_call_id.as_ref())
            })
        {
            self.open_items.remove(pos);
        }

        let events = match item_type {
            "function_call" => {
                self.handle_function_call_done(item, done_item_id, done_output_idx, done_call_id)?
            }
            "reasoning" => self.handle_reasoning_done(item),
            "message" => {
                if !item_incomplete {
                    self.has_open_text = false;
                    self.saw_completed_non_reasoning_item = true;
                }
                if let Some(parts) = item["content"].as_array()
                    && parts.iter().any(|p| p["type"].as_str() == Some("refusal"))
                {
                    self.note_refusal();
                }
                Vec::new()
            }
            other => {
                if !other.is_empty() && !item_incomplete {
                    self.saw_completed_non_reasoning_item = true;
                }
                Vec::new()
            }
        };

        // 绝不因单个 reasoning 项或未完成项结束就进入 CompletableOnEof；仅当非推理输出项完成且零挂起项/文本时才允许 EOF 收尾。
        if !item_incomplete
            && self.phase == ResponsesStreamPhase::Streaming
            && item_type != "reasoning"
            && self.saw_completed_non_reasoning_item
            && !self.has_open_items_or_text()
        {
            self.phase = ResponsesStreamPhase::CompletableOnEof;
        }
        Ok(events)
    }

    fn handle_function_call_done(
        &mut self,
        item: &Value,
        done_item_id: Option<&str>,
        done_output_idx: Option<usize>,
        done_call_id: Option<ToolCallId>,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        if item
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| s != "completed")
        {
            // 未完成的 function_call（如 status == "incomplete"）保持挂起、不发射 ToolCallEnd，
            // 也不进入 CompletableOnEof，让上层在 MaxTokens 时干净丢弃且早 EOF 不伪造 Done。
            return Ok(Vec::new());
        }

        self.note_tool_call();
        self.saw_completed_non_reasoning_item = true;
        let from_item = done_item_id.and_then(|id| self.calls_by_item_id.remove(id));
        let from_idx = done_output_idx.and_then(|idx| self.calls_by_index.remove(&idx));
        let from_call_id = done_call_id.filter(|cid| self.calls_by_id.contains_key(cid));
        let existing_id = from_item.or(from_idx).or(from_call_id);

        let mut out = Vec::new();
        let mut slot = if let Some(id) = existing_id
            && let Some(st) = self.calls_by_id.remove(&id)
        {
            st
        } else {
            // 兼容部分网关跳过 output_item.added 直接在 output_item.done 返回完整 function_call
            let raw_id = item["call_id"]
                .as_str()
                .or_else(|| item["id"].as_str())
                .unwrap_or("");
            let id = ToolCallId::new(raw_id).map_err(|err| ProviderError::StreamCorrupted {
                message: format!(
                    "missing or invalid Responses function_call id in output_item.done: {err}"
                ),
            })?;
            let name = item["name"].as_str().unwrap_or("").to_owned();
            out.push(ModelStreamEvent::ToolCallStart {
                id: id.clone(),
                name: name.clone(),
            });
            ResponsesToolCallState {
                id,
                name,
                emitted_args: String::new(),
                started: true,
            }
        };

        // 清理 calls_by_item_id / calls_by_index 中所有指向该 slot.id 的残留映射，
        // 防止部分字段缺失时在 flush_open_tool_calls 阶段重复发射 ToolCallEnd。
        self.calls_by_item_id.retain(|_, v| *v != slot.id);
        self.calls_by_index.retain(|_, v| *v != slot.id);

        if slot.name.is_empty()
            && let Some(name) = item["name"].as_str().filter(|s| !s.is_empty())
        {
            name.clone_into(&mut slot.name);
            out.push(ModelStreamEvent::ToolCallStart {
                id: slot.id.clone(),
                name: slot.name.clone(),
            });
        } else if !slot.started {
            slot.started = true;
            out.push(ModelStreamEvent::ToolCallStart {
                id: slot.id.clone(),
                name: slot.name.clone(),
            });
        }

        if let Some(final_args) = item["arguments"].as_str() {
            Self::append_missing_args(&mut slot, final_args, &mut out);
        }

        out.push(ModelStreamEvent::ToolCallEnd { id: slot.id });
        Ok(out)
    }

    fn handle_reasoning_done(&mut self, item: &Value) -> Vec<ModelStreamEvent> {
        let had_text = std::mem::replace(&mut self.has_open_reasoning_text, false);
        let fallback_summary = if had_text {
            String::new()
        } else {
            extract_reasoning_summary_text(item)
        };
        let enc = item["encrypted_content"].as_str().filter(|s| !s.is_empty());

        let mut out = Vec::new();
        if let Some(enc_blob) = enc {
            if had_text {
                out.push(ModelStreamEvent::ThinkingSignature(enc_blob.to_owned()));
            } else if !fallback_summary.is_empty() {
                // ThinkingDelta 会驱动 StreamAccumulator 先落盘前一个带签名的思考块，防止多段签名拼接损坏
                out.push(ModelStreamEvent::ThinkingDelta(fallback_summary));
                out.push(ModelStreamEvent::ThinkingSignature(enc_blob.to_owned()));
            } else {
                // 无摘要文本的加密推理块先发 RedactedThinking 强制切分块边界，避免多段 encrypted_content 串接
                out.push(ModelStreamEvent::RedactedThinking);
                out.push(ModelStreamEvent::ThinkingSignature(enc_blob.to_owned()));
            }
        } else if !had_text && !fallback_summary.is_empty() {
            out.push(ModelStreamEvent::ThinkingDelta(fallback_summary));
        }
        out
    }

    fn handle_completed(&mut self, payload: &Value) -> Vec<ModelStreamEvent> {
        if self.phase == ResponsesStreamPhase::DoneEmitted {
            return Vec::new();
        }
        self.phase = ResponsesStreamPhase::DoneEmitted;

        let mut out = Vec::new();
        let usage_val = &payload["response"]["usage"];
        if let Some(usage) = extract_responses_usage(usage_val) {
            out.push(ModelStreamEvent::Usage(usage));
        }

        self.flush_open_tool_calls(&mut out);

        out.push(ModelStreamEvent::Done {
            stop_reason: self.stop_hint.to_stop_reason(),
        });
        out
    }

    fn handle_incomplete(
        &mut self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let reason = payload["response"]["incomplete_details"]["reason"]
            .as_str()
            .unwrap_or("");
        if looks_like_context_overflow(reason) {
            return Err(ProviderError::ContextOverflow {
                prompt_tokens: None,
                limit: None,
                message: format!("OpenAI Responses incomplete due to '{reason}'"),
            });
        }

        if self.phase == ResponsesStreamPhase::DoneEmitted {
            return Ok(Vec::new());
        }
        self.phase = ResponsesStreamPhase::DoneEmitted;

        let mut out = Vec::new();
        if let Some(usage) = extract_responses_usage(&payload["response"]["usage"]) {
            out.push(ModelStreamEvent::Usage(usage));
        }

        let stop_reason =
            if reason == "content_filter" || self.stop_hint == ResponsesStopHint::Refusal {
                StopReason::Refusal
            } else {
                StopReason::MaxTokens
            };
        if stop_reason == StopReason::MaxTokens {
            // `MaxTokens` 截断时保留未闭合工具调用（不补发 `ToolCallEnd`），
            // 由上层 `StreamAccumulator::drop_incomplete_tool_calls()` 丢弃半截工具调用。
            self.calls_by_index.clear();
            self.calls_by_item_id.clear();
            self.calls_by_id.clear();
        } else {
            self.flush_open_tool_calls(&mut out);
        }

        out.push(ModelStreamEvent::Done { stop_reason });
        Ok(out)
    }

    fn flush_open_tool_calls(&mut self, out: &mut Vec<ModelStreamEvent>) {
        let mut seen = BTreeSet::new();
        for id in std::mem::take(&mut self.calls_by_index)
            .into_values()
            .chain(std::mem::take(&mut self.calls_by_item_id).into_values())
            .chain(std::mem::take(&mut self.calls_by_id).into_keys())
        {
            if seen.insert(id.clone()) {
                out.push(ModelStreamEvent::ToolCallEnd { id });
            }
        }
    }
}

fn extract_reasoning_summary_text(item: &Value) -> String {
    let Some(parts) = item["summary"].as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for part in parts {
        if let Some(text) = part["text"].as_str().filter(|s| !s.is_empty()) {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

fn extract_delta<F>(payload: &Value, wrap: F) -> Vec<ModelStreamEvent>
where
    F: FnOnce(String) -> ModelStreamEvent,
{
    payload["delta"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| vec![wrap(s.to_owned())])
        .unwrap_or_default()
}

fn extract_responses_usage(usage: &Value) -> Option<TokenUsage> {
    let obj = usage.as_object()?;
    let total_input = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let output_tokens = obj
        .get("output_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached_tokens = obj
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    // 设计意图：与 Chat Completions 相同，Responses API 的 input_tokens 也包含 cached_tokens，必须去重。
    Some(TokenUsage {
        input_tokens: total_input.saturating_sub(cached_tokens),
        output_tokens,
        cache_read_tokens: cached_tokens,
        cache_write_tokens: 0,
    })
}

fn parse_responses_error(payload: &Value) -> ProviderError {
    let err_obj = if payload["response"]["error"].is_object() {
        &payload["response"]["error"]
    } else if payload["error"].is_object() {
        &payload["error"]
    } else {
        payload
    };

    let err_type = err_obj["type"].as_str().unwrap_or("");
    let code = err_obj["code"].as_str().unwrap_or("");
    let status = err_obj["code"]
        .as_u64()
        .or_else(|| err_obj["status"].as_u64())
        .and_then(|v| u16::try_from(v).ok());
    let message = err_obj["message"]
        .as_str()
        .unwrap_or("OpenAI Responses stream error")
        .to_owned();

    classify_stream_error(err_type, code, status, message)
}

#[cfg(test)]
mod tests {
    use medal_core::{ReasoningEffort, ToolRegistry};
    use medal_protocol::{CapabilityKind, ConcurrencySafety, ToolSpec};

    use super::*;

    #[test]
    fn responses_wire_builder_handles_astra_reasoning_cache_and_round_trip() {
        let mut reg = ToolRegistry::new();
        reg.register(std::sync::Arc::new(StubSpecTool)).unwrap();

        let call_id = ToolCallId::new("call_resp_1").unwrap();
        let req = ModelRequest {
            model: "gpt-6.3-astra".to_owned(),
            system_prompt: "You are medal.".to_owned(),
            messages: vec![
                Message::user_text("read Cargo.toml"),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        text: "need Cargo.toml".to_owned(),
                        signature: Some("enc_blob_xyz".to_owned()),
                        redacted: true,
                    },
                    ContentBlock::ToolUse {
                        id: call_id.clone(),
                        name: "read_file".to_owned(),
                        input: json!({"path": "Cargo.toml"}),
                    },
                ]),
                Message::tool_results(vec![ContentBlock::tool_result_text(call_id, "ok", false)]),
            ],
            tools: reg.specs(),
            max_tokens: 16_384,
            temperature: Some(0.3),
            thinking: ThinkingConfig::adaptive_with_display(
                ReasoningEffort::High,
                ThinkingDisplay::Summarized,
            ),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Extended,
            cache_key: Some("medal-session-123".to_owned()),
        };

        let cfg = OpenAiResponsesConfig::new("sk-resp-secret").with_service_tier("fast");
        let debug_str = format!("{cfg:?}");
        assert!(!debug_str.contains("sk-resp-secret"));
        assert!(debug_str.contains("<redacted>"));

        let body = build_request_body(&req, &cfg);
        assert_eq!(body["model"], "gpt-6.3-astra");
        assert_eq!(body["instructions"], "You are medal.");
        assert_eq!(body["max_output_tokens"], 16_384);
        assert_eq!(body["store"], false);
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["reasoning"]["summary"], "auto");
        assert_eq!(body["prompt_cache_key"], "medal-session-123");
        assert_eq!(body["prompt_cache_retention"], "24h");
        assert_eq!(body["service_tier"], "fast");
        assert!(body.get("temperature").is_none());

        assert_eq!(body["tools"][0]["type"], "function");
        assert_eq!(body["tools"][0]["name"], "read_file");

        let input = body["input"].as_array().unwrap();
        assert_eq!(input.len(), 4);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[1]["type"], "reasoning");
        assert_eq!(input[1]["encrypted_content"], "enc_blob_xyz");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[2]["call_id"], "call_resp_1");
        assert_eq!(input[3]["type"], "function_call_output");
        assert_eq!(input[3]["call_id"], "call_resp_1");
    }

    #[test]
    fn responses_sse_parser_extracts_reasoning_tool_calls_usage_and_incomplete() {
        let mut parser = OpenAiResponsesSseParser::default();
        let frames = [
            (
                "response.reasoning_summary_text.delta",
                r#"{"delta":"analyzing deps"}"#,
            ),
            (
                "response.output_item.done",
                r#"{"output_index":0,"item":{"id":"rs_1","type":"reasoning","encrypted_content":"enc_999"}}"#,
            ),
            ("response.output_text.delta", r#"{"delta":"Reading now."}"#),
            (
                "response.output_item.added",
                r#"{"output_index":1,"item":{"id":"fc_1","type":"function_call","call_id":"call_42","name":"read_file"}}"#,
            ),
            (
                "response.function_call_arguments.delta",
                r#"{"item_id":"fc_1","output_index":1,"delta":"{\"path\":\"a.rs\"}"}"#,
            ),
            (
                "response.output_item.done",
                r#"{"output_index":1,"item":{"id":"fc_1","type":"function_call","call_id":"call_42"}}"#,
            ),
            (
                "response.completed",
                r#"{"response":{"status":"completed","usage":{"input_tokens":1000,"output_tokens":60,"input_tokens_details":{"cached_tokens":750}}}}"#,
            ),
        ];

        let mut events = Vec::new();
        for (evt, data) in frames {
            events.extend(parser.feed(evt, data).unwrap());
        }

        assert!(events.contains(&ModelStreamEvent::ThinkingDelta(
            "analyzing deps".to_owned()
        )));
        assert!(events.contains(&ModelStreamEvent::ThinkingSignature("enc_999".to_owned())));
        assert!(events.contains(&ModelStreamEvent::TextDelta("Reading now.".to_owned())));
        assert!(events.contains(&ModelStreamEvent::ToolCallStart {
            id: ToolCallId::new("call_42").unwrap(),
            name: "read_file".to_owned(),
        }));
        assert!(events.contains(&ModelStreamEvent::ToolCallArgsDelta {
            id: ToolCallId::new("call_42").unwrap(),
            delta: r#"{"path":"a.rs"}"#.to_owned(),
        }));
        assert!(events.contains(&ModelStreamEvent::ToolCallEnd {
            id: ToolCallId::new("call_42").unwrap(),
        }));
        assert!(events.contains(&ModelStreamEvent::Usage(TokenUsage {
            input_tokens: 250,
            output_tokens: 60,
            cache_read_tokens: 750,
            cache_write_tokens: 0,
        })));
        assert_eq!(
            events.last(),
            Some(&ModelStreamEvent::Done {
                stop_reason: StopReason::ToolUse
            })
        );

        let mut inc_parser = OpenAiResponsesSseParser::default();
        let inc_evts = inc_parser
            .feed(
                "response.incomplete",
                r#"{"response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
            )
            .unwrap();
        assert_eq!(
            inc_evts,
            vec![ModelStreamEvent::Done {
                stop_reason: StopReason::MaxTokens
            }]
        );

        let mut overflow_parser = OpenAiResponsesSseParser::default();
        let err = overflow_parser
            .feed(
                "response.incomplete",
                r#"{"response":{"incomplete_details":{"reason":"context_length_exceeded"}}}"#,
            )
            .unwrap_err();
        assert!(err.is_context_overflow());
    }

    #[test]
    fn responses_incomplete_max_tokens_leaves_open_tool_calls_unclosed() {
        // MaxTokens 截断时未闭合的 function_call 不得补发 ToolCallEnd，避免执行截断后的空参数
        let mut trunc_call_parser = OpenAiResponsesSseParser::default();
        let mut trunc_evts = Vec::new();
        for (evt, data) in [
            (
                "response.output_item.added",
                r#"{"output_index":0,"item":{"id":"fc_open","type":"function_call","call_id":"call_open_trunc","name":"write_file"}}"#,
            ),
            (
                "response.function_call_arguments.delta",
                r#"{"item_id":"fc_open","output_index":0,"delta":"{\"path\":\"a.rs\",\"content\":\"cut"}"#,
            ),
            (
                "response.incomplete",
                r#"{"response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
            ),
        ] {
            trunc_evts.extend(trunc_call_parser.feed(evt, data).unwrap());
        }
        assert!(trunc_evts.iter().any(|e| matches!(
            e,
            ModelStreamEvent::ToolCallStart { id, name }
                if id.as_str() == "call_open_trunc" && name == "write_file"
        )));
        assert!(
            !trunc_evts
                .iter()
                .any(|e| matches!(e, ModelStreamEvent::ToolCallEnd { .. })),
            "MaxTokens incomplete must not emit ToolCallEnd for open calls: {trunc_evts:?}"
        );
        assert_eq!(
            trunc_evts.last(),
            Some(&ModelStreamEvent::Done {
                stop_reason: StopReason::MaxTokens
            })
        );
    }

    #[test]
    fn malformed_non_object_tool_use_input_is_wrapped_as_json_object() {
        // 畸形非对象 ToolUse::input 回传时应包裹为合法 JSON 对象字符串
        let cfg = OpenAiResponsesConfig::new("sk-resp-test");
        let bad_req = ModelRequest {
            model: "gpt-6.3-astra".to_owned(),
            system_prompt: String::new(),
            messages: vec![
                Message::user_text("hi"),
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolUse {
                        id: ToolCallId::new("call_resp_bad").unwrap(),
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
        let raw_args = body["input"][1]["arguments"].as_str().unwrap();
        let parsed_args: Value = serde_json::from_str(raw_args).unwrap();
        assert!(
            parsed_args.is_object(),
            "expected JSON object, got {raw_args}"
        );
        assert_eq!(parsed_args["_invalid_input"], "{broken");
    }

    #[test]
    fn encodes_multimodal_input_images_files_and_tool_outputs() {
        let call_id = ToolCallId::new("call_resp_mm").unwrap();
        let req = ModelRequest {
            model: "gpt-6.3-astra".to_owned(),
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
                Message::tool_results(vec![ContentBlock::ToolResult {
                    tool_use_id: call_id,
                    content: vec![
                        medal_protocol::ToolOutputBlock::text("chart.png"),
                        medal_protocol::ToolOutputBlock::image_base64("image/png", "AAAA", None),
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

        let body = build_request_body(&req, &OpenAiResponsesConfig::new("sk-test"));
        assert_eq!(body["input"][0]["content"][1]["type"], "input_image");
        assert_eq!(body["input"][0]["content"][2]["type"], "input_file");
        assert_eq!(body["input"][1]["type"], "function_call_output");
        assert_eq!(body["input"][1]["output"][1]["type"], "input_image");
    }

    #[test]
    fn responses_sse_parser_handles_message_fallback_args_done_eof_and_separated_reasoning() {
        // 1. event="message" 回退 payload["type"] + function_call_arguments.done 补齐未流式下发的参数
        //    + output_item.done 不重复下发已有参数 + 两段独立 reasoning 块不串接加密签名
        let mut parser = OpenAiResponsesSseParser::default();
        let frames = [
            (
                "message",
                r#"{"type":"response.output_item.done","output_index":0,"item":{"id":"rs_1","type":"reasoning","encrypted_content":"enc_block_1"}}"#,
            ),
            (
                "message",
                r#"{"type":"response.output_item.done","output_index":1,"item":{"id":"rs_2","type":"reasoning","encrypted_content":"enc_block_2"}}"#,
            ),
            (
                "message",
                r#"{"type":"response.output_item.added","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_done_args","name":"read_file"}}"#,
            ),
            (
                "message",
                r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","output_index":2,"arguments":"{\"path\":\"Cargo.toml\"}"}"#,
            ),
            (
                "message",
                r#"{"type":"response.output_item.done","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_done_args","name":"read_file","arguments":"{\"path\":\"Cargo.toml\"}"}}"#,
            ),
            // 跳过 output_item.added 直接在 output_item.done 返回第二个工具调用
            (
                "message",
                r#"{"type":"response.output_item.done","output_index":3,"item":{"id":"fc_2","type":"function_call","call_id":"call_only_done","name":"glob","arguments":"{\"pattern\":\"*.rs\"}"}}"#,
            ),
        ];

        let mut events = Vec::new();
        for (evt, data) in frames {
            events.extend(parser.feed(evt, data).unwrap());
        }
        // 模拟网关省略 response.completed 直接正常 EOF：finish_on_eof 补发 Done
        events.extend(parser.finish_on_eof());

        // 两段 reasoning 块各自被 RedactedThinking 隔开，防止 StreamAccumulator 拼接损坏
        assert_eq!(
            &events[0..4],
            &[
                ModelStreamEvent::RedactedThinking,
                ModelStreamEvent::ThinkingSignature("enc_block_1".to_owned()),
                ModelStreamEvent::RedactedThinking,
                ModelStreamEvent::ThinkingSignature("enc_block_2".to_owned()),
            ]
        );

        let args_for_fc1: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                ModelStreamEvent::ToolCallArgsDelta { id, delta }
                    if id.as_str() == "call_done_args" =>
                {
                    Some(delta.as_str())
                }
                _ => None,
            })
            .collect();
        assert_eq!(args_for_fc1, vec![r#"{"path":"Cargo.toml"}"#]);

        assert!(events.contains(&ModelStreamEvent::ToolCallStart {
            id: ToolCallId::new("call_only_done").unwrap(),
            name: "glob".to_owned(),
        }));
        assert!(events.contains(&ModelStreamEvent::ToolCallArgsDelta {
            id: ToolCallId::new("call_only_done").unwrap(),
            delta: r#"{"pattern":"*.rs"}"#.to_owned(),
        }));
        assert_eq!(
            events.last(),
            Some(&ModelStreamEvent::Done {
                stop_reason: StopReason::ToolUse
            })
        );

        // 2. 流内错误分类（overloaded_error / server_error / rate_limit_error）
        let mut err_parser = OpenAiResponsesSseParser::default();
        assert!(matches!(
            err_parser
                .feed(
                    "message",
                    r#"{"type":"error","error":{"type":"overloaded_error","message":"overloaded"}}"#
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
                    "response.failed",
                    r#"{"response":{"error":{"code":"server_error","message":"internal"}}}"#
                )
                .unwrap_err(),
            ProviderError::Transient { .. }
        ));
        assert!(matches!(
            err_parser
                .feed(
                    "response.failed",
                    r#"{"response":{"error":{"code":"rate_limit_exceeded","message":"429"}}}"#
                )
                .unwrap_err(),
            ProviderError::RateLimited { .. }
        ));
    }

    #[test]
    fn responses_gates_cache_retention_normalizes_effort_and_marks_tool_errors() {
        let call_err = ToolCallId::new("call_err").unwrap();
        let req = ModelRequest {
            model: "o3".to_owned(),
            system_prompt: String::new(),
            messages: vec![
                Message::user_text("run"),
                Message::tool_results(vec![ContentBlock::tool_result_text(
                    call_err,
                    "permission denied",
                    true,
                )]),
            ],
            tools: Vec::new(),
            max_tokens: 1024,
            temperature: None,
            thinking: ThinkingConfig::adaptive(ReasoningEffort::XHigh),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Extended,
            cache_key: None,
        };

        // 第三方网关默认不发送 prompt_cache_retention；o3 不支持 xhigh -> 规范化为 high；is_error 附带 [ERROR]
        let proxy_cfg =
            OpenAiResponsesConfig::new("sk-proxy").with_base_url("https://proxy.corp.internal/v1");
        let proxy_body = build_request_body(&req, &proxy_cfg);
        assert!(proxy_body.get("prompt_cache_retention").is_none());
        assert_eq!(proxy_body["reasoning"]["effort"], "high");
        assert_eq!(
            proxy_body["input"][1]["output"],
            "[ERROR]\npermission denied"
        );

        // 显式覆写 with_extended_cache_retention 时第三方网关也可开启
        let explicit_cfg = proxy_cfg.with_extended_cache_retention("24h");
        let explicit_body = build_request_body(&req, &explicit_cfg);
        assert_eq!(explicit_body["prompt_cache_retention"], "24h");

        // gpt-6.3-astra 支持 xhigh，但 Max 规范化为 high
        let official_cfg = OpenAiResponsesConfig::new("sk-official");
        let astra_xhigh = ModelRequest {
            model: "gpt-6.3-astra".to_owned(),
            thinking: ThinkingConfig::adaptive(ReasoningEffort::XHigh),
            ..req.clone()
        };
        assert_eq!(
            build_request_body(&astra_xhigh, &official_cfg)["reasoning"]["effort"],
            "xhigh"
        );
        let astra_max = ModelRequest {
            model: "gpt-6.3-astra".to_owned(),
            thinking: ThinkingConfig::adaptive(ReasoningEffort::Max),
            ..req
        };
        assert_eq!(
            build_request_body(&astra_max, &official_cfg)["reasoning"]["effort"],
            "high"
        );
    }

    #[test]
    fn responses_sse_does_not_emit_fake_done_after_reasoning_or_mid_text_eof() {
        // 1. reasoning 项结束后紧跟半截输出文本并发生 EOF：绝不能伪造 Done！
        let mut p1 = OpenAiResponsesSseParser::default();
        let _ = p1
            .feed(
                "response.output_item.done",
                r#"{"output_index":0,"item":{"id":"rs_1","type":"reasoning","encrypted_content":"enc_1"}}"#,
            )
            .unwrap();
        let _ = p1
            .feed(
                "response.output_text.delta",
                r#"{"delta":"halfway answer"}"#,
            )
            .unwrap();
        assert_eq!(
            p1.finish_on_eof(),
            [],
            "mid-text EOF after reasoning must not emit fake Done"
        );

        // 2. 仅 reasoning 项完成即发生 EOF（无消息/工具项且无 [DONE]）：也不得伪造 Done
        let mut p2 = OpenAiResponsesSseParser::default();
        let _ = p2
            .feed(
                "response.output_item.done",
                r#"{"output_index":0,"item":{"id":"rs_1","type":"reasoning","encrypted_content":"enc_1"}}"#,
            )
            .unwrap();
        assert_eq!(
            p2.finish_on_eof(),
            [],
            "reasoning-only EOF must not emit fake Done"
        );

        // 3. 前一个非推理项完成后，又开启新项并中途断流：CompletableOnEof 必须被重置回 Streaming
        let mut p3 = OpenAiResponsesSseParser::default();
        let _ = p3
            .feed(
                "response.output_item.done",
                r#"{"output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"glob","arguments":"{}"}}"#,
            )
            .unwrap();
        let _ = p3
            .feed(
                "response.output_item.added",
                r#"{"output_index":1,"item":{"id":"msg_1","type":"message"}}"#,
            )
            .unwrap();
        let _ = p3
            .feed("response.output_text.delta", r#"{"delta":"trunc"}"#)
            .unwrap();
        assert_eq!(
            p3.finish_on_eof(),
            [],
            "EOF with open message item must not emit fake Done"
        );
    }

    #[test]
    fn responses_incomplete_function_call_omits_tool_call_end_and_does_not_complete_on_eof() {
        let mut parser = OpenAiResponsesSseParser::default();
        let mut events = Vec::new();
        events.extend(
            parser
                .feed(
                    "response.output_item.added",
                    r#"{"output_index":0,"item":{"id":"fc_inc_1","type":"function_call","call_id":"call_inc_1","name":"write_file"}}"#,
                )
                .unwrap(),
        );
        events.extend(
            parser
                .feed(
                    "response.function_call_arguments.delta",
                    r#"{"item_id":"fc_inc_1","output_index":0,"delta":"{\"path\":\"a.rs\",\"content\":\"hel"}"#,
                )
                .unwrap(),
        );
        events.extend(
            parser
                .feed(
                    "response.output_item.done",
                    r#"{"output_index":0,"item":{"id":"fc_inc_1","type":"function_call","call_id":"call_inc_1","name":"write_file","arguments":"{\"path\":\"a.rs\",\"content\":\"hel","status":"incomplete"}}"#,
                )
                .unwrap(),
        );

        // 若在 response.incomplete 到达前发生 EOF，绝不伪造 Done { ToolUse }
        assert_eq!(
            parser.finish_on_eof(),
            [],
            "incomplete function_call item must not allow finish_on_eof to fabricate Done"
        );

        events.extend(
            parser
                .feed(
                    "response.incomplete",
                    r#"{"response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}"#,
                )
                .unwrap(),
        );

        assert!(
            events.iter().any(|e| matches!(
                e,
                ModelStreamEvent::ToolCallStart { id, name }
                    if id.as_str() == "call_inc_1" && name == "write_file"
            )),
            "expected ToolCallStart: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, ModelStreamEvent::ToolCallEnd { .. })),
            "incomplete function_call must not emit ToolCallEnd: {events:?}"
        );
        assert_eq!(
            events.last(),
            Some(&ModelStreamEvent::Done {
                stop_reason: StopReason::MaxTokens
            })
        );
    }

    #[test]
    fn responses_output_item_done_falls_back_to_call_id_and_cleans_stale_maps() {
        let mut parser = OpenAiResponsesSseParser::default();
        let mut events = Vec::new();
        events.extend(
            parser
                .feed(
                    "response.output_item.added",
                    r#"{"output_index":0,"item":{"id":"fc_item_1","type":"function_call","call_id":"call_fallback_1","name":"read_file"}}"#,
                )
                .unwrap(),
        );
        events.extend(
            parser
                .feed(
                    "response.function_call_arguments.delta",
                    r#"{"item_id":"fc_item_1","output_index":0,"delta":"{\"path\":\"lib.rs\"}"}"#,
                )
                .unwrap(),
        );
        // output_item.done 省略 item.id 与 output_index，仅携带 call_id
        events.extend(
            parser
                .feed(
                    "response.output_item.done",
                    r#"{"item":{"type":"function_call","call_id":"call_fallback_1","name":"read_file","arguments":"{\"path\":\"lib.rs\"}"}}"#,
                )
                .unwrap(),
        );
        events.extend(
            parser
                .feed(
                    "response.completed",
                    r#"{"response":{"status":"completed"}}"#,
                )
                .unwrap(),
        );

        let starts = events
            .iter()
            .filter(|e| matches!(e, ModelStreamEvent::ToolCallStart { .. }))
            .count();
        let deltas = events
            .iter()
            .filter(|e| matches!(e, ModelStreamEvent::ToolCallArgsDelta { .. }))
            .count();
        let ends = events
            .iter()
            .filter(|e| matches!(e, ModelStreamEvent::ToolCallEnd { .. }))
            .count();
        assert_eq!(starts, 1, "ToolCallStart must not duplicate: {events:?}");
        assert_eq!(
            deltas, 1,
            "ToolCallArgsDelta must not duplicate: {events:?}"
        );
        assert_eq!(ends, 1, "ToolCallEnd must not duplicate: {events:?}");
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
