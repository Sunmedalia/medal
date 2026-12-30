//! 原生 AWS Bedrock Converse Stream 适配器（纯安全 Rust AWS SigV4 签名 + 二进制 EventStream 解码）。

use std::collections::{BTreeMap, VecDeque};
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
use percent_encoding::{AsciiSet, CONTROLS, utf8_percent_encode};
use ring::digest::{SHA256, digest};
use ring::hmac;
use serde_json::{Value, json};
use time::OffsetDateTime;

use crate::credentials::{AwsEnvCredential, CredentialProvider, ResolvedCredential};
use crate::http::{
    DEFAULT_SSE_IDLE_TIMEOUT, MAX_ERROR_BODY_BYTES, build_http_client_for_url, classify_http_error,
    map_reqwest_error, normalize_tool_use_input, read_bounded_text_lossy, render_tool_output_text,
    resolve_media_to_base64,
};

const AWS_URI_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'!')
    .add(b'"')
    .add(b'#')
    .add(b'$')
    .add(b'%')
    .add(b'&')
    .add(b'\'')
    .add(b'(')
    .add(b')')
    .add(b'*')
    .add(b'+')
    .add(b',')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

/// [`BedrockProvider`] 连接配置。
#[derive(Clone)]
pub struct BedrockConfig {
    /// 目标 AWS 区域（例如 `us-east-1`）。
    pub region: String,
    /// 可选自定义 Bedrock Runtime 端点（为空时使用 `https://bedrock-runtime.<region>.amazonaws.com`）。
    pub endpoint_override: Option<String>,
    /// 异步 AWS SigV4 凭据提供者（默认读取标准 `AWS_*` 环境变量）。
    pub credential: Arc<dyn CredentialProvider>,
    /// 模型能力声明。
    pub capabilities: ProviderCapabilities,
    /// HTTP 连接超时。
    pub connect_timeout: Duration,
}

impl fmt::Debug for BedrockConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BedrockConfig")
            .field("region", &self.region)
            .field("endpoint_override", &self.endpoint_override)
            .field("credential", &self.credential.name())
            .field("capabilities", &self.capabilities)
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

impl BedrockConfig {
    /// 基于标准 AWS 环境变量凭据构造 Bedrock 配置。
    pub fn from_env(region: impl Into<String>) -> Self {
        let region_str = region.into();
        Self {
            credential: Arc::new(AwsEnvCredential::new(region_str.clone())),
            region: region_str,
            endpoint_override: None,
            capabilities: ProviderCapabilities::default(),
            connect_timeout: Duration::from_secs(30),
        }
    }

    /// 覆盖 Bedrock Runtime 基础地址。
    #[must_use]
    pub fn with_endpoint(mut self, endpoint: impl Into<String>) -> Self {
        self.endpoint_override = Some(endpoint.into());
        self
    }

    /// 构造 Bedrock Converse Stream 端点 URL 与路径。
    pub fn converse_stream_url(&self, model_id: &str, active_region: &str) -> (String, String) {
        let base = self.endpoint_override.as_deref().map_or_else(
            || format!("https://bedrock-runtime.{active_region}.amazonaws.com"),
            |s| s.trim_end_matches('/').to_owned(),
        );
        let encoded_model = utf8_percent_encode(model_id, AWS_URI_ENCODE_SET).to_string();
        let path = format!("/model/{encoded_model}/converse-stream");
        (format!("{base}{path}"), path)
    }
}

/// 原生 AWS Bedrock Converse Stream 模型适配器。
pub struct BedrockProvider {
    config: BedrockConfig,
    client: reqwest::Client,
}

impl fmt::Debug for BedrockProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BedrockProvider")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl BedrockProvider {
    /// 创建 [`BedrockProvider`] 实例。
    pub fn new(config: BedrockConfig) -> Result<Self, CoreError> {
        let base = config
            .endpoint_override
            .as_deref()
            .unwrap_or("https://bedrock-runtime.us-east-1.amazonaws.com");
        let client = build_http_client_for_url(config.connect_timeout, base)?;
        Ok(Self { config, client })
    }
}

