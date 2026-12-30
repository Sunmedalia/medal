//! 跨厂商共享的 HTTP 客户端构造、SSE 驱动与状态码错误分类辅助模块。

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::net::IpAddr;
use std::pin::Pin;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use eventsource_stream::{Event as SseEvent, EventStreamError, Eventsource};
use futures::{Stream, StreamExt, stream};
use medal_core::{BoxStream, CoreError, ModelStreamEvent, ProviderError};
use medal_protocol::{ContentBlock, MediaSource, ToolOutputBlock};
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use ring::digest::{SHA256, digest};
use serde_json::{Value, json};

/// 允许从本地外置 `BlobRef` 加载的最大媒体字节数（20 MiB）。
const MAX_MEDIA_BLOB_BYTES: u64 = 20 * 1024 * 1024;

/// SSE 流式接收相邻字节块之间的默认空闲超时（同时作为 HTTP 读超时，避免弱网或远端挂死）。
pub(crate) const DEFAULT_SSE_IDLE_TIMEOUT: Duration = Duration::from_secs(180);

/// 判断已解析 URL 是否指向本机回环地址（`localhost`、`*.localhost`、`127.0.0.0/8`、`::1`）。
pub(crate) fn is_loopback_url(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    let stripped = lower
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(lower.as_str());
    stripped.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// 判断基础 URL 主机是否为本机回环地址（防 `https://localhost.attacker.com` 等子串欺骗）。
pub fn is_loopback_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    is_loopback_url(&url)
}

/// 判断基础 URL 主机是否属于 DeepSeek 官方域名（防 `evil-deepseek.com.attacker.test` 子串欺骗）。
pub(crate) fn is_deepseek_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    url.host_str().is_some_and(|host| {
        let lower = host.to_ascii_lowercase();
        lower == "deepseek.com" || lower.ends_with(".deepseek.com")
    })
}

/// 规范化历史回放中的 `ToolUse::input`：对非 JSON Object 值统一包装为
/// `{ "_invalid_input": ... }`，防止三大线协议因历史坏 JSON 永久返回 HTTP 400。
pub(crate) fn normalize_tool_use_input(input: &Value) -> Cow<'_, Value> {
    if input.is_object() {
        Cow::Borrowed(input)
    } else {
        Cow::Owned(json!({ "_invalid_input": input }))
    }
}

/// 构造带连接超时与 TLS（`rustls`）的共享 [`reqwest::Client`]。
#[allow(dead_code)]
pub(crate) fn build_http_client(connect_timeout: Duration) -> Result<reqwest::Client, CoreError> {
    build_http_client_for_url(connect_timeout, "")
}

/// 同 [`build_http_client`]，额外配置读超时（覆盖响应头/错误正文/流块空闲等待）
/// 并对本机回环地址自动启用 `.no_proxy()` 防止被系统代理拦截。
pub(crate) fn build_http_client_for_url(
    connect_timeout: Duration,
    base_url: &str,
) -> Result<reqwest::Client, CoreError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(connect_timeout)
        .read_timeout(DEFAULT_SSE_IDLE_TIMEOUT)
        .user_agent(concat!("medal/", env!("CARGO_PKG_VERSION")));
    if is_loopback_base_url(base_url) {
        builder = builder.no_proxy();
    }
    builder.build().map_err(|err| CoreError::Config {
        message: format!("failed to build HTTP client: {err}"),
    })
}

/// 解析 HTTP `Retry-After` 响应头（当前支持整数秒格式）。
pub(crate) fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let secs: u64 = raw.trim().parse().ok()?;
    Some(Duration::from_secs(secs))
}

