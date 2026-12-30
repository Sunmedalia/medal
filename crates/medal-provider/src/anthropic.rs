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
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    BoxStream, CacheTtl, CoreError, ModelProvider, ModelRequest, ModelStreamEvent,
    ProviderCapabilities, ProviderError, ThinkingMode,
};
use medal_protocol::{ContentBlock, Role, StopReason, TokenUsage, ToolCallId};
use serde_json::{Value, json};

use crate::http::{
    build_http_client_for_url, classify_http_error, drive_sse_stream, looks_like_context_overflow,
    map_reqwest_error, normalize_tool_use_input, render_tool_output_text, resolve_media_to_base64,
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
            connect_timeout: Duration::from_secs(15),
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
            connect_timeout: Duration::from_secs(15),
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
            connect_timeout: Duration::from_secs(15),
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
}

impl fmt::Debug for AnthropicConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicConfig")
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .field("api_version", &self.api_version)
            .field("auth", &self.auth)
            .field("beta_headers", &self.beta_headers)
            .field("extra_headers", &self.extra_headers)
            .field("omit_temperature", &self.omit_temperature)
            .field("allow_unsigned_thinking", &self.allow_unsigned_thinking)
            .field("connect_timeout", &self.connect_timeout)
            .field("capabilities", &self.capabilities)
            .finish()
    }
}

/// 原生对接 Anthropic Messages API 的 [`ModelProvider`] 实现。
#[derive(Clone)]
pub struct AnthropicProvider {
    config: AnthropicConfig,
    client: reqwest::Client,
}

