//! 原生 Ollama API（`/api/chat` NDJSON 流式推理与 `/api/show` 自动上下文窗口探测）。

use std::collections::VecDeque;
use std::fmt::{self, Write as _};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use futures::{Stream, StreamExt, stream};
use medal_core::{
    BoxStream, CoreError, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities,
    ProviderError,
};
use medal_protocol::{ContentBlock, Message, Role, StopReason, TokenUsage, ToolCallId};
use serde_json::{Value, json};

use crate::http::{
    DEFAULT_SSE_IDLE_TIMEOUT, MAX_ERROR_BODY_BYTES, build_http_client_for_url, classify_http_error,
    join_text_blocks, map_reqwest_error, normalize_tool_use_input, read_bounded_text_lossy,
    render_tool_output_text, resolve_media_to_base64,
};

/// Ollama 本地默认基础 URL。
pub const DEFAULT_OLLAMA_BASE_URL: &str = "http://127.0.0.1:11434";
/// 单条 Ollama NDJSON 行最大缓冲上限（16 MiB，防畸形无换行流 OOM）。
const MAX_NDJSON_LINE_BYTES: usize = 16 * 1024 * 1024;

/// [`OllamaProvider`] 配置。
#[derive(Debug, Clone)]
pub struct OllamaConfig {
    /// Ollama 服务基础 URL（默认 `http://127.0.0.1:11434`）。
    pub base_url: String,
    /// 可选显式透传给 Ollama `options.num_ctx` 的上下文窗口大小。
    pub num_ctx: Option<u64>,
    /// 可选 `keep_alive` 参数（如 `"10m"`）。
    pub keep_alive: Option<String>,
    /// 模型能力声明（可通过 [`probe_ollama_model_capabilities`] 从 `/api/show` 自动探测更新）。
    pub capabilities: ProviderCapabilities,
    /// HTTP 连接超时。
    pub connect_timeout: Duration,
}

impl Default for OllamaConfig {
    fn default() -> Self {
        Self {
            base_url: DEFAULT_OLLAMA_BASE_URL.to_owned(),
            num_ctx: None,
            keep_alive: None,
            capabilities: ProviderCapabilities {
                context_window: 32_768,
                max_output_tokens: 8_192,
                supports_thinking: true,
                supports_prompt_cache: false,
                supports_tool_use: true,
            },
            connect_timeout: Duration::from_secs(15),
        }
    }
}

impl OllamaConfig {
    /// 指定基础 URL 构造配置。
    #[must_use]
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    /// 显式设置 `options.num_ctx` 并同步更新能力窗口。
    #[must_use]
    pub const fn with_num_ctx(mut self, num_ctx: u64) -> Self {
        self.num_ctx = Some(num_ctx);
        self.capabilities.context_window = num_ctx;
        self
    }
}

/// 通过 Ollama 原生 `POST /api/show` 自动探测指定模型的上下文窗口与能力画像。
pub async fn probe_ollama_model_capabilities(
    base_url: &str,
    model: &str,
) -> Result<ProviderCapabilities, ProviderError> {
    let client = build_http_client_for_url(Duration::from_secs(5), base_url).map_err(|err| {
        ProviderError::InvalidRequest {
            message: err.to_string(),
        }
    })?;
    let url = format!("{}/api/show", base_url.trim_end_matches('/'));
    let resp = client
        .post(url)
        .json(&json!({ "model": model }))
        .send()
        .await
        .map_err(map_reqwest_error)?;
    let status = resp.status();
    if !status.is_success() {
        let headers = resp.headers().clone();
        let body = read_bounded_text_lossy(resp, MAX_ERROR_BODY_BYTES).await;
        return Err(classify_http_error(status, &headers, &body));
    }
    let body: Value = resp.json().await.map_err(map_reqwest_error)?;
    Ok(parse_ollama_show_capabilities(&body))
}