#[async_trait]
impl ModelProvider for BedrockProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        self.config.capabilities.clone()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        let cred = self.config.credential.resolve().await?;
        let ResolvedCredential::AwsSigV4 {
            access_key_id,
            secret_access_key,
            session_token,
            region,
        } = cred
        else {
            return Err(ProviderError::Authentication {
                message: "BedrockProvider requires AWS SigV4 credentials".to_owned(),
            });
        };

        let active_region = if region.is_empty() {
            self.config.region.clone()
        } else {
            region
        };
        let (url_str, raw_path) = self
            .config
            .converse_stream_url(&request.model, &active_region);
        let parsed_url =
            url::Url::parse(&url_str).map_err(|err| ProviderError::InvalidRequest {
                message: format!("invalid Bedrock URL: {err}"),
            })?;
        let host = parsed_url
            .host_str()
            .map(|h| match parsed_url.port() {
                Some(p) => format!("{h}:{p}"),
                None => h.to_owned(),
            })
            .ok_or_else(|| ProviderError::InvalidRequest {
                message: "Bedrock URL missing host".to_owned(),
            })?;

        let (body_bytes, signed) =
            tokio::task::spawn_blocking(move || {
                let body_bytes = serde_json::to_vec(&build_converse_request_body(&request))
                    .map_err(|err| ProviderError::InvalidRequest {
                        message: format!("failed to encode provider request: {err}"),
                    })?;
                let signed = sign_sigv4_headers(
                    &SigV4Params {
                        method: "POST",
                        host: &host,
                        canonical_uri: &raw_path,
                        canonical_query: "",
                        service: "bedrock",
                        region: &active_region,
                        access_key_id: &access_key_id,
                        secret_access_key: &secret_access_key,
                        session_token: session_token.as_deref(),
                        payload: &body_bytes,
                    },
                    OffsetDateTime::now_utc(),
                );
                Ok::<_, ProviderError>((body_bytes, signed))
            })
            .await
            .map_err(|err| ProviderError::InvalidRequest {
                message: format!("request preparation task failed: {err}"),
            })??;

        let mut req_builder = self
            .client
            .post(url_str)
            .header("content-type", "application/json")
            .header("accept", "application/vnd.amazon.eventstream");
        for (k, v) in signed {
            req_builder = req_builder.header(k, v);
        }

        let response = req_builder
            .body(body_bytes)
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
        Ok(drive_bedrock_eventstream(
            raw_bytes,
            DEFAULT_SSE_IDLE_TIMEOUT,
        ))
    }
}

// =============================================================================
// AWS SigV4 纯安全 Rust 签名器
// =============================================================================

/// AWS SigV4 签名输入参数。
#[derive(Debug)]
pub struct SigV4Params<'a> {
    /// HTTP 方法（如 `"POST"`）。
    pub method: &'a str,
    /// `Host` 请求头值。
    pub host: &'a str,
    /// 规范化 URI 路径（需预先按 AWS 规则百分号编码）。
    pub canonical_uri: &'a str,
    /// 规范化查询串（无查询参数为空串）。
    pub canonical_query: &'a str,
    /// 目标 AWS 服务名（如 `"bedrock"`）。
    pub service: &'a str,
    /// 目标 AWS 区域（如 `"us-east-1"`）。
    pub region: &'a str,
    /// AWS Access Key ID。
    pub access_key_id: &'a str,
    /// AWS Secret Access Key。
    pub secret_access_key: &'a str,
    /// 可选 STS Session Token。
    pub session_token: Option<&'a str>,
    /// 原始请求体字节。
    pub payload: &'a [u8],
}

