use medal_core::ProviderError;
use reqwest::StatusCode;
use reqwest::header::HeaderMap;

use super::{parse_retry_after, redact_url_for_debug};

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
        503 | 529 => {
            if let Some(retry_after) = parse_retry_after(headers) {
                ProviderError::RateLimited {
                    retry_after: Some(retry_after),
                    message,
                }
            } else {
                ProviderError::Transient {
                    status: Some(code),
                    message,
                }
            }
        }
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
        500 => {
            if looks_like_context_overflow(body) {
                ProviderError::ContextOverflow {
                    prompt_tokens: None,
                    limit: None,
                    message,
                }
            } else {
                ProviderError::Transient {
                    status: Some(code),
                    message,
                }
            }
        }
        408 | 409 | 501..=599 => ProviderError::Transient {
            status: Some(code),
            message,
        },
        _ => ProviderError::InvalidRequest { message },
    }
}

/// 跨三大线协议统一的流内错误分类（精准识别 `overloaded_error`/`server_error`/`rate_limit_error`/上下文溢出）。
pub(crate) fn classify_stream_error(
    err_type: &str,
    err_code: &str,
    status: Option<u16>,
    message: String,
) -> ProviderError {
    let ty = err_type.to_ascii_lowercase();
    let code = err_code.to_ascii_lowercase();

    if status == Some(429)
        || ty.contains("rate_limit")
        || code.contains("rate_limit")
        || ty.contains("too_many_requests")
        || code.contains("too_many_requests")
        || ty.contains("resource_exhausted")
        || code.contains("resource_exhausted")
    {
        return ProviderError::RateLimited {
            retry_after: None,
            message,
        };
    }

    if matches!(status, Some(401 | 403))
        || ty.contains("authentication")
        || ty.contains("unauthenticated")
        || ty.contains("permission")
        || code.contains("auth")
        || code.contains("unauthenticated")
        || code.contains("invalid_api_key")
        || code.contains("permission")
    {
        return ProviderError::Authentication { message };
    }

    if ty.contains("overloaded") || code.contains("overloaded") {
        return ProviderError::Transient {
            status: status.or(Some(529)),
            message,
        };
    }

    if matches!(status, Some(408 | 409 | 501..=599))
        || ty.contains("service_unavailable")
        || code.contains("service_unavailable")
        || ty == "unavailable"
        || code == "unavailable"
        || ty == "aborted"
        || code == "aborted"
        || ty.contains("deadline_exceeded")
        || code.contains("deadline_exceeded")
        || ty.contains("timeout")
        || code.contains("timeout")
        || ty.contains("capacity")
        || code.contains("capacity")
    {
        return ProviderError::Transient {
            status: status.or(Some(500)),
            message,
        };
    }

    if ty.contains("context_length")
        || ty.contains("context_window")
        || code.contains("context_length")
        || code.contains("context_window")
        || looks_like_context_overflow(&message)
    {
        return ProviderError::ContextOverflow {
            prompt_tokens: None,
            limit: None,
            message,
        };
    }

    if status == Some(500)
        || ty.contains("server_error")
        || code.contains("server_error")
        || ty.contains("internal_error")
        || code.contains("internal_error")
        || ty == "internal"
        || code == "internal"
        || ty == "api_error"
        || code == "api_error"
    {
        return ProviderError::Transient {
            status: status.or(Some(500)),
            message,
        };
    }

    if matches!(status, Some(400 | 422))
        || ty == "invalid_request_error"
        || ty == "invalid_argument"
        || code == "invalid_argument"
        || ty == "request_too_large"
    {
        return ProviderError::InvalidRequest { message };
    }

    ProviderError::StreamCorrupted { message }
}

/// 将 `reqwest` 传输层错误映射为可重试的瞬时故障/流中断或不可重试请求错误（自动脱敏 URL 凭据与查询参数）。
pub(crate) fn map_reqwest_error(err: reqwest::Error) -> ProviderError {
    let is_invalid = err.is_redirect() || err.is_builder();
    let is_timeout_or_connect = err.is_timeout() || err.is_connect();
    let is_decode_or_body = err.is_decode() || err.is_body();
    let status = err.status().map(|s| s.as_u16());
    let safe_url = err.url().map(|u| redact_url_for_debug(u.as_str()));
    let base_msg = err.without_url().to_string();
    let message = match safe_url {
        Some(url) => format!("{base_msg} ({url})"),
        None => base_msg,
    };

    if is_invalid {
        ProviderError::InvalidRequest { message }
    } else if is_timeout_or_connect {
        ProviderError::Transient { status, message }
    } else if is_decode_or_body {
        ProviderError::StreamInterrupted { message }
    } else {
        ProviderError::Transient { status, message }
    }
}

fn looks_like_non_overflow_error(lower: &str) -> bool {
    lower.contains("unavailable")
        || lower.contains("overloaded")
        || lower.contains("bad gateway")
        || lower.contains("gateway timeout")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("concurrent requests")
        || lower.contains("output token")
        || lower.contains("output_tokens")
        || lower.contains("max_output_tokens")
        || lower.contains("completion_tokens")
        || lower.contains("max_completion_tokens")
}

pub(crate) fn looks_like_context_overflow(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    if looks_like_non_overflow_error(&lower) {
        return false;
    }
    lower.contains("context_length_exceeded")
        || lower.contains("model_context_window_exceeded")
        || lower.contains("maximum context length")
        || lower.contains("maximum input length")
        || lower.contains("prompt is too long")
        || lower.contains("input is too long")
        || lower.contains("too many tokens")
        || lower.contains("token limit exceeded")
        || lower.contains("request too large")
        || lower.contains("exceeds the maximum number of tokens")
        || lower.contains("exceeds the model's maximum context")
        || lower.contains("exceeds the context window")
        || lower.contains("exceeded model context window")
        || lower.contains("exceeded the context window")
        || lower.contains("context window exceeded")
        || lower.contains("context window limit")
        || lower.contains("reduce the length of the messages")
        || lower.contains("reduce the length of your prompt")
        || lower.contains("token count exceeds")
        || lower.contains("request payload size exceeds")
}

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