/// 从 Ollama `/api/show` 响应 JSON 中提取 `context_length`、`tools` 与 `thinking` 能力。
pub fn parse_ollama_show_capabilities(show_json: &Value) -> ProviderCapabilities {
    let mut context_window = 32_768u64;
    if let Some(info) = show_json["model_info"].as_object() {
        for (k, v) in info {
            if k.ends_with(".context_length")
                && let Some(n) = v.as_u64()
                && n > 0
            {
                context_window = n;
                break;
            }
        }
    }
    let caps_arr = show_json["capabilities"].as_array();
    let has_cap = |name: &str| {
        caps_arr.is_some_and(|arr| {
            arr.iter()
                .any(|v| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(name)))
        })
    };
    let supports_tool_use = caps_arr.is_none() || has_cap("tools");
    let supports_thinking = caps_arr.is_none() || has_cap("thinking");

    ProviderCapabilities {
        context_window,
        max_output_tokens: (context_window / 4).clamp(4_096, 32_768),
        supports_thinking,
        supports_prompt_cache: false,
        supports_tool_use,
    }
}

/// 原生 Ollama `/api/chat` NDJSON 流式模型适配器。
pub struct OllamaProvider {
    config: OllamaConfig,
    client: reqwest::Client,
}

impl fmt::Debug for OllamaProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OllamaProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl OllamaProvider {
    /// 创建 [`OllamaProvider`] 并初始化 HTTP 客户端。
    pub fn new(config: OllamaConfig) -> Result<Self, CoreError> {
        if config.base_url.trim().is_empty() {
            return Err(CoreError::Config {
                message: "ollama base_url must not be empty".to_owned(),
            });
        }
        let client = build_http_client_for_url(config.connect_timeout, &config.base_url)?;
        Ok(Self { config, client })
    }
}

#[async_trait]
impl ModelProvider for OllamaProvider {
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
        let url = format!("{}/api/chat", self.config.base_url.trim_end_matches('/'));
        let config = self.config.clone();
        let body =
            crate::http::encode_request(move || build_request_body(&request, &config)).await?;
        let response = self
            .client
            .post(url)
            .header("content-type", "application/json")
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

        let raw_bytes = response
            .bytes_stream()
            .map(|res| res.map_err(map_reqwest_error));
        Ok(drive_ndjson_stream(
            raw_bytes,
            DEFAULT_SSE_IDLE_TIMEOUT,
            OllamaNdjsonParser::default(),
        ))
    }
}

/// 将标准 [`ModelRequest`] 转换为 Ollama `/api/chat` JSON 请求体（支持 `options.num_ctx`、多模态 `images` 与工具）。
pub(crate) fn build_request_body(request: &ModelRequest, config: &OllamaConfig) -> Value {
    let mut messages = Vec::new();
    if !request.system_prompt.is_empty() {
        messages.push(json!({
            "role": "system",
            "content": request.system_prompt
        }));
    }
    for msg in &request.messages {
        append_ollama_message(msg, &mut messages);
    }

    let mut options = serde_json::Map::new();
    options.insert("num_predict".to_owned(), json!(request.max_tokens));
    let num_ctx = config.num_ctx.unwrap_or(config.capabilities.context_window);
    if num_ctx > 0 {
        options.insert("num_ctx".to_owned(), json!(num_ctx));
    }
    if let Some(temp) = request.temperature {
        options.insert("temperature".to_owned(), json!(temp));
    }

    let mut root = serde_json::Map::new();
    root.insert("model".to_owned(), json!(request.model));
    root.insert("messages".to_owned(), Value::Array(messages));
    root.insert("stream".to_owned(), json!(true));
    root.insert("options".to_owned(), Value::Object(options));
    if request.thinking.is_enabled() {
        root.insert("think".to_owned(), json!(true));
    }
    if let Some(keep_alive) = &config.keep_alive {
        root.insert("keep_alive".to_owned(), json!(keep_alive));
    }
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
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
        root.insert("tools".to_owned(), Value::Array(tools));
    }
    Value::Object(root)
}