/// 生成符合 AWS Signature Version 4 规范的签名 HTTP 头集合（`Authorization` / `x-amz-date` / `x-amz-content-sha256` / 可选 `x-amz-security-token`）。
pub fn sign_sigv4_headers(
    params: &SigV4Params<'_>,
    now: OffsetDateTime,
) -> BTreeMap<String, String> {
    let amz_date = format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        u8::from(now.month()),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
    let date_stamp = &amz_date[..8];
    let payload_hash = sha256_hex(params.payload);

    let mut canonical_headers_map = BTreeMap::new();
    canonical_headers_map.insert("host", params.host.to_owned());
    canonical_headers_map.insert("x-amz-content-sha256", payload_hash.clone());
    canonical_headers_map.insert("x-amz-date", amz_date.clone());
    if let Some(tok) = params.session_token {
        canonical_headers_map.insert("x-amz-security-token", tok.to_owned());
    }

    let mut canonical_headers = String::new();
    let mut signed_headers = String::new();
    for (idx, (k, v)) in canonical_headers_map.iter().enumerate() {
        let _ = writeln!(canonical_headers, "{k}:{}", v.trim());
        if idx > 0 {
            signed_headers.push(';');
        }
        signed_headers.push_str(k);
    }

    // AWS SigV4 要求 Canonical URI 对路径段中的保留字符二次编码（如 `%3A` -> `%253A`）
    let sigv4_uri = canonicalize_sigv4_uri(params.canonical_uri);
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        params.method,
        sigv4_uri,
        params.canonical_query,
        canonical_headers,
        signed_headers,
        payload_hash
    );

    let credential_scope = format!(
        "{date_stamp}/{}/{}/aws4_request",
        params.region, params.service
    );
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{}",
        sha256_hex(canonical_request.as_bytes())
    );

    let k_date = hmac_sha256(
        format!("AWS4{}", params.secret_access_key).as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = hmac_sha256(&k_date, params.region.as_bytes());
    let k_service = hmac_sha256(&k_region, params.service.as_bytes());
    let k_signing = hmac_sha256(&k_service, b"aws4_request");
    let signature = hex_encode(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        params.access_key_id
    );

    let mut out = BTreeMap::new();
    out.insert("authorization".to_owned(), authorization);
    out.insert("x-amz-date".to_owned(), amz_date);
    out.insert("x-amz-content-sha256".to_owned(), payload_hash);
    if let Some(tok) = params.session_token {
        out.insert("x-amz-security-token".to_owned(), tok.to_owned());
    }
    out
}

fn canonicalize_sigv4_uri(uri: &str) -> String {
    uri.split('/')
        .map(|seg| utf8_percent_encode(seg, AWS_URI_ENCODE_SET).to_string())
        .collect::<Vec<_>>()
        .join("/")
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_encode(digest(&SHA256, bytes).as_ref())
}

fn hmac_sha256(key: &[u8], msg: &[u8]) -> Vec<u8> {
    let signing_key = hmac::Key::new(hmac::HMAC_SHA256, key);
    hmac::sign(&signing_key, msg).as_ref().to_vec()
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

// =============================================================================
// Bedrock Converse API 请求构造
// =============================================================================

/// 将标准 [`ModelRequest`] 转换为 AWS Bedrock Converse Stream JSON 请求体。
pub(crate) fn build_converse_request_body(request: &ModelRequest) -> Value {
    let mut root = serde_json::Map::new();

    if !request.system_prompt.is_empty() {
        root.insert(
            "system".to_owned(),
            json!([{ "text": request.system_prompt }]),
        );
    }

    let messages = encode_bedrock_messages(&request.messages);
    root.insert("messages".to_owned(), Value::Array(messages));

    let mut inference = serde_json::Map::new();
    inference.insert("maxTokens".to_owned(), json!(request.max_tokens));
    if let Some(temp) = request.temperature {
        inference.insert("temperature".to_owned(), json!(temp));
    }
    root.insert("inferenceConfig".to_owned(), Value::Object(inference));

    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|spec| {
                json!({
                    "toolSpec": {
                        "name": spec.name,
                        "description": spec.description,
                        "inputSchema": { "json": spec.input_schema }
                    }
                })
            })
            .collect();
        root.insert("toolConfig".to_owned(), json!({ "tools": tools }));
    }

    Value::Object(root)
}