/// 将上游 HTTP 错误状态码与错误正文精确分类为具备恢复语义的 [`ProviderError`]。
pub(crate) fn classify_http_error(
    status: StatusCode,
    headers: &HeaderMap,
    body: &str,
) -> ProviderError {
    let message = truncate_body(body, 600);
    let code = status.as_u16();

    match code {
        401 | 403 => ProviderError::Authentication { message },
        429 => ProviderError::RateLimited {
            retry_after: parse_retry_after(headers),
            message,
        },
        400 | 413 | 422 => {
            if looks_like_context_overflow(body) {
                ProviderError::ContextOverflow {
                    prompt_tokens: None,
                    limit: None,
                    message,
                }
            } else {
                ProviderError::InvalidRequest { message }
            }
        }
        408 | 409 | 500..=599 => ProviderError::Transient {
            status: Some(code),
            message,
        },
        _ => ProviderError::InvalidRequest { message },
    }
}

/// 将 `reqwest` 传输层错误映射为可重试或流损坏错误。
pub(crate) fn map_reqwest_error(err: &reqwest::Error) -> ProviderError {
    if err.is_timeout() || err.is_connect() {
        ProviderError::Transient {
            status: err.status().map(|s| s.as_u16()),
            message: err.to_string(),
        }
    } else if err.is_decode() || err.is_body() {
        ProviderError::StreamCorrupted {
            message: err.to_string(),
        }
    } else {
        ProviderError::Transient {
            status: err.status().map(|s| s.as_u16()),
            message: err.to_string(),
        }
    }
}

pub(crate) fn looks_like_context_overflow(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("context_length_exceeded")
        || lower.contains("model_context_window_exceeded")
        || lower.contains("maximum context length")
        || lower.contains("prompt is too long")
        || lower.contains("too many tokens")
        || lower.contains("input is too long")
        || lower.contains("exceeds the maximum")
}

/// 将 [`MediaSource`] 解析为标准 Base64 编码字符串（支持内联 Base64 与经 SHA-256 完整性校验的本地 `BlobRef`）。
///
/// # 安全防线
/// 读取 `BlobRef.path` 前强制校验：
/// 1. `blob_id` 必须是 64 位小写十六进制 SHA-256 摘要；
/// 2. 目标文件名必须以 `blob_id` 开头、为常规文件且大小不超过 20 MiB；
/// 3. 读取后重新计算 SHA-256 并与 `blob_id` 精确比对，彻底杜绝篡改 JSONL 路径窃取宿主任意文件。
pub(crate) fn resolve_media_to_base64(source: &MediaSource) -> Option<String> {
    match source {
        MediaSource::Base64 { data } => Some(data.clone()),
        MediaSource::BlobRef {
            blob_id,
            path: Some(path),
            ..
        } => {
            if blob_id.len() != 64
                || !blob_id
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            {
                return None;
            }
            let p = std::path::Path::new(path);
            let file_name = p.file_name().and_then(|n| n.to_str())?;
            if !file_name.starts_with(blob_id.as_str()) {
                return None;
            }
            let meta = std::fs::metadata(p).ok()?;
            if !meta.is_file() || meta.len() > MAX_MEDIA_BLOB_BYTES {
                return None;
            }
            let bytes = std::fs::read(p).ok()?;
            let actual = sha256_hex(&bytes);
            if actual != *blob_id {
                return None;
            }
            Some(BASE64.encode(bytes))
        }
        _ => None,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let d = digest(&SHA256, bytes);
    let mut out = String::with_capacity(d.as_ref().len() * 2);
    for b in d.as_ref() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 将 [`MediaSource`] 解析为 `data:<media_type>;base64,<data>` 或远端 URL（适用于 OpenAI 视觉接口）。
pub(crate) fn resolve_media_to_data_url(media_type: &str, source: &MediaSource) -> Option<String> {
    match source {
        MediaSource::Url { url } => Some(url.clone()),
        other => {
            resolve_media_to_base64(other).map(|b64| format!("data:{media_type};base64,{b64}"))
        }
    }
}

/// 将 `ToolOutputBlock` 列表拼接为发往厂商的纯文本表示。
pub(crate) fn render_tool_output_text(blocks: &[ToolOutputBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        match block {
            ToolOutputBlock::Text { text } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(text);
            }
            ToolOutputBlock::Image {
                media_type,
                source,
                alt_text,
            } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                let kb = source.approx_byte_len().div_ceil(1024);
                if let Some(alt) = alt_text {
                    let _ = write!(out, "[image attached: {alt} ({media_type}, ~{kb} KiB)]");
                } else {
                    let _ = write!(out, "[image attached: {media_type}, ~{kb} KiB]");
                }
            }
            ToolOutputBlock::Resource {
                uri,
                media_type,
                title,
                text,
                ..
            } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                let label = title.as_deref().unwrap_or(uri.as_str());
                let _ = write!(out, "[resource: {label} ({media_type})]");
                if let Some(body) = text
                    && !body.trim().is_empty()
                {
                    out.push('\n');
                    out.push_str(body);
                }
            }
            ToolOutputBlock::TruncatedNotice {
                original_bytes,
                kept_bytes,
                spill_path,
            } => {
                if !out.is_empty() {
                    out.push('\n');
                }
                if let Some(path) = spill_path {
                    let _ = write!(
                        out,
                        "[output truncated: kept {kept_bytes} of {original_bytes} bytes; full output saved at {path} — use read_file or grep on this path to inspect omitted sections]"
                    );
                } else {
                    let _ = write!(
                        out,
                        "[output truncated: kept {kept_bytes} of {original_bytes} bytes]"
                    );
                }
            }
            _ => {}
        }
    }
    out
}