fn append_ollama_message(msg: &Message, out: &mut Vec<Value>) {
    match msg.role {
        Role::System => {
            let text = join_text_blocks(&msg.content);
            if !text.is_empty() {
                out.push(json!({ "role": "system", "content": text }));
            }
        }
        Role::User => {
            let mut text = join_text_blocks(&msg.content);
            let mut images = Vec::new();
            for block in &msg.content {
                match block {
                    ContentBlock::Image { source, .. } => {
                        if let Some(b64) = resolve_media_to_base64(source) {
                            images.push(json!(b64));
                        }
                    }
                    ContentBlock::Document {
                        title,
                        extracted_text: Some(doc_text),
                        ..
                    } => {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        if let Some(t) = title {
                            let _ = writeln!(text, "[Document: {t}]");
                        }
                        text.push_str(doc_text);
                    }
                    _ => {}
                }
            }
            let mut obj = serde_json::Map::new();
            obj.insert("role".to_owned(), json!("user"));
            obj.insert("content".to_owned(), json!(text));
            if !images.is_empty() {
                obj.insert("images".to_owned(), Value::Array(images));
            }
            out.push(Value::Object(obj));
        }
        Role::Assistant => {
            let text = join_text_blocks(&msg.content);
            let tool_calls: Vec<Value> = msg
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { name, input, .. } => Some(json!({
                        "function": {
                            "name": name,
                            "arguments": normalize_tool_use_input(input).as_ref()
                        }
                    })),
                    _ => None,
                })
                .collect();
            let mut obj = serde_json::Map::new();
            obj.insert("role".to_owned(), json!("assistant"));
            obj.insert("content".to_owned(), json!(text));
            if !tool_calls.is_empty() {
                obj.insert("tool_calls".to_owned(), Value::Array(tool_calls));
            }
            out.push(Value::Object(obj));
        }
        Role::Tool => {
            for block in &msg.content {
                if let ContentBlock::ToolResult { content, .. } = block {
                    let mut obj = serde_json::Map::new();
                    obj.insert("role".to_owned(), json!("tool"));
                    obj.insert(
                        "content".to_owned(),
                        json!(render_tool_output_text(content)),
                    );
                    let images: Vec<Value> = content
                        .iter()
                        .filter_map(|item| match item {
                            medal_protocol::ToolOutputBlock::Image { source, .. } => {
                                resolve_media_to_base64(source).map(|b64| json!(b64))
                            }
                            _ => None,
                        })
                        .collect();
                    if !images.is_empty() {
                        obj.insert("images".to_owned(), Value::Array(images));
                    }
                    out.push(Value::Object(obj));
                }
            }
        }
    }
}

/// 纯函数 Ollama `/api/chat` NDJSON 逐行解析器。
#[derive(Debug, Default)]
pub(crate) struct OllamaNdjsonParser {
    call_counter: usize,
    saw_tool_call: bool,
    done_emitted: bool,
}

impl OllamaNdjsonParser {
    pub(crate) fn feed_line(&mut self, line: &str) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let val: Value =
            serde_json::from_str(trimmed).map_err(|err| ProviderError::StreamCorrupted {
                message: format!("invalid Ollama NDJSON chunk: {err}"),
            })?;
        if let Some(err_msg) = val["error"].as_str() {
            return Err(ProviderError::InvalidRequest {
                message: err_msg.to_owned(),
            });
        }

