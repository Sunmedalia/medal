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
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    BoxStream, CacheTtl, CoreError, ModelProvider, ModelRequest, ModelStreamEvent,
    ProviderCapabilities, ProviderError, ThinkingConfig, ThinkingDisplay, ThinkingMode,
};
use medal_protocol::{ContentBlock, Message, Role, StopReason, TokenUsage, ToolCallId};
use serde_json::{Value, json};

use crate::http::{
    build_http_client_for_url, classify_http_error, drive_sse_stream, join_text_blocks,
    looks_like_context_overflow, map_reqwest_error, normalize_tool_use_input,
    render_tool_output_text, resolve_media_to_data_url,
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
    /// 当请求开启 `CacheTtl::Extended` 时发送的 `prompt_cache_retention` 值（默认 `"12h"`，可覆盖为 `"24h"`）。
    pub extended_cache_retention: String,
    /// HTTP 建立连接超时。
    pub connect_timeout: Duration,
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
            extended_cache_retention: "12h".to_owned(),
            connect_timeout: Duration::from_secs(15),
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

    /// 链式覆写 `CacheTtl::Extended` 对应的 `prompt_cache_retention` 值（如 `"24h"` 或 `"in_memory"`）。
    #[must_use]
    pub fn with_extended_cache_retention(mut self, retention: impl Into<String>) -> Self {
        self.extended_cache_retention = retention.into();
        self
    }

    /// 设置是否省略 `temperature`。
    #[must_use]
    pub const fn with_omit_temperature(mut self, omit: bool) -> Self {
        self.omit_temperature = omit;
        self
    }
}