fn bedrock_image_format(media_type: &str) -> &'static str {
    match media_type {
        "image/jpeg" | "image/jpg" => "jpeg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    }
}

fn encode_bedrock_image_block(
    media_type: &str,
    source: &medal_protocol::MediaSource,
) -> Option<Value> {
    resolve_media_to_base64(source).map(|data| {
        json!({
            "image": {
                "format": bedrock_image_format(media_type),
                "source": { "bytes": data }
            }
        })
    })
}

fn encode_bedrock_messages(messages: &[Message]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for msg in messages {
        let role = match msg.role {
            Role::Assistant => "assistant",
            Role::System | Role::User | Role::Tool => "user",
        };
        let mut blocks = Vec::new();
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } if !text.is_empty() => {
                    blocks.push(json!({ "text": text }));
                }
                ContentBlock::Image {
                    media_type, source, ..
                } => {
                    if let Some(img) = encode_bedrock_image_block(media_type, source) {
                        blocks.push(img);
                    }
                }
                ContentBlock::Document {
                    media_type,
                    source,
                    title,
                    extracted_text,
                } => {
                    if media_type.eq_ignore_ascii_case("application/pdf")
                        && let Some(data) = resolve_media_to_base64(source)
                    {
                        blocks.push(json!({
                            "document": {
                                "format": "pdf",
                                "name": sanitize_bedrock_doc_name(title.as_deref().unwrap_or("document")),
                                "source": { "bytes": data }
                            }
                        }));
                    } else if let Some(text) = extracted_text {
                        blocks.push(json!({ "text": text }));
                    }
                }
                ContentBlock::ToolUse { id, name, input } => {
                    let wire_input = normalize_tool_use_input(input);
                    blocks.push(json!({
                        "toolUse": {
                            "toolUseId": id.as_str(),
                            "name": name,
                            "input": wire_input.as_ref()
                        }
                    }));
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                } => {
                    let mut tr_blocks = vec![json!({ "text": render_tool_output_text(content) })];
                    for item in content {
                        if let medal_protocol::ToolOutputBlock::Image {
                            media_type, source, ..
                        } = item
                            && let Some(img) = encode_bedrock_image_block(media_type, source)
                        {
                            tr_blocks.push(img);
                        }
                    }
                    blocks.push(json!({
                        "toolResult": {
                            "toolUseId": tool_use_id.as_str(),
                            "content": tr_blocks,
                            "status": if *is_error { "error" } else { "success" }
                        }
                    }));
                }
                _ => {}
            }
        }
        if blocks.is_empty() {
            continue;
        }
        if let Some(prev) = out.last_mut()
            && prev["role"].as_str() == Some(role)
            && let Some(arr) = prev["content"].as_array_mut()
        {
            arr.extend(blocks);
        } else {
            out.push(json!({ "role": role, "content": blocks }));
        }
    }
    out
}

fn sanitize_bedrock_doc_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | ' ' | '(' | ')' | '[' | ']') {
                c
            } else {
                '-'
            }
        })
        .take(64)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "document".to_owned()
    } else {
        trimmed.to_owned()
    }
}

// =============================================================================
// AWS Binary EventStream 解码器与 Bedrock Converse 事件状态机
// =============================================================================

/// 单个解码后的 AWS EventStream 帧。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EventStreamFrame {
    pub headers: BTreeMap<String, String>,
    pub payload: Vec<u8>,
}

/// 增量 AWS EventStream 二进制帧解码器（纯安全 Rust，支持任意 TCP 分片）。
#[derive(Debug, Default)]
pub(crate) struct EventStreamDecoder {
    buf: Vec<u8>,
}