        let mut events = Vec::new();
        if let Some(msg) = val.get("message") {
            if let Some(thinking) = msg["thinking"].as_str()
                && !thinking.is_empty()
            {
                events.push(ModelStreamEvent::ThinkingDelta(thinking.to_owned()));
            }
            if let Some(content) = msg["content"].as_str()
                && !content.is_empty()
            {
                events.push(ModelStreamEvent::TextDelta(content.to_owned()));
            }
            if let Some(calls) = msg["tool_calls"].as_array() {
                for call in calls {
                    if let Some(name) = call["function"]["name"].as_str() {
                        self.call_counter += 1;
                        self.saw_tool_call = true;
                        let call_id = ToolCallId::new(format!("ollama_call_{}", self.call_counter))
                            .map_err(|err| ProviderError::StreamCorrupted {
                                message: err.to_string(),
                            })?;
                        let args_str = call["function"]
                            .get("arguments")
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
                }
            }
        }

        if val["done"].as_bool() == Some(true) {
            let input_tokens = val["prompt_eval_count"].as_u64().unwrap_or(0);
            let output_tokens = val["eval_count"].as_u64().unwrap_or(0);
            if input_tokens > 0 || output_tokens > 0 {
                events.push(ModelStreamEvent::Usage(TokenUsage {
                    input_tokens,
                    output_tokens,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                }));
            }
            let stop_reason = if self.saw_tool_call {
                StopReason::ToolUse
            } else if val["done_reason"].as_str() == Some("length") {
                StopReason::MaxTokens
            } else {
                StopReason::EndTurn
            };
            self.done_emitted = true;
            events.push(ModelStreamEvent::Done { stop_reason });
        }

        Ok(events)
    }

    pub(crate) fn finish_on_eof(&mut self) -> Vec<ModelStreamEvent> {
        if self.done_emitted {
            return Vec::new();
        }
        self.done_emitted = true;
        vec![ModelStreamEvent::Done {
            stop_reason: if self.saw_tool_call {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            },
        }]
    }
}

