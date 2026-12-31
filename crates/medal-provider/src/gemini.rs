//! 原生 Google Gemini API（`streamGenerateContent?alt=sse`）适配器。
//!
//! # 特性亮点
//! - **原生 `thoughtSignature` 无损往返**：解析流式 `parts[].thoughtSignature` 存入
//!   [`ContentBlock::Thinking::signature`]，并在多轮函数调用/追问时精确回传至对应模型 part；
//! - **显式 Context Caching（`cachedContent`）**：支持挂载 Gemini 服务端缓存资源名；
//! - **原生多模态**：通过 `inlineData` 传输图片与 PDF 文档，同时支持工具声明与函数结果回传。

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    BoxStream, CoreError, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities,
    ProviderError, ReasoningEffort, ThinkingMode,
};
use medal_protocol::{ContentBlock, Message, Role, StopReason, TokenUsage, ToolCallId};
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use serde_json::{Value, json};

const GEMINI_MODEL_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'&')
    .add(b'/')
    .add(b':')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'\\')
    .add(b'{')
    .add(b'}');

use crate::credentials::{CredentialProvider, ResolvedCredential, StaticCredential};
use crate::http::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_SSE_IDLE_TIMEOUT, HttpClientConfig, MAX_ERROR_BODY_BYTES,
    apply_safe_extra_headers, build_http_client_for_url_with_config, classify_http_error,
    classify_stream_error, drive_sse_stream_with_options, map_reqwest_error,
    normalize_tool_use_input, read_bounded_text_lossy, redact_headers_for_debug,
    redact_url_for_debug, render_tool_output_text, resolve_media_to_base64,
};

/// Google Gemini 原生 API 默认基础地址。
pub const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com";

/// [`GeminiProvider`] 配置。
#[derive(Clone)]
pub struct GeminiConfig {
    /// 异步凭据提供者（支持 API Key `x-goog-api-key` 或 OAuth Bearer）。
    pub credential: Arc<dyn CredentialProvider>,
    /// API 基础 URL（默认 `https://generativelanguage.googleapis.com`）。
    pub base_url: String,
    /// 可选显式 Gemini Context Caching 资源名称（如 `"cachedContents/abc123"`）。
    pub cached_content: Option<String>,
    /// 额外透传 HTTP 请求头（使用 `BTreeMap` 保持确定性）。
    pub extra_headers: BTreeMap<String, String>,
    /// 模型能力声明。
    pub capabilities: ProviderCapabilities,
    /// HTTP 连接超时。
    pub connect_timeout: Duration,
    /// SSE 相邻实质数据帧之间的空闲超时（同时作为 HTTP 读超时）。
    pub idle_timeout: Duration,
    /// 可选单次请求总超时（默认 `None`）。
    pub request_timeout: Option<Duration>,
    /// 可选企业私有根 CA 证书 PEM 文件路径。
    pub ca_cert_path: Option<PathBuf>,
    /// 可选显式代理 URL（支持 `http://`/`https://`/`socks5h://`）。
    pub proxy_url: Option<String>,
}

impl fmt::Debug for GeminiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let redacted_base_url = redact_url_for_debug(&self.base_url);
        let redacted_headers = redact_headers_for_debug(&self.extra_headers);
        let redacted_proxy = self.proxy_url.as_deref().map(redact_url_for_debug);
        f.debug_struct("GeminiConfig")
            .field("credential", &self.credential.name())
            .field("base_url", &redacted_base_url)
            .field("cached_content", &self.cached_content)
            .field("extra_headers", &redacted_headers)
            .field("capabilities", &self.capabilities)
            .field("connect_timeout", &self.connect_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("ca_cert_path", &self.ca_cert_path)
            .field("proxy_url", &redacted_proxy)
            .finish()
    }
}