impl EventStreamDecoder {
    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<Vec<EventStreamFrame>, ProviderError> {
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        while self.buf.len() >= 12 {
            let total_len =
                u32::from_be_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]) as usize;
            let headers_len =
                u32::from_be_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]) as usize;
            if !(16..=16 * 1024 * 1024).contains(&total_len) {
                return Err(ProviderError::StreamCorrupted {
                    message: format!("invalid AWS EventStream frame length: {total_len}"),
                });
            }
            let expected_prelude_crc =
                u32::from_be_bytes([self.buf[8], self.buf[9], self.buf[10], self.buf[11]]);
            let actual_prelude_crc = ieee_crc32(&self.buf[..8]);
            if actual_prelude_crc != expected_prelude_crc {
                return Err(ProviderError::StreamCorrupted {
                    message: format!(
                        "AWS EventStream prelude CRC32 mismatch (expected {expected_prelude_crc:#010x}, got {actual_prelude_crc:#010x})"
                    ),
                });
            }
            if self.buf.len() < total_len {
                break;
            }
            let frame_bytes: Vec<u8> = self.buf.drain(..total_len).collect();
            let payload_end = total_len.saturating_sub(4);
            let expected_msg_crc = u32::from_be_bytes([
                frame_bytes[payload_end],
                frame_bytes[payload_end + 1],
                frame_bytes[payload_end + 2],
                frame_bytes[payload_end + 3],
            ]);
            let actual_msg_crc = ieee_crc32(&frame_bytes[..payload_end]);
            if actual_msg_crc != expected_msg_crc {
                return Err(ProviderError::StreamCorrupted {
                    message: format!(
                        "AWS EventStream message CRC32 mismatch (expected {expected_msg_crc:#010x}, got {actual_msg_crc:#010x})"
                    ),
                });
            }
            let headers_start = 12usize;
            let headers_end = headers_start.saturating_add(headers_len);
            if headers_end > payload_end {
                return Err(ProviderError::StreamCorrupted {
                    message: "AWS EventStream headers exceed frame bounds".to_owned(),
                });
            }
            let headers = parse_eventstream_headers(&frame_bytes[headers_start..headers_end])?;
            let payload = frame_bytes[headers_end..payload_end].to_vec();
            frames.push(EventStreamFrame { headers, payload });
        }
        Ok(frames)
    }
}

/// 纯安全 Rust IEEE 802.3 CRC32 计算（用于 AWS EventStream prelude/message 帧校验）。
fn ieee_crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn parse_eventstream_headers(raw: &[u8]) -> Result<BTreeMap<String, String>, ProviderError> {
    let mut headers = BTreeMap::new();
    let mut i = 0usize;
    while i < raw.len() {
        let name_len = usize::from(raw[i]);
        i += 1;
        if i + name_len + 1 > raw.len() {
            return Err(ProviderError::StreamCorrupted {
                message: "truncated EventStream header name".to_owned(),
            });
        }
        let name = String::from_utf8_lossy(&raw[i..i + name_len]).into_owned();
        i += name_len;
        let value_type = raw[i];
        i += 1;
        match value_type {
            0 | 1 => {} // bool true/false (0 extra bytes)
            2 => i = i.saturating_add(1),
            3 => i = i.saturating_add(2),
            4 => i = i.saturating_add(4),
            5 | 8 => i = i.saturating_add(8),
            6 | 7 => {
                if i + 2 > raw.len() {
                    return Err(ProviderError::StreamCorrupted {
                        message: "truncated EventStream string/bytes header".to_owned(),
                    });
                }
                let val_len = usize::from(u16::from_be_bytes([raw[i], raw[i + 1]]));
                i += 2;
                if i + val_len > raw.len() {
                    return Err(ProviderError::StreamCorrupted {
                        message: "truncated EventStream string/bytes value".to_owned(),
                    });
                }
                if value_type == 7 {
                    let val = String::from_utf8_lossy(&raw[i..i + val_len]).into_owned();
                    headers.insert(name, val);
                }
                i += val_len;
            }
            9 => i = i.saturating_add(16),
            other => {
                return Err(ProviderError::StreamCorrupted {
                    message: format!("unknown EventStream header type {other}"),
                });
            }
        }
    }
    Ok(headers)
}