fn drive_ndjson_stream<St>(
    byte_stream: St,
    idle_timeout: Duration,
    parser: OllamaNdjsonParser,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    St: Stream<Item = Result<Bytes, ProviderError>> + Send + 'static,
{
    type RawPin = Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send + 'static>>;
    let pinned: RawPin = Box::pin(byte_stream);
    let buf: Vec<u8> = Vec::new();
    let queue: VecDeque<Result<ModelStreamEvent, ProviderError>> = VecDeque::new();

    Box::pin(stream::unfold(
        (pinned, idle_timeout, parser, buf, queue, false),
        move |(mut bytes, timeout, mut parser, mut line_buf, mut queue, mut done)| async move {
            loop {
                if let Some(item) = queue.pop_front() {
                    return Some((item, (bytes, timeout, parser, line_buf, queue, done)));
                }
                if done {
                    return None;
                }
                match tokio::time::timeout(timeout, bytes.next()).await {
                    Ok(Some(Ok(chunk))) => {
                        // 只扫描本次收到的字节，残行跨分片累计。按单行限制长度，保留 EOF 尾行。
                        for part in chunk.split_inclusive(|&b| b == b'\n') {
                            if line_buf.len().saturating_add(part.len()) > MAX_NDJSON_LINE_BYTES {
                                done = true;
                                queue.push_back(Err(ProviderError::StreamCorrupted {
                                    message: format!(
                                        "Ollama NDJSON line exceeded {MAX_NDJSON_LINE_BYTES}-byte limit"
                                    ),
                                }));
                                break;
                            }
                            line_buf.extend_from_slice(part);
                            if part.last() != Some(&b'\n') {
                                continue;
                            }
                            let events = parser.feed_line(&String::from_utf8_lossy(&line_buf));
                            line_buf.clear();
                            match events {
                                Ok(evts) => queue.extend(evts.into_iter().map(Ok)),
                                Err(err) => {
                                    done = true;
                                    queue.push_back(Err(err));
                                    break;
                                }
                            }
                        }
                    }
                    Ok(Some(Err(err))) => {
                        done = true;
                        queue.push_back(Err(err));
                    }
                    Ok(None) => {
                        done = true;
                        if !line_buf.is_empty() {
                            let tail = String::from_utf8_lossy(&line_buf);
                            match parser.feed_line(&tail) {
                                Ok(evts) => queue.extend(evts.into_iter().map(Ok)),
                                Err(err) => queue.push_back(Err(err)),
                            }
                            line_buf.clear();
                        }
                        queue.extend(parser.finish_on_eof().into_iter().map(Ok));
                        if queue.is_empty() {
                            return None;
                        }
                    }
                    Err(_) => {
                        done = true;
                        queue.push_back(Err(ProviderError::Transient {
                            status: None,
                            message: "Ollama NDJSON stream idle timeout".to_owned(),
                        }));
                    }
                }
            }
        },
    ))
}

#[cfg(test)]
mod tests {
    use medal_core::{CacheTtl, ThinkingConfig};

    use super::*;

    #[test]
    fn ollama_show_capabilities_and_ndjson_streaming_work() {
        let show = json!({
            "model_info": { "qwen2.context_length": 131_072 },
            "capabilities": ["completion", "tools", "thinking"]
        });
        let caps = parse_ollama_show_capabilities(&show);
        assert_eq!(caps.context_window, 131_072);
        assert!(caps.supports_tool_use);
        assert!(caps.supports_thinking);

        let cfg = OllamaConfig::default().with_num_ctx(65_536);
        let req = ModelRequest {
            model: "qwen3:32b".to_owned(),
            system_prompt: "sys".to_owned(),
            messages: vec![Message::new(
                Role::User,
                vec![
                    ContentBlock::text("describe"),
                    ContentBlock::image_base64("image/png", "AAAA"),
                ],
            )],
            tools: Vec::new(),
            max_tokens: 2048,
            temperature: Some(0.1),
            thinking: ThinkingConfig::disabled(),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };
        let body = build_request_body(&req, &cfg);
        assert_eq!(body["options"]["num_ctx"], 65_536);
        assert_eq!(body["messages"][1]["images"][0], "AAAA");

        let mut parser = OllamaNdjsonParser::default();
        let e1 = parser
            .feed_line(
                r#"{"message":{"role":"assistant","thinking":"hmm","content":"hi"},"done":false}"#,
            )
            .unwrap();
        assert_eq!(
            e1,
            vec![
                ModelStreamEvent::ThinkingDelta("hmm".to_owned()),
                ModelStreamEvent::TextDelta("hi".to_owned())
            ]
        );
        let e2 = parser
            .feed_line(r#"{"message":{"role":"assistant","content":""},"done":true,"prompt_eval_count":50,"eval_count":12}"#)
            .unwrap();
        assert!(e2.iter().any(|e| matches!(e, ModelStreamEvent::Usage(u) if u.input_tokens == 50 && u.output_tokens == 12)));
        assert!(e2.iter().any(|e| matches!(
            e,
            ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn
            }
        )));
    }

    #[tokio::test]
    async fn ndjson_handles_split_utf8_multiple_lines_and_unterminated_tail() {
        let input = Bytes::from_static("{\"message\":{\"content\":\"中\"}}\r\n\n{\"message\":{\"content\":\"b\"}}\n{\"done\":true}".as_bytes());
        let split = input.iter().position(|&b| b >= 0x80).unwrap() + 1;
        let chunks = stream::iter([Ok(input.slice(..split)), Ok(input.slice(split..))]);
        let mut out = drive_ndjson_stream(
            chunks,
            Duration::from_secs(1),
            OllamaNdjsonParser::default(),
        );
        for text in ["中", "b"] {
            assert_eq!(
                out.next().await.unwrap().unwrap(),
                ModelStreamEvent::TextDelta(text.into())
            );
        }
        assert!(matches!(
            out.next().await,
            Some(Ok(ModelStreamEvent::Done { .. }))
        ));
        assert!(out.next().await.is_none());
    }

    #[tokio::test]
    async fn ollama_ndjson_stream_rejects_unbounded_line_without_newline() {
        let huge = Bytes::from(vec![b'a'; MAX_NDJSON_LINE_BYTES + 1]);
        let byte_stream = stream::iter(vec![Ok(huge)]);
        let mut out = drive_ndjson_stream(
            byte_stream,
            Duration::from_secs(5),
            OllamaNdjsonParser::default(),
        );
        let first = out.next().await.expect("error item");
        assert!(matches!(first, Err(ProviderError::StreamCorrupted { .. })));
    }
}