/// 拼接消息内所有文本块（供纯文本字段使用）。
pub(crate) fn join_text_blocks(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        if let ContentBlock::Text { text } = block {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

/// 拼接消息内所有未脱敏的推理思考文本块（用于 DeepSeek 等兼容端点的 `reasoning_content` 历史回传）。
pub(crate) fn join_thinking_blocks(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        if let ContentBlock::Thinking {
            text,
            redacted: false,
            ..
        } = block
            && !text.is_empty()
        {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(text);
        }
    }
    out
}

/// 驱动任意 SSE 字节流，按事件调用 `parse_fn` 产出一一对应的 [`ModelStreamEvent`] 流。
///
/// 设计意图：基于 `futures::stream::unfold` 实现零后台任务包装，调用方 `Drop` 返回流时
/// 底层 TCP/HTTP 连接会立刻中止释放；默认启用 [`DEFAULT_SSE_IDLE_TIMEOUT`] 防止远端静默假死。
pub(crate) fn drive_sse_stream<S, F>(
    response: reqwest::Response,
    state: S,
    parse_fn: F,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError> + Send + 'static,
{
    drive_sse_stream_with_options(response, state, DEFAULT_SSE_IDLE_TIMEOUT, parse_fn, |_st| {
        Vec::new()
    })
}

/// 同 [`drive_sse_stream`]，支持自定义空闲超时与正常 EOF 收尾回调（如兼容网关省略 `[DONE]`）。
///
/// 设计意图：空闲超时加在原始字节流（`.eventsource()` 之前），因此 OpenRouter / `LiteLLM` / 代理发送的
/// SSE 注释保活帧（`: ping\n\n`、`: OPENROUTER PROCESSING\n\n`）同样会重置计时器，不会误杀活跃流。
pub(crate) fn drive_sse_stream_with_options<S, F, E>(
    response: reqwest::Response,
    state: S,
    idle_timeout: Duration,
    parse_fn: F,
    on_eof: E,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError> + Send + 'static,
    E: FnOnce(&mut S) -> Vec<ModelStreamEvent> + Send + 'static,
{
    let raw_bytes = response
        .bytes_stream()
        .map(|res| res.map_err(|err| map_reqwest_error(&err)));
    drive_sse_bytes_stream(raw_bytes, state, idle_timeout, parse_fn, on_eof)
}

fn format_timeout_duration(dur: Duration) -> String {
    if dur.as_secs() > 0 {
        format!("{}s", dur.as_secs())
    } else {
        format!("{}ms", dur.as_millis().max(1))
    }
}

pub(crate) fn drive_sse_bytes_stream<St, S, F, E>(
    byte_stream: St,
    state: S,
    idle_timeout: Duration,
    parse_fn: F,
    on_eof: E,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    St: Stream<Item = Result<Bytes, ProviderError>> + Send + 'static,
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError> + Send + 'static,
    E: FnOnce(&mut S) -> Vec<ModelStreamEvent> + Send + 'static,
{
    type RawPin = Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send + 'static>>;
    type SseResult = Result<SseEvent, EventStreamError<ProviderError>>;
    type PinnedSse = Pin<Box<dyn Stream<Item = SseResult> + Send + 'static>>;

    let pinned_bytes: RawPin = Box::pin(byte_stream);
    let timed_bytes = stream::unfold(
        (pinned_bytes, idle_timeout, false),
        move |(mut bytes, timeout, done)| async move {
            if done {
                return None;
            }
            match tokio::time::timeout(timeout, bytes.next()).await {
                Ok(Some(item)) => Some((item, (bytes, timeout, false))),
                Ok(None) => None,
                Err(_) => Some((
                    Err(ProviderError::Transient {
                        status: None,
                        message: format!(
                            "SSE stream idle timeout after {} without data",
                            format_timeout_duration(timeout)
                        ),
                    }),
                    (bytes, timeout, true),
                )),
            }
        },
    );

    let pinned: PinnedSse = Box::pin(timed_bytes.eventsource());
    let pending: VecDeque<Result<ModelStreamEvent, ProviderError>> = VecDeque::new();

    Box::pin(stream::unfold(
        (pinned, state, parse_fn, Some(on_eof), pending, false),
        move |(mut sse, mut st, mut parser_cb, mut eof_cb, mut queue, mut done)| async move {
            loop {
                if let Some(item) = queue.pop_front() {
                    return Some((item, (sse, st, parser_cb, eof_cb, queue, done)));
                }
                if done {
                    return None;
                }

                match sse.next().await {
                    Some(Ok(evt)) => match parser_cb(&mut st, &evt.event, &evt.data) {
                        Ok(events) => {
                            queue.extend(events.into_iter().map(Ok));
                        }
                        Err(err) => {
                            done = true;
                            queue.push_back(Err(err));
                        }
                    },
                    Some(Err(err)) => {
                        done = true;
                        let mapped = match err {
                            EventStreamError::Transport(prov_err) => prov_err,
                            other => ProviderError::StreamCorrupted {
                                message: other.to_string(),
                            },
                        };
                        queue.push_back(Err(mapped));
                    }
                    None => {
                        done = true;
                        if let Some(cb) = eof_cb.take() {
                            queue.extend(cb(&mut st).into_iter().map(Ok));
                        }
                        if queue.is_empty() {
                            return None;
                        }
                    }
                }
            }
        },
    ))
}

#[allow(dead_code)]
fn _assert_bytes_linked(_: Bytes) {}

fn truncate_body(body: &str, max_chars: usize) -> String {
    let trimmed = body.trim();
    let mut chars = trimmed.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    #[test]
    fn classifies_http_status_codes_and_retry_after() {
        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::RETRY_AFTER, HeaderValue::from_static("12"));

        assert!(matches!(
            classify_http_error(StatusCode::UNAUTHORIZED, &headers, "bad key"),
            ProviderError::Authentication { .. }
        ));
        assert!(matches!(
            classify_http_error(StatusCode::TOO_MANY_REQUESTS, &headers, "rate limit"),
            ProviderError::RateLimited {
                retry_after: Some(d),
                ..
            } if d == Duration::from_secs(12)
        ));
        assert!(matches!(
            classify_http_error(
                StatusCode::BAD_REQUEST,
                &headers,
                r#"{"error":{"message":"prompt is too long: 210000 tokens > 200000"}}"#
            ),
            ProviderError::ContextOverflow { .. }
        ));
        assert!(matches!(
            classify_http_error(StatusCode::BAD_REQUEST, &headers, "unknown parameter foo"),
            ProviderError::InvalidRequest { .. }
        ));
        assert!(matches!(
            classify_http_error(StatusCode::SERVICE_UNAVAILABLE, &headers, "overloaded"),
            ProviderError::Transient {
                status: Some(503),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn loopback_detection_and_sse_idle_timeout_emit_transient_error() {
        assert!(is_loopback_base_url("http://127.0.0.1:11434/v1"));
        assert!(is_loopback_base_url("http://127.0.0.2:11434/v1"));
        assert!(is_loopback_base_url("http://localhost:3425"));
        assert!(is_loopback_base_url("http://sub.localhost:3425"));
        assert!(is_loopback_base_url("http://[::1]:8080/v1"));
        assert!(!is_loopback_base_url("https://api.anthropic.com"));
        assert!(!is_loopback_base_url("https://localhost.attacker.com/v1"));
        assert!(!is_loopback_base_url("https://127.0.0.1.nip.io/v1"));

        let stalled = stream::pending::<Result<Bytes, ProviderError>>();
        let mut out = drive_sse_bytes_stream(
            stalled,
            (),
            Duration::from_millis(25),
            |_st, _evt, _data| Ok(Vec::new()),
            |_st| Vec::new(),
        );
        let first = out.next().await.expect("timeout event");
        assert!(matches!(
            first,
            Err(ProviderError::Transient { status: None, message })
                if message.contains("idle timeout") && message.contains("25ms")
        ));

        // SSE 注释保活帧（`: ping\n\n`）必须重置底层字节流的空闲超时计时器
        let keepalive_stream = stream::unfold(0u8, |step| async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            match step {
                0..=2 => Some((Ok(Bytes::from_static(b": ping\n\n")), step + 1)),
                3 => Some((Ok(Bytes::from_static(b"data: ok\n\n")), step + 1)),
                _ => None,
            }
        });
        let mut kept_alive = drive_sse_bytes_stream(
            keepalive_stream,
            (),
            Duration::from_millis(45),
            |_st, _evt, data| Ok(vec![ModelStreamEvent::TextDelta(data.to_owned())]),
            |_st| Vec::new(),
        );
        let event = kept_alive.next().await.expect("kept-alive data event");
        assert!(matches!(
            event,
            Ok(ModelStreamEvent::TextDelta(ref delta)) if delta == "ok"
        ));
    }

    #[test]
    fn resolve_media_to_base64_verifies_blob_digest_and_blocks_arbitrary_paths() {
        let dir = std::env::temp_dir().join(format!(
            "medal-provider-blob-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let payload = b"\x89PNG\r\n\x1a\nvalid-media";
        let digest_hex = sha256_hex(payload);
        let blob_path = dir.join(format!("{digest_hex}.png"));
        std::fs::write(&blob_path, payload).unwrap();

        let valid = MediaSource::BlobRef {
            blob_id: digest_hex.clone(),
            byte_len: payload.len(),
            path: Some(blob_path.display().to_string()),
        };
        assert_eq!(
            resolve_media_to_base64(&valid),
            Some(BASE64.encode(payload))
        );

        // 篡改内容后摘要不匹配，必须拒绝
        std::fs::write(&blob_path, b"tampered-content").unwrap();
        assert_eq!(resolve_media_to_base64(&valid), None);

        // 指向非内容寻址的任意宿主机文件（如 secret.txt）必须拒绝
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, payload).unwrap();
        let forged = MediaSource::BlobRef {
            blob_id: digest_hex,
            byte_len: payload.len(),
            path: Some(secret.display().to_string()),
        };
        assert_eq!(resolve_media_to_base64(&forged), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