#[derive(Debug, Default)]
pub(crate) struct BedrockConverseParser {
    active_tools: BTreeMap<u64, ToolCallId>,
    done_emitted: bool,
}

impl BedrockConverseParser {
    pub(crate) fn feed_frame(
        &mut self,
        frame: &EventStreamFrame,
    ) -> Result<Vec<ModelStreamEvent>, ProviderError> {
        let msg_type = frame.headers.get(":message-type").map(String::as_str);
        if msg_type == Some("exception") {
            let text = String::from_utf8_lossy(&frame.payload);
            return Err(ProviderError::Transient {
                status: None,
                message: format!("Bedrock stream exception: {text}"),
            });
        }
        let event_type = frame.headers.get(":event-type").map_or("", String::as_str);
        if frame.payload.is_empty() {
            return Ok(Vec::new());
        }
        let val: Value = serde_json::from_slice(&frame.payload).map_err(|err| {
            ProviderError::StreamCorrupted {
                message: format!("invalid Bedrock JSON payload for '{event_type}': {err}"),
            }
        })?;

        let mut events = Vec::new();
        match event_type {
            "contentBlockStart" => {
                let idx = val["contentBlockIndex"].as_u64().unwrap_or(0);
                if let Some(tu) = val["start"].get("toolUse")
                    && let (Some(id), Some(name)) = (tu["toolUseId"].as_str(), tu["name"].as_str())
                {
                    let call_id =
                        ToolCallId::new(id).map_err(|err| ProviderError::StreamCorrupted {
                            message: err.to_string(),
                        })?;
                    self.active_tools.insert(idx, call_id.clone());
                    events.push(ModelStreamEvent::ToolCallStart {
                        id: call_id,
                        name: name.to_owned(),
                    });
                }
            }
            "contentBlockDelta" => {
                let idx = val["contentBlockIndex"].as_u64().unwrap_or(0);
                let delta = &val["delta"];
                if let Some(text) = delta["text"].as_str()
                    && !text.is_empty()
                {
                    events.push(ModelStreamEvent::TextDelta(text.to_owned()));
                }
                if let Some(reasoning) = delta.get("reasoningContent") {
                    if let Some(text) = reasoning["text"].as_str()
                        && !text.is_empty()
                    {
                        events.push(ModelStreamEvent::ThinkingDelta(text.to_owned()));
                    }
                    if let Some(sig) = reasoning["signature"].as_str()
                        && !sig.is_empty()
                    {
                        events.push(ModelStreamEvent::ThinkingSignature(sig.to_owned()));
                    }
                }
                if let Some(input_delta) = delta["toolUse"]["input"].as_str()
                    && let Some(call_id) = self.active_tools.get(&idx)
                {
                    events.push(ModelStreamEvent::ToolCallArgsDelta {
                        id: call_id.clone(),
                        delta: input_delta.to_owned(),
                    });
                }
            }
            "contentBlockStop" => {
                let idx = val["contentBlockIndex"].as_u64().unwrap_or(0);
                if let Some(call_id) = self.active_tools.remove(&idx) {
                    events.push(ModelStreamEvent::ToolCallEnd { id: call_id });
                }
            }
            "metadata" => {
                if let Some(u) = val.get("usage") {
                    let usage = TokenUsage {
                        input_tokens: u["inputTokens"].as_u64().unwrap_or(0),
                        output_tokens: u["outputTokens"].as_u64().unwrap_or(0),
                        cache_read_tokens: u["cacheReadInputTokens"].as_u64().unwrap_or(0),
                        cache_write_tokens: u["cacheWriteInputTokens"].as_u64().unwrap_or(0),
                    };
                    if !usage.is_empty() {
                        events.push(ModelStreamEvent::Usage(usage));
                    }
                }
            }
            "messageStop" => {
                let stop_reason = match val["stopReason"].as_str().unwrap_or("end_turn") {
                    "tool_use" => StopReason::ToolUse,
                    "max_tokens" => StopReason::MaxTokens,
                    "stop_sequence" => StopReason::StopSequence,
                    "guardrail_intervened" | "content_filtered" => StopReason::Refusal,
                    _ => StopReason::EndTurn,
                };
                self.done_emitted = true;
                events.push(ModelStreamEvent::Done { stop_reason });
            }
            _ => {}
        }
        Ok(events)
    }