impl fmt::Debug for OpenAiResponsesConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenAiResponsesConfig")
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field("base_url", &self.base_url)
            .field("organization", &self.organization)
            .field("extra_headers", &self.extra_headers)
            .field("store", &self.store)
            .field(
                "include_encrypted_reasoning",
                &self.include_encrypted_reasoning,
            )
            .field("omit_temperature", &self.omit_temperature)
            .field("service_tier", &self.service_tier)
            .field("extended_cache_retention", &self.extended_cache_retention)
            .field("connect_timeout", &self.connect_timeout)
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
        let client = build_http_client_for_url(config.connect_timeout, &config.base_url)?;
        Ok(Self { config, client })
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
        let body = build_request_body(&request, &self.config);

        let mut req_builder = self
            .client
            .post(url)
            .header("content-type", "application/json");

        if let Some(key) = &self.config.api_key
            && !key.is_empty()
        {
            req_builder = req_builder.bearer_auth(key);
        }
        if let Some(org) = &self.config.organization {
            req_builder = req_builder.header("OpenAI-Organization", org);
        }
        for (k, v) in &self.config.extra_headers {
            req_builder = req_builder.header(k.as_str(), v.as_str());
        }

        let response = req_builder
            .json(&body)
            .send()
            .await
            .map_err(|err| map_reqwest_error(&err))?;

        let status = response.status();
        if !status.is_success() {
            let headers = response.headers().clone();
            let err_body = response.text().await.unwrap_or_default();
            return Err(classify_http_error(status, &headers, &err_body));
        }

        Ok(drive_sse_stream(
            response,
            OpenAiResponsesSseParser::default(),
            OpenAiResponsesSseParser::feed,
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

    if let Some(reasoning_val) = build_reasoning_object(&request.thinking) {
        root.insert("reasoning".to_owned(), reasoning_val);
    }

    if !config.store && config.include_encrypted_reasoning {
        root.insert("include".to_owned(), json!(["reasoning.encrypted_content"]));
    }

    if request.enable_prompt_cache {
        if let Some(key) = &request.cache_key {
            root.insert("prompt_cache_key".to_owned(), json!(key));
        }
        if request.cache_ttl == CacheTtl::Extended && !config.extended_cache_retention.is_empty() {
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
            ..
        } = block
        {
            let has_media = content
                .iter()
                .any(|b| matches!(b, medal_protocol::ToolOutputBlock::Image { .. }));
            if has_media {
                let mut parts = Vec::new();
                let text = render_tool_output_text(content);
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
                    "output": render_tool_output_text(content)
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

fn build_reasoning_object(thinking: &ThinkingConfig) -> Option<Value> {
    let mut obj = serde_json::Map::new();
    if let Some(effort) = thinking.effort {
        obj.insert("effort".to_owned(), json!(effort.as_str()));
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

/// OpenAI Responses API 语义化 SSE 状态机。
#[derive(Debug, Default)]
pub(crate) struct OpenAiResponsesSseParser {
    calls_by_item_id: BTreeMap<String, ToolCallId>,
    calls_by_index: BTreeMap<usize, ToolCallId>,
    saw_tool_call: bool,
    saw_refusal: bool,
    done_emitted: bool,
}

impl OpenAiResponsesSseParser {
    pub(crate) fn feed(
        &mut self,
        event_name: &str,
        data: &str,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(Vec::new());
        }

        let payload: Value =
            serde_json::from_str(trimmed).map_err(|err| ProviderError::StreamCorrupted {
                message: format!("invalid OpenAI Responses SSE JSON on '{event_name}': {err}"),
            })?;

        let kind = if event_name.is_empty() {
            payload["type"].as_str().unwrap_or("")
        } else {
            event_name
        };

        match kind {
            "response.output_item.added" => self.handle_output_item_added(&payload),
            "response.output_text.delta" => {
                Ok(extract_delta(&payload, ModelStreamEvent::TextDelta))
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                Ok(extract_delta(&payload, ModelStreamEvent::ThinkingDelta))
            }
            "response.refusal.delta" => {
                self.saw_refusal = true;
                Ok(extract_delta(&payload, ModelStreamEvent::TextDelta))
            }
            "response.function_call_arguments.delta" => self.handle_func_args_delta(&payload),
            "response.output_item.done" => Ok(self.handle_output_item_done(&payload)),
            "response.completed" | "response.done" => Ok(self.handle_completed(&payload)),
            "response.incomplete" => self.handle_incomplete(&payload),
            "response.failed" | "error" => Err(parse_responses_error(&payload)),
            _ => Ok(Vec::new()),
        }
    }

    fn handle_output_item_added(
        &mut self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let item = &payload["item"];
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
        let output_index = usize::try_from(payload["output_index"].as_u64().unwrap_or(0)).ok();

        if let Some(item_id) = item["id"].as_str()
            && !item_id.is_empty()
        {
            self.calls_by_item_id
                .insert(item_id.to_owned(), call_id.clone());
        }
        if let Some(idx) = output_index {
            self.calls_by_index.insert(idx, call_id.clone());
        }

        self.saw_tool_call = true;
        Ok(vec![ModelStreamEvent::ToolCallStart { id: call_id, name }])
    }

    fn handle_func_args_delta(
        &self,
        payload: &Value,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let delta = payload["delta"].as_str().unwrap_or("");
        if delta.is_empty() {
            return Ok(Vec::new());
        }

        let by_item = payload["item_id"]
            .as_str()
            .and_then(|id| self.calls_by_item_id.get(id));
        let by_idx = payload["output_index"]
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .and_then(|idx| self.calls_by_index.get(&idx));

        let Some(call_id) = by_item.or(by_idx) else {
            return Err(ProviderError::StreamCorrupted {
                message: "received function_call_arguments.delta for unknown tool item".to_owned(),
            });
        };

        Ok(vec![ModelStreamEvent::ToolCallArgsDelta {
            id: call_id.clone(),
            delta: delta.to_owned(),
        }])
    }

    fn handle_output_item_done(&mut self, payload: &Value) -> Vec<ModelStreamEvent> {
        let item = &payload["item"];
        match item["type"].as_str().unwrap_or("") {
            "function_call" => {
                self.saw_tool_call = true;
                let from_item = item["id"]
                    .as_str()
                    .and_then(|id| self.calls_by_item_id.remove(id));
                let from_idx = payload["output_index"]
                    .as_u64()
                    .and_then(|i| usize::try_from(i).ok())
                    .and_then(|idx| self.calls_by_index.remove(&idx));
                let maybe_id = from_item.or(from_idx);
                maybe_id
                    .map(|id| vec![ModelStreamEvent::ToolCallEnd { id }])
                    .unwrap_or_default()
            }
            "reasoning" => {
                if let Some(enc) = item["encrypted_content"].as_str()
                    && !enc.is_empty()
                {
                    vec![ModelStreamEvent::ThinkingSignature(enc.to_owned())]
                } else {
                    Vec::new()
                }
            }
            "message" => {
                if let Some(parts) = item["content"].as_array()
                    && parts.iter().any(|p| p["type"].as_str() == Some("refusal"))
                {
                    self.saw_refusal = true;
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn handle_completed(&mut self, payload: &Value) -> Vec<ModelStreamEvent> {
        if self.done_emitted {
            return Vec::new();
        }
        self.done_emitted = true;

        let mut out = Vec::new();
        let usage_val = &payload["response"]["usage"];
        if let Some(usage) = extract_responses_usage(usage_val) {
            out.push(ModelStreamEvent::Usage(usage));
        }

        self.flush_open_tool_calls(&mut out);

        let stop_reason = if self.saw_refusal {
            StopReason::Refusal
        } else if self.saw_tool_call {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        };
        out.push(ModelStreamEvent::Done { stop_reason });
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

        if self.done_emitted {
            return Ok(Vec::new());
        }
        self.done_emitted = true;

        let mut out = Vec::new();
        if let Some(usage) = extract_responses_usage(&payload["response"]["usage"]) {
            out.push(ModelStreamEvent::Usage(usage));
        }
        self.flush_open_tool_calls(&mut out);

        let stop_reason = if reason == "content_filter" || self.saw_refusal {
            StopReason::Refusal
        } else {
            StopReason::MaxTokens
        };
        out.push(ModelStreamEvent::Done { stop_reason });
        Ok(out)
    }

    fn flush_open_tool_calls(&mut self, out: &mut Vec<ModelStreamEvent>) {
        let mut seen = BTreeSet::new();
        for id in std::mem::take(&mut self.calls_by_index)
            .into_values()
            .chain(std::mem::take(&mut self.calls_by_item_id).into_values())
        {
            if seen.insert(id.clone()) {
                out.push(ModelStreamEvent::ToolCallEnd { id });
            }
        }
    }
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

    let code = err_obj["code"].as_str().unwrap_or("");
    let message = err_obj["message"]
        .as_str()
        .unwrap_or("OpenAI Responses stream error")
        .to_owned();

    if code.contains("rate_limit") {
        ProviderError::RateLimited {
            retry_after: None,
            message,
        }
    } else if code.contains("context_length") || looks_like_context_overflow(&message) {
        ProviderError::ContextOverflow {
            prompt_tokens: None,
            limit: None,
            message,
        }
    } else if code.contains("auth") || code.contains("invalid_api_key") {
        ProviderError::Authentication { message }
    } else {
        ProviderError::StreamCorrupted { message }
    }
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
        assert_eq!(body["prompt_cache_retention"], "12h");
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