impl fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("config", &self.config)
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
        let client = build_http_client_for_url(config.connect_timeout, &config.base_url)?;
        Ok(Self { config, client })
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
        let base = self.config.base_url.trim_end_matches('/');
        // 与 gateway::anthropic_models_url 对齐：避免已含 `/v1` 后缀的代理地址拼出 `/v1/v1/messages`
        let url = if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        };
        let body = build_request_body(&request, &self.config);

        let send_request = |version: &str, auth: AnthropicAuth| {
            let mut req_builder = self
                .client
                .post(&url)
                .header("anthropic-version", version)
                .header("content-type", "application/json");
            req_builder = match auth {
                AnthropicAuth::Bearer => req_builder.bearer_auth(&self.config.api_key),
                AnthropicAuth::ApiKeyHeader => {
                    req_builder.header("x-api-key", &self.config.api_key)
                }
            };
            if !self.config.beta_headers.is_empty() {
                req_builder =
                    req_builder.header("anthropic-beta", self.config.beta_headers.join(","));
            }
            for (k, v) in &self.config.extra_headers {
                req_builder = req_builder.header(k.as_str(), v.as_str());
            }
            req_builder.json(&body).send()
        };

        let mut response = send_request(&self.config.api_version, self.config.auth)
            .await
            .map_err(|err| map_reqwest_error(&err))?;

        // 与 gateway::probe_provider_connection 保持一致：若默认现代头（2026-10-21 + Bearer）
        // 在传统 Anthropic/兼容代理上遭遇 400/401/403，自动降级重试一次 2023-06-01 + x-api-key；
        // 仅当降级返回 2xx 时替换响应，绝不吞掉真实的密钥错误。
        if !response.status().is_success()
            && matches!(response.status().as_u16(), 400 | 401 | 403)
            && self.config.api_version == "2026-10-21"
            && self.config.auth == AnthropicAuth::Bearer
            && !self.config.api_key.trim().is_empty()
            && let Ok(fallback) = send_request("2023-06-01", AnthropicAuth::ApiKeyHeader).await
            && fallback.status().is_success()
        {
            response = fallback;
        }

        let status = response.status();
        if !status.is_success() {
            let headers = response.headers().clone();
            let err_body = response.text().await.unwrap_or_default();
            return Err(classify_http_error(status, &headers, &err_body));
        }

        Ok(drive_sse_stream(
            response,
            AnthropicSseParser::default(),
            AnthropicSseParser::feed,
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

/// 将标准 [`ModelRequest`] 转换为 Anthropic Messages API JSON 请求体。
pub(crate) fn build_request_body(request: &ModelRequest, config: &AnthropicConfig) -> Value {
    let mut wire_msgs: Vec<WireMessage> = Vec::new();
    for msg in &request.messages {
        let (wire_role, blocks) = convert_message(msg, config.allow_unsigned_thinking);
        if blocks.is_empty() {
            continue;
        }
        // 设计意图：合并连续同角色消息（如 ToolResult 后紧跟用户 Steer 插话），满足 Anthropic 交替约束。
        if let Some(prev) = wire_msgs.last_mut()
            && prev.role == wire_role
        {
            prev.blocks.extend(blocks);
        } else {
            wire_msgs.push(WireMessage {
                role: wire_role,
                blocks,
            });
        }
    }

    if request.enable_prompt_cache
        && let Some(last_user) = wire_msgs.iter_mut().rev().find(|m| m.role == "user")
        && let Some(last_block) = last_user.blocks.last_mut()
    {
        attach_cache_control(last_block, request.cache_ttl);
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

    append_system_and_tools(&mut root, request);
    append_thinking_and_sampling(&mut root, request, config);

    Value::Object(root)
}

fn append_system_and_tools(root: &mut serde_json::Map<String, Value>, request: &ModelRequest) {
    if !request.system_prompt.is_empty() {
        let sys_val = if request.enable_prompt_cache {
            json!([{
                "type": "text",
                "text": request.system_prompt,
                "cache_control": cache_control_value(request.cache_ttl)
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
            attach_cache_control(last_tool, request.cache_ttl);
        }
        root.insert("tools".to_owned(), Value::Array(tools_json));
    }
}

fn append_thinking_and_sampling(
    root: &mut serde_json::Map<String, Value>,
    request: &ModelRequest,
    config: &AnthropicConfig,
) {
    match request.thinking.mode {
        ThinkingMode::Adaptive { display } => {
            root.insert(
                "thinking".to_owned(),
                json!({
                    "type": "adaptive",
                    "display": display.as_str()
                }),
            );
        }
        ThinkingMode::Budget { budget_tokens } => {
            let budget = budget_tokens.max(1_024);
            root.insert(
                "thinking".to_owned(),
                json!({ "type": "enabled", "budget_tokens": budget }),
            );
        }
        // 设计意图：Claude 5.6 思考常开，传入 {"type": "disabled"} 会返回 HTTP 400，故省略即可。
        ThinkingMode::Disabled => {}
    }

    if let Some(effort) = request.thinking.effort {
        root.insert(
            "output_config".to_owned(),
            json!({ "effort": effort.as_str() }),
        );
    }

    // 设计意图：2026-10-21 协议全局禁传采样参数；传统版本在开启 thinking 时同样必须省略 temperature。
    if !config.omit_temperature
        && matches!(request.thinking.mode, ThinkingMode::Disabled)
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

fn cache_control_value(ttl: CacheTtl) -> Value {
    match ttl {
        CacheTtl::Standard => json!({ "type": "ephemeral" }),
        CacheTtl::Extended => json!({ "type": "ephemeral", "ttl": "1h" }),
    }
}

fn attach_cache_control(val: &mut Value, ttl: CacheTtl) {
    if let Some(obj) = val.as_object_mut() {
        obj.insert("cache_control".to_owned(), cache_control_value(ttl));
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
}

/// 纯增量 Anthropic SSE 状态机，便于独立离线验证分片事件与错误映射。
#[derive(Debug, Default)]
pub(crate) struct AnthropicSseParser {
    blocks: BTreeMap<usize, ActiveBlock>,
    stop_reason: Option<StopReason>,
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

        let effective_event = if event_name.is_empty() {
            payload["type"].as_str().unwrap_or("")
        } else {
            event_name
        };

        match effective_event {
            "error" => Err(parse_stream_error(&payload)),
            "message_start" => Ok(parse_message_start(&payload)),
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
            _ => {}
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
        if let Some(reason_str) = payload["delta"]["stop_reason"].as_str() {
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
            let output_tokens = usage_obj
                .get("output_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if output_tokens > 0 {
                out.push(ModelStreamEvent::Usage(TokenUsage {
                    input_tokens: 0,
                    output_tokens,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }));
            }
        }
        Ok(out)
    }
}

fn parse_message_start(payload: &Value) -> Vec<ModelStreamEvent> {
    let Some(usage) = payload["message"]["usage"].as_object() else {
        return Vec::new();
    };
    let parsed = TokenUsage {
        input_tokens: usage
            .get("input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: usage
            .get("output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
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

fn parse_stream_error(payload: &Value) -> ProviderError {
    let err_type = payload["error"]["type"].as_str().unwrap_or("api_error");
    let message = payload["error"]["message"]
        .as_str()
        .unwrap_or("Anthropic stream error")
        .to_owned();

    match err_type {
        "authentication_error" | "permission_error" => ProviderError::Authentication { message },
        "rate_limit_error" => ProviderError::RateLimited {
            retry_after: None,
            message,
        },
        "overloaded_error" => ProviderError::Transient {
            status: Some(529),
            message,
        },
        "invalid_request_error" => {
            if looks_like_context_overflow(&message) {
                ProviderError::ContextOverflow {
                    prompt_tokens: None,
                    limit: None,
                    message,
                }
            } else {
                ProviderError::InvalidRequest { message }
            }
        }
        _ => ProviderError::StreamCorrupted { message },
    }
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