    pub(crate) const fn is_done(&self) -> bool {
        self.done_emitted
    }
}

fn drive_bedrock_eventstream<St>(
    byte_stream: St,
    idle_timeout: Duration,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    St: Stream<Item = Result<Bytes, ProviderError>> + Send + 'static,
{
    type RawPin = Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send + 'static>>;
    let pinned: RawPin = Box::pin(byte_stream);
    let decoder = EventStreamDecoder::default();
    let parser = BedrockConverseParser::default();
    let queue: VecDeque<Result<ModelStreamEvent, ProviderError>> = VecDeque::new();

    Box::pin(stream::unfold(
        (pinned, idle_timeout, decoder, parser, queue, false),
        move |(mut bytes, timeout, mut decoder, mut parser, mut queue, mut done)| async move {
            loop {
                if let Some(item) = queue.pop_front() {
                    return Some((item, (bytes, timeout, decoder, parser, queue, done)));
                }
                if done {
                    return None;
                }
                match tokio::time::timeout(timeout, bytes.next()).await {
                    Ok(Some(Ok(chunk))) => match decoder.push(&chunk) {
                        Ok(frames) => {
                            for frame in frames {
                                match parser.feed_frame(&frame) {
                                    Ok(evts) => queue.extend(evts.into_iter().map(Ok)),
                                    Err(err) => {
                                        done = true;
                                        queue.push_back(Err(err));
                                        break;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            done = true;
                            queue.push_back(Err(err));
                        }
                    },
                    Ok(Some(Err(err))) => {
                        done = true;
                        queue.push_back(Err(err));
                    }
                    Ok(None) => {
                        done = true;
                        if !parser.is_done() {
                            queue.push_back(Err(ProviderError::StreamInterrupted {
                                message: "Bedrock EventStream ended prematurely before messageStop"
                                    .to_owned(),
                            }));
                        }
                        if queue.is_empty() {
                            return None;
                        }
                    }
                    Err(_) => {
                        done = true;
                        queue.push_back(Err(ProviderError::Transient {
                            status: None,
                            message: "Bedrock EventStream idle timeout".to_owned(),
                        }));
                    }
                }
            }
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_test_frame(event_type: &str, payload: &[u8]) -> Vec<u8> {
        let mut headers = Vec::new();
        for (k, v) in [(":message-type", "event"), (":event-type", event_type)] {
            headers.push(u8::try_from(k.len()).unwrap());
            headers.extend_from_slice(k.as_bytes());
            headers.push(7); // string
            headers.extend_from_slice(&u16::try_from(v.len()).unwrap().to_be_bytes());
            headers.extend_from_slice(v.as_bytes());
        }
        let total_len = 12 + headers.len() + payload.len() + 4;
        let mut frame = Vec::with_capacity(total_len);
        frame.extend_from_slice(&u32::try_from(total_len).unwrap().to_be_bytes());
        frame.extend_from_slice(&u32::try_from(headers.len()).unwrap().to_be_bytes());
        let prelude_crc = ieee_crc32(&frame[..8]);
        frame.extend_from_slice(&prelude_crc.to_be_bytes());
        frame.extend_from_slice(&headers);
        frame.extend_from_slice(payload);
        let msg_crc = ieee_crc32(&frame);
        frame.extend_from_slice(&msg_crc.to_be_bytes());
        frame
    }

    #[test]
    fn sigv4_produces_deterministic_authorization_and_headers() {
        let dt = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let headers = sign_sigv4_headers(
            &SigV4Params {
                method: "POST",
                host: "bedrock-runtime.us-east-1.amazonaws.com",
                canonical_uri: "/model/anthropic.claude-3-7-sonnet-20250219-v1%3A0/converse-stream",
                canonical_query: "",
                service: "bedrock",
                region: "us-east-1",
                access_key_id: "AKIAIOSFODNN7EXAMPLE",
                secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                session_token: Some("tok-123"),
                payload: br#"{"messages":[]}"#,
            },
            dt,
        );
        assert_eq!(headers["x-amz-date"], "20231114T221320Z");
        assert_eq!(headers["x-amz-security-token"], "tok-123");
        let auth = &headers["authorization"];
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20231114/us-east-1/bedrock/aws4_request"));
        assert!(
            auth.contains(
                "SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
            )
        );
        assert!(auth.contains("Signature="));
    }

    #[test]
    fn decodes_fragmented_eventstream_and_parses_converse_events() {
        let f1 = build_test_frame(
            "contentBlockDelta",
            br#"{"contentBlockIndex":0,"delta":{"text":"Hello"}}"#,
        );
        let f2 = build_test_frame(
            "metadata",
            br#"{"usage":{"inputTokens":20,"outputTokens":5,"cacheReadInputTokens":10}}"#,
        );
        let f3 = build_test_frame("messageStop", br#"{"stopReason":"end_turn"}"#);

        let mut combined = Vec::new();
        combined.extend_from_slice(&f1);
        combined.extend_from_slice(&f2);
        combined.extend_from_slice(&f3);

        let mut decoder = EventStreamDecoder::default();
        let mut parser = BedrockConverseParser::default();
        let mut out = Vec::new();
        // 按 7 字节任意切片输入验证流式重装配
        for chunk in combined.chunks(7) {
            for frame in decoder.push(chunk).unwrap() {
                out.extend(parser.feed_frame(&frame).unwrap());
            }
        }
        assert!(out.contains(&ModelStreamEvent::TextDelta("Hello".to_owned())));
        assert!(out.iter().any(|e| matches!(e, ModelStreamEvent::Usage(u) if u.input_tokens == 20 && u.cache_read_tokens == 10)));
        assert!(out.contains(&ModelStreamEvent::Done {
            stop_reason: StopReason::EndTurn
        }));

        // 篡改负载字节必须触发消息 CRC32 校验失败
        let mut corrupted = build_test_frame(
            "contentBlockDelta",
            br#"{"contentBlockIndex":0,"delta":{"text":"Hi"}}"#,
        );
        let mid = corrupted.len() - 6;
        corrupted[mid] ^= 0xFF;
        let mut bad_dec = EventStreamDecoder::default();
        assert!(matches!(
            bad_dec.push(&corrupted),
            Err(ProviderError::StreamCorrupted { .. })
        ));
    }

    #[tokio::test]
    async fn bedrock_premature_eof_before_message_stop_emits_retryable_stream_interrupted() {
        let f1 = build_test_frame(
            "contentBlockDelta",
            br#"{"contentBlockIndex":0,"delta":{"text":"partial"}}"#,
        );
        let raw = stream::iter(vec![Ok(Bytes::from(f1))]);
        let mut out = drive_bedrock_eventstream(raw, Duration::from_secs(5));
        assert_eq!(
            out.next().await.unwrap().unwrap(),
            ModelStreamEvent::TextDelta("partial".to_owned())
        );
        let err = out.next().await.unwrap().unwrap_err();
        assert!(
            matches!(err, ProviderError::StreamInterrupted { .. }),
            "expected StreamInterrupted on premature EOF, got: {err:?}"
        );
        assert!(err.is_retryable());
    }
}
