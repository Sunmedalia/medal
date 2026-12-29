//! 跨厂商共享的 HTTP 客户端构造、SSE 驱动与状态码错误分类辅助模块。

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use eventsource_stream::{Event as SseEvent, EventStreamError, Eventsource};
use futures::{Stream, StreamExt, stream};
use medal_core::{BoxStream, CoreError, ModelStreamEvent, ProviderError};
use medal_protocol::{ContentBlock, ToolOutputBlock};
use reqwest::StatusCode;
use reqwest::header::HeaderMap;

/// SSE 流式接收相邻事件之间的默认空闲超时（避免弱网或远端挂死永久阻塞）。
pub(crate) const DEFAULT_SSE_IDLE_TIMEOUT: Duration = Duration::from_secs(180);

/// 判断基础 URL 主机是否为本机回环地址（`localhost` / `127.0.0.1` / `::1`）。
pub(crate) fn is_loopback_base_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url.trim()) else {
        return false;
    };
    matches!(
        url.host_str().map(str::to_ascii_lowercase).as_deref(),
        Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
    )
}

/// 构造带连接超时与 TLS（`rustls`）的共享 [`reqwest::Client`]。
#[allow(dead_code)]
pub(crate) fn build_http_client(connect_timeout: Duration) -> Result<reqwest::Client, CoreError> {
    build_http_client_for_url(connect_timeout, "")
}

/// 同 [`build_http_client`]，对本机回环地址自动启用 `.no_proxy()` 防止被系统代理拦截。
pub(crate) fn build_http_client_for_url(
    connect_timeout: Duration,
    base_url: &str,
) -> Result<reqwest::Client, CoreError> {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(connect_timeout)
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
    let sse_stream = response.bytes_stream().eventsource();
    drive_sse_event_stream(sse_stream, state, idle_timeout, parse_fn, on_eof)
}

pub(crate) fn drive_sse_event_stream<St, S, F, E>(
    sse_stream: St,
    state: S,
    idle_timeout: Duration,
    parse_fn: F,
    on_eof: E,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    St: Stream<Item = Result<SseEvent, EventStreamError<reqwest::Error>>> + Send + 'static,
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError> + Send + 'static,
    E: FnOnce(&mut S) -> Vec<ModelStreamEvent> + Send + 'static,
{
    type SseResult = Result<SseEvent, EventStreamError<reqwest::Error>>;
    type PinnedSse = Pin<Box<dyn Stream<Item = SseResult> + Send + 'static>>;

    let pinned: PinnedSse = Box::pin(sse_stream);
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

                match tokio::time::timeout(idle_timeout, sse.next()).await {
                    Ok(Some(Ok(evt))) => match parser_cb(&mut st, &evt.event, &evt.data) {
                        Ok(events) => {
                            queue.extend(events.into_iter().map(Ok));
                        }
                        Err(err) => {
                            done = true;
                            queue.push_back(Err(err));
                        }
                    },
                    Ok(Some(Err(err))) => {
                        done = true;
                        let mapped = match err {
                            EventStreamError::Transport(req_err) => map_reqwest_error(&req_err),
                            other => ProviderError::StreamCorrupted {
                                message: other.to_string(),
                            },
                        };
                        queue.push_back(Err(mapped));
                    }
                    Ok(None) => {
                        done = true;
                        if let Some(cb) = eof_cb.take() {
                            queue.extend(cb(&mut st).into_iter().map(Ok));
                        }
                        if queue.is_empty() {
                            return None;
                        }
                    }
                    Err(_) => {
                        done = true;
                        queue.push_back(Err(ProviderError::Transient {
                            status: None,
                            message: format!(
                                "SSE stream idle timeout after {}s without data",
                                idle_timeout.as_secs()
                            ),
                        }));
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
        assert!(is_loopback_base_url("http://localhost:3425"));
        assert!(is_loopback_base_url("http://[::1]:8080/v1"));
        assert!(!is_loopback_base_url("https://api.anthropic.com"));

        let stalled = stream::pending::<Result<SseEvent, EventStreamError<reqwest::Error>>>();
        let mut out = drive_sse_event_stream(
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
                if message.contains("idle timeout")
        ));
    }
}