impl GeminiConfig {
    /// 使用 Google AI Studio API Key 构造默认 Gemini 配置（1M 上下文窗口、原生思考与工具调用）。
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            credential: Arc::new(StaticCredential::header("x-goog-api-key", api_key)),
            base_url: DEFAULT_GEMINI_BASE_URL.to_owned(),
            cached_content: None,
            extra_headers: BTreeMap::new(),
            capabilities: ProviderCapabilities {
                context_window: 1_048_576,
                max_output_tokens: 65_536,
                supports_thinking: true,
                supports_prompt_cache: true,
                supports_tool_use: true,
            },
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_timeout: DEFAULT_SSE_IDLE_TIMEOUT,
            request_timeout: None,
            ca_cert_path: None,
            proxy_url: None,
        }
    }

    /// 覆盖 API Base URL。
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// 配置显式 Gemini `cachedContent` 资源名称。
    #[must_use]
    pub fn with_cached_content(mut self, cached_content: impl Into<String>) -> Self {
        self.cached_content = Some(cached_content.into());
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

    /// 批量应用共享 [`HttpClientConfig`] 中的企业网络、超时与透传头设置。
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

/// 原生 Google Gemini `streamGenerateContent` 流式模型适配器。
#[derive(Clone)]
pub struct GeminiProvider {
    config: GeminiConfig,
    client: reqwest::Client,
}

impl fmt::Debug for GeminiProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GeminiProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl GeminiProvider {
    /// 创建 [`GeminiProvider`] 并初始化 HTTP 客户端。
    pub fn new(config: GeminiConfig) -> Result<Self, CoreError> {
        if config.base_url.trim().is_empty() {
            return Err(CoreError::Config {
                message: "gemini base_url must not be empty".to_owned(),
            });
        }
        let client =
            build_http_client_for_url_with_config(&config.http_client_config(), &config.base_url)?;
        Self::with_client(config, client)
    }

    /// 使用调用方提供的共享 [`reqwest::Client`] 构造 [`GeminiProvider`]，实现跨模型/子代理连接池复用。
    pub fn with_client(config: GeminiConfig, client: reqwest::Client) -> Result<Self, CoreError> {
        if config.base_url.trim().is_empty() {
            return Err(CoreError::Config {
                message: "gemini base_url must not be empty".to_owned(),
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
impl ModelProvider for GeminiProvider {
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
        let base = self.config.base_url.trim_end_matches('/');
        let raw_model = request
            .model
            .strip_prefix("models/")
            .unwrap_or(&request.model);
        let model_path = utf8_percent_encode(raw_model, GEMINI_MODEL_ENCODE_SET);
        let url = format!("{base}/v1beta/models/{model_path}:streamGenerateContent?alt=sse");
        let cached_content = self.config.cached_content.clone();
        let body = crate::http::encode_request(move || {
            build_request_body(&request, cached_content.as_deref())
        })
        .await?;

        let cred = self.config.credential.resolve().await?;
        let mut req_builder = self
            .client
            .post(url)
            .header("content-type", "application/json");
        if let Some(req_timeout) = self.config.request_timeout {
            req_builder = req_builder.timeout(req_timeout);
        }
        req_builder = match cred {
            ResolvedCredential::Bearer(tok) => req_builder.bearer_auth(tok),
            ResolvedCredential::Header { name, value } => req_builder.header(name, value),
            _ => req_builder,
        };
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
            GeminiSseParser::default(),
            self.config.idle_timeout,
            |parser, _evt, data| parser.feed(data),
            GeminiSseParser::finish_on_eof,
        ))
    }
}

/// 将标准 [`ModelRequest`] 转换为 Google Gemini / Vertex AI `generateContent` JSON 请求体。
pub(crate) fn build_request_body(request: &ModelRequest, cached_content: Option<&str>) -> Value {
    let mut root = serde_json::Map::new();

    if let Some(cache_name) = cached_content
        && !cache_name.trim().is_empty()
    {
        root.insert("cachedContent".to_owned(), json!(cache_name.trim()));
    } else if !request.system_prompt.is_empty() {
        root.insert(
            "systemInstruction".to_owned(),
            json!({
                "parts": [{ "text": request.system_prompt }]
            }),
        );
    }

    let contents = encode_gemini_contents(&request.messages);
    root.insert("contents".to_owned(), Value::Array(contents));

    if !request.tools.is_empty() {
        let decls: Vec<Value> = request
            .tools
            .iter()
            .map(|spec| {
                json!({
                    "name": spec.name,
                    "description": spec.description,
                    "parameters": spec.input_schema
                })
            })
            .collect();
        root.insert(
            "tools".to_owned(),
            json!([{ "functionDeclarations": decls }]),
        );
    }

    let mut gen_cfg = serde_json::Map::new();
    gen_cfg.insert("maxOutputTokens".to_owned(), json!(request.max_tokens));
    if let Some(temp) = request.temperature {
        gen_cfg.insert("temperature".to_owned(), json!(temp));
    }

    if request.thinking.is_enabled() {
        let mut thinking_cfg = serde_json::Map::new();
        thinking_cfg.insert("includeThoughts".to_owned(), json!(true));
        match request.thinking.mode {
            ThinkingMode::Budget { budget_tokens } => {
                thinking_cfg.insert("thinkingBudget".to_owned(), json!(budget_tokens));
            }
            ThinkingMode::Adaptive { .. } => {
                let budget = match request.thinking.effort {
                    Some(ReasoningEffort::Low) => 2_048,
                    Some(ReasoningEffort::Medium) | None => 8_192,
                    Some(ReasoningEffort::High) => 16_384,
                    Some(ReasoningEffort::XHigh | ReasoningEffort::Max) => 32_768,
                };
                thinking_cfg.insert("thinkingBudget".to_owned(), json!(budget));
            }
            ThinkingMode::Disabled => {}
        }
        gen_cfg.insert("thinkingConfig".to_owned(), Value::Object(thinking_cfg));
    }
    root.insert("generationConfig".to_owned(), Value::Object(gen_cfg));

    Value::Object(root)
}

fn encode_gemini_contents(messages: &[Message]) -> Vec<Value> {
    let mut tool_names: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for msg in messages {
        for block in &msg.content {
            if let ContentBlock::ToolUse { id, name, .. } = block {
                tool_names.insert(id.as_str().to_owned(), name.clone());
            }
        }
    }

    let mut contents: Vec<Value> = Vec::new();
    for msg in messages {
        let wire_role = match msg.role {
            Role::Assistant => "model",
            Role::System | Role::User | Role::Tool => "user",
        };
        let parts = encode_gemini_parts(&msg.content, &tool_names);
        if parts.is_empty() {
            continue;
        }
        if let Some(last) = contents.last_mut()
            && last["role"].as_str() == Some(wire_role)
            && let Some(arr) = last["parts"].as_array_mut()
        {
            arr.extend(parts);
        } else {
            contents.push(json!({ "role": wire_role, "parts": parts }));
        }
    }
    contents
}

#[allow(clippy::too_many_lines)]
fn encode_gemini_parts(
    blocks: &[ContentBlock],
    tool_names: &std::collections::HashMap<String, String>,
) -> Vec<Value> {
    let mut parts = Vec::new();
    let mut pending_thought_sig: Option<String> = None;

    for block in blocks {
        match block {
            ContentBlock::Text { text } if !text.is_empty() => {
                let mut obj = serde_json::Map::new();
                obj.insert("text".to_owned(), json!(text));
                if let Some(sig) = pending_thought_sig.take() {
                    obj.insert("thoughtSignature".to_owned(), json!(sig));
                }
                parts.push(Value::Object(obj));
            }
            ContentBlock::Thinking {
                text, signature, ..
            } if !text.is_empty() || signature.is_some() => {
                if let Some(sig) = signature {
                    pending_thought_sig = Some(sig.clone());
                }
                if !text.is_empty() {
                    let mut obj = serde_json::Map::new();
                    obj.insert("thought".to_owned(), json!(true));
                    obj.insert("text".to_owned(), json!(text));
                    if let Some(sig) = signature {
                        obj.insert("thoughtSignature".to_owned(), json!(sig));
                    }
                    parts.push(Value::Object(obj));
                }
            }
            ContentBlock::Image {
                media_type, source, ..
            } => {
                if let Some(data) = resolve_media_to_base64(source) {
                    parts.push(json!({
                        "inlineData": {
                            "mimeType": media_type,
                            "data": data
                        }
                    }));
                }
            }
            ContentBlock::Document {
                media_type,
                source,
                extracted_text,
                title,
            } => {
                if let Some(data) = resolve_media_to_base64(source) {
                    parts.push(json!({
                        "inlineData": {
                            "mimeType": media_type,
                            "data": data
                        }
                    }));
                } else if let Some(text) = extracted_text {
                    let label = title.as_deref().unwrap_or(media_type.as_str());
                    parts.push(json!({ "text": format!("[Document: {label}]\n{text}") }));
                }
            }
            ContentBlock::ToolUse { id, name, input } => {
                let wire_input = normalize_tool_use_input(input);
                let mut obj = serde_json::Map::new();
                obj.insert(
                    "functionCall".to_owned(),
                    json!({
                        "id": id.as_str(),
                        "name": name,
                        "args": wire_input.as_ref()
                    }),
                );
                if let Some(sig) = pending_thought_sig.take() {
                    obj.insert("thoughtSignature".to_owned(), json!(sig));
                }
                parts.push(Value::Object(obj));
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => {
                let fn_name = tool_names
                    .get(tool_use_id.as_str())
                    .map_or("tool", String::as_str);
                let response_obj = if *is_error {
                    json!({ "error": render_tool_output_text(content) })
                } else {
                    json!({ "output": render_tool_output_text(content) })
                };
                parts.push(json!({
                    "functionResponse": {
                        "id": tool_use_id.as_str(),
                        "name": fn_name,
                        "response": response_obj
                    }
                }));
                for item in content {
                    if let medal_protocol::ToolOutputBlock::Image {
                        media_type, source, ..
                    } = item
                        && let Some(data) = resolve_media_to_base64(source)
                    {
                        parts.push(json!({
                            "inlineData": { "mimeType": media_type, "data": data }
                        }));
                    }
                }
            }
            _ => {}
        }
    }

    parts
}

/// 纯函数 Google Gemini SSE 解析器（兼容 Gemini API 与 Vertex AI Gemini）。
#[derive(Debug, Default)]
pub(crate) struct GeminiSseParser {
    call_counter: usize,
    saw_tool_call: bool,
    last_stop_reason: Option<StopReason>,
    last_usage: TokenUsage,
    done_emitted: bool,
}

impl GeminiSseParser {
    pub(crate) fn feed(&mut self, data: &str) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            return Ok(Vec::new());
        }
        let val: Value =
            serde_json::from_str(trimmed).map_err(|err| ProviderError::StreamCorrupted {
                message: format!("invalid Gemini SSE JSON: {err}"),
            })?;

        if let Some(err_obj) = val.get("error").filter(|v| !v.is_null()) {
            let err_status = err_obj["status"].as_str().unwrap_or("");
            let err_code = err_obj["code"].as_str().unwrap_or("");
            let status = err_obj["code"].as_u64().and_then(|v| u16::try_from(v).ok());
            let msg = err_obj["message"]
                .as_str()
                .map_or_else(|| err_obj.to_string(), str::to_owned);
            return Err(classify_stream_error(err_status, err_code, status, msg));
        }

        let mut events = Vec::new();
        if let Some(usage) = val.get("usageMetadata") {
            let input_total = usage["promptTokenCount"].as_u64().unwrap_or(0);
            let cache_read = usage["cachedContentTokenCount"].as_u64().unwrap_or(0);
            let output_tokens = usage["candidatesTokenCount"]
                .as_u64()
                .unwrap_or(0)
                .saturating_add(usage["thoughtsTokenCount"].as_u64().unwrap_or(0));
            let next_usage = TokenUsage {
                input_tokens: input_total.saturating_sub(cache_read),
                output_tokens,
                cache_read_tokens: cache_read,
                cache_write_tokens: 0,
            };
            let delta = TokenUsage {
                input_tokens: next_usage
                    .input_tokens
                    .saturating_sub(self.last_usage.input_tokens),
                output_tokens: next_usage
                    .output_tokens
                    .saturating_sub(self.last_usage.output_tokens),
                cache_read_tokens: next_usage
                    .cache_read_tokens
                    .saturating_sub(self.last_usage.cache_read_tokens),
                cache_write_tokens: 0,
            };
            if !delta.is_empty() {
                self.last_usage = next_usage;
                events.push(ModelStreamEvent::Usage(delta));
            }
        }

        if let Some(candidate) = val["candidates"].as_array().and_then(|c| c.first()) {
            if let Some(parts) = candidate["content"]["parts"].as_array() {
                for part in parts {
                    self.parse_part(part, &mut events)?;
                }
            }
            if let Some(reason) = candidate["finishReason"].as_str() {
                self.last_stop_reason = Some(map_gemini_finish_reason(reason, self.saw_tool_call));
            }
        }

        Ok(events)
    }

    fn parse_part(
        &mut self,
        part: &Value,
        events: &mut Vec<ModelStreamEvent>,
    ) -> Result<(), ProviderError> {
        let is_thought = part["thought"].as_bool().unwrap_or(false);
        if let Some(text) = part["text"].as_str()
            && !text.is_empty()
        {
            if is_thought {
                events.push(ModelStreamEvent::ThinkingDelta(text.to_owned()));
            } else {
                events.push(ModelStreamEvent::TextDelta(text.to_owned()));
            }
        }
        if let Some(sig) = part["thoughtSignature"].as_str()
            && !sig.is_empty()
        {
            events.push(ModelStreamEvent::ThinkingSignature(sig.to_owned()));
        }
        if let Some(fc) = part.get("functionCall")
            && let Some(name) = fc["name"].as_str()
        {
            self.call_counter += 1;
            self.saw_tool_call = true;
            let raw_id = fc["id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map_or_else(
                    || format!("gemini_call_{}", self.call_counter),
                    str::to_owned,
                );
            let call_id =
                ToolCallId::new(raw_id).map_err(|err| ProviderError::StreamCorrupted {
                    message: format!("invalid Gemini function call id: {err}"),
                })?;
            let args_str = fc
                .get("args")
                .map_or_else(|| "{}".to_owned(), Value::to_string);
            events.push(ModelStreamEvent::ToolCallStart {
                id: call_id.clone(),
                name: name.to_owned(),
            });
            events.push(ModelStreamEvent::ToolCallArgsDelta {
                id: call_id.clone(),
                delta: args_str,
            });
            events.push(ModelStreamEvent::ToolCallEnd { id: call_id });
        }
        Ok(())
    }

    pub(crate) fn finish_on_eof(&mut self) -> Vec<ModelStreamEvent> {
        if self.done_emitted {
            return Vec::new();
        }
        self.done_emitted = true;
        let stop_reason = if self.saw_tool_call {
            StopReason::ToolUse
        } else {
            self.last_stop_reason.unwrap_or(StopReason::EndTurn)
        };
        vec![ModelStreamEvent::Done { stop_reason }]
    }
}

fn map_gemini_finish_reason(reason: &str, saw_tool_call: bool) -> StopReason {
    if saw_tool_call {
        return StopReason::ToolUse;
    }
    match reason {
        "MAX_TOKENS" => StopReason::MaxTokens,
        "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "BLOCKLIST" => StopReason::Refusal,
        _ => StopReason::EndTurn,
    }
}

#[cfg(test)]
mod tests {
    use medal_core::{CacheTtl, ThinkingConfig};

    use super::*;

    #[test]
    fn gemini_request_roundtrips_thought_signature_cache_and_multimodal() {
        let call_id = ToolCallId::new("call_1").unwrap();
        let req = ModelRequest {
            model: "gemini-2.5-pro".to_owned(),
            system_prompt: "Be concise.".to_owned(),
            messages: vec![
                Message::new(
                    Role::User,
                    vec![
                        ContentBlock::text("Analyze this"),
                        ContentBlock::image_base64("image/png", "iVBORw0KGgo="),
                    ],
                ),
                Message::assistant(vec![
                    ContentBlock::Thinking {
                        text: "step 1".to_owned(),
                        signature: Some("sig_gem_abc".to_owned()),
                        redacted: false,
                    },
                    ContentBlock::ToolUse {
                        id: call_id.clone(),
                        name: "read_file".to_owned(),
                        input: json!({ "path": "Cargo.toml" }),
                    },
                ]),
                Message::tool_results(vec![ContentBlock::tool_result_text(
                    call_id, "contents", false,
                )]),
            ],
            tools: Vec::new(),
            max_tokens: 4096,
            temperature: Some(0.2),
            thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };

        let body = build_request_body(&req, Some("cachedContents/ctx-1"));
        assert_eq!(body["cachedContent"], "cachedContents/ctx-1");
        assert!(body.get("systemInstruction").is_none());
        assert_eq!(
            body["contents"][0]["parts"][1]["inlineData"]["mimeType"],
            "image/png"
        );
        assert_eq!(
            body["contents"][1]["parts"][0]["thoughtSignature"],
            "sig_gem_abc"
        );
        assert_eq!(
            body["contents"][1]["parts"][1]["thoughtSignature"],
            "sig_gem_abc"
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            "read_file"
        );
    }

    #[test]
    fn gemini_sse_parser_extracts_thought_signature_tool_call_and_usage() {
        let mut parser = GeminiSseParser::default();
        let ev1 = parser
            .feed(
                r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"plan","thoughtSignature":"sig_99"},{"functionCall":{"name":"read_file","args":{"path":"a.rs"}}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":120,"cachedContentTokenCount":80,"candidatesTokenCount":25,"thoughtsTokenCount":15}}"#,
            )
            .unwrap();
        assert!(
            ev1.iter()
                .any(|e| matches!(e, ModelStreamEvent::ThinkingDelta(t) if t == "plan"))
        );
        assert!(
            ev1.iter()
                .any(|e| matches!(e, ModelStreamEvent::ThinkingSignature(s) if s == "sig_99"))
        );
        assert!(ev1.iter().any(
            |e| matches!(e, ModelStreamEvent::ToolCallStart { name, .. } if name == "read_file")
        ));
        assert!(ev1.iter().any(|e| matches!(
            e,
            ModelStreamEvent::Usage(u) if u.input_tokens == 40 && u.cache_read_tokens == 80 && u.output_tokens == 40
        )));

        let eof = parser.finish_on_eof();
        assert_eq!(
            eof,
            vec![ModelStreamEvent::Done {
                stop_reason: StopReason::ToolUse
            }]
        );

        // 内联 SSE 错误帧必须向上返回显式 ProviderError 而非静默忽略
        let mut err_parser = GeminiSseParser::default();
        let err = err_parser
            .feed(r#"{"error":{"code":429,"message":"quota exceeded"}}"#)
            .unwrap_err();
        assert!(matches!(err, ProviderError::RateLimited { .. }));

        // 无文本纯 signature 的 Thinking 块不得发出空 thought part，应直接挂载到随后的 functionCall 上
        let sig_only_parts = encode_gemini_parts(
            &[
                ContentBlock::Thinking {
                    text: String::new(),
                    signature: Some("sig_fc_only".to_owned()),
                    redacted: false,
                },
                ContentBlock::ToolUse {
                    id: ToolCallId::new("c2").unwrap(),
                    name: "read_file".to_owned(),
                    input: json!({"path":"lib.rs"}),
                },
            ],
            &std::collections::HashMap::new(),
        );
        assert_eq!(sig_only_parts.len(), 1);
        assert_eq!(sig_only_parts[0]["thoughtSignature"], "sig_fc_only");
        assert_eq!(sig_only_parts[0]["functionCall"]["name"], "read_file");
    }

    #[test]
    fn gemini_sse_classifies_overflow_resource_exhausted_and_transient_errors() {
        let mut parser = GeminiSseParser::default();

        // 1. RESOURCE_EXHAUSTED（即使无数字 code）归类为 RateLimited（可重试）
        let rate_err = parser
            .feed(r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"quota limit reached"}}"#)
            .unwrap_err();
        assert!(matches!(rate_err, ProviderError::RateLimited { .. }));
        assert!(rate_err.is_retryable());

        // 2. 上下文溢出归类为 ContextOverflow（触发自动压缩），而非不可重试 InvalidRequest
        let overflow_err = parser
            .feed(r#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"The input token count (1200000) exceeds the maximum number of tokens allowed (1048576)."}}"#)
            .unwrap_err();
        assert!(overflow_err.is_context_overflow());

        let payload_overflow = parser
            .feed(r#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"Request payload size exceeds the limit"}}"#)
            .unwrap_err();
        assert!(payload_overflow.is_context_overflow());

        // 3. UNAVAILABLE / INTERNAL 归类为 Transient（可重试）
        let unavail = parser
            .feed(r#"{"error":{"status":"UNAVAILABLE","message":"model temporarily overloaded"}}"#)
            .unwrap_err();
        assert!(matches!(unavail, ProviderError::Transient { .. }));
        assert!(unavail.is_retryable());

        let internal = parser
            .feed(r#"{"error":{"status":"INTERNAL","message":"internal backend failure"}}"#)
            .unwrap_err();
        assert!(matches!(internal, ProviderError::Transient { .. }));
        assert!(internal.is_retryable());

        // 4. 普通参数错误保持 InvalidRequest
        let invalid = parser
            .feed(r#"{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"unknown field foo"}}"#)
            .unwrap_err();
        assert!(matches!(invalid, ProviderError::InvalidRequest { .. }));
    }

    #[test]
    fn gemini_config_with_http_config_wires_timeouts_headers_proxy_and_ca() {
        let http = HttpClientConfig::new()
            .with_connect_timeout(Duration::from_secs(7))
            .with_idle_timeout(Duration::from_secs(45))
            .with_request_timeout(Some(Duration::from_secs(120)))
            .with_extra_header("X-Corp-Trace", "trace-99")
            .with_extra_header("X-Secret-Token", "super-secret")
            .with_ca_cert_path("/etc/ssl/corp-ca.pem")
            .with_proxy_url("http://user:pass@proxy.corp.local:8080");

        let cfg = GeminiConfig::new("AIza-secret").with_http_config(&http);
        assert_eq!(cfg.connect_timeout, Duration::from_secs(7));
        assert_eq!(cfg.idle_timeout, Duration::from_secs(45));
        assert_eq!(cfg.request_timeout, Some(Duration::from_secs(120)));
        assert_eq!(
            cfg.extra_headers.get("X-Corp-Trace").map(String::as_str),
            Some("trace-99")
        );
        assert_eq!(
            cfg.ca_cert_path.as_deref(),
            Some(std::path::Path::new("/etc/ssl/corp-ca.pem"))
        );
        assert_eq!(
            cfg.proxy_url.as_deref(),
            Some("http://user:pass@proxy.corp.local:8080")
        );

        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret"));
        assert!(!dbg.contains("pass@"));
        assert!(dbg.contains("<redacted>"));

        let shared = reqwest::Client::new();
        let provider = GeminiProvider::with_client(
            GeminiConfig::new("AIza-secret").with_idle_timeout(Duration::from_secs(20)),
            shared,
        )
        .unwrap();
        assert_eq!(provider.config.idle_timeout, Duration::from_secs(20));
    }

    #[test]
    fn gemini_config_debug_redacts_base_url_userinfo_and_query_params() {
        let cfg = GeminiConfig::new("AIza-secret")
            .with_base_url("https://alice:hunter2@gemini.proxy.local/v1?key=AIzaQuerySecret");
        let dbg = format!("{cfg:?}");
        assert!(
            !dbg.contains("alice"),
            "base_url username leaked into Debug: {dbg}"
        );
        assert!(
            !dbg.contains("hunter2"),
            "base_url password leaked into Debug: {dbg}"
        );
        assert!(
            !dbg.contains("AIzaQuerySecret"),
            "base_url query param leaked into Debug: {dbg}"
        );
        assert!(
            dbg.contains("?<redacted>"),
            "expected redacted query marker in Debug: {dbg}"
        );
        assert!(
            dbg.contains("%3Credacted%3E@gemini.proxy.local"),
            "expected redacted userinfo in Debug: {dbg}"
        );
    }
}
