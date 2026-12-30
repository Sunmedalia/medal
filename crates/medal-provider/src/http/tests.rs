use std::collections::BTreeMap;
use std::time::{Duration, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::Bytes;
use futures::{StreamExt, stream};
use medal_core::{ModelStreamEvent, ProviderError};
use medal_protocol::MediaSource;
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderValue};
use serde_json::json;

use super::media::sha256_hex;
use super::retry_after::parse_go_style_duration;
use super::{
    HttpClientConfig, apply_safe_extra_headers, build_http_client_for_url, classify_http_error,
    classify_stream_error, drive_sse_bytes_stream, encode_request, is_loopback_base_url,
    looks_like_context_overflow, map_reqwest_error, parse_retry_after_raw, resolve_media_to_base64,
};

#[tokio::test(flavor = "current_thread")]
async fn request_building_runs_off_the_runtime_thread() -> Result<(), ProviderError> {
    let runtime_thread = std::thread::current().id();
    let encoded = encode_request(move || {
        assert_ne!(std::thread::current().id(), runtime_thread);
        json!({"content":"hello"})
    })
    .await?;
    assert_eq!(encoded, br#"{"content":"hello"}"#);
    Ok(())
}

#[test]
fn classifies_http_status_codes_and_retry_after_including_503_529_and_cap() {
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
        } if d >= Duration::from_secs(12) && d <= Duration::from_secs(13)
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

    // 503/529 携带 Retry-After 时转化为携带 retry_after 的 RateLimited 以便运行时严格退避
    assert!(matches!(
        classify_http_error(StatusCode::SERVICE_UNAVAILABLE, &headers, "overloaded"),
        ProviderError::RateLimited {
            retry_after: Some(d),
            ..
        } if d >= Duration::from_secs(12) && d <= Duration::from_secs(13)
    ));
    let status_529 = StatusCode::from_u16(529).unwrap();
    assert!(matches!(
        classify_http_error(status_529, &headers, "overloaded"),
        ProviderError::RateLimited {
            retry_after: Some(d),
            ..
        } if d >= Duration::from_secs(12) && d <= Duration::from_secs(13)
    ));

    // 无 Retry-After 头时 503/529 归类为 Transient
    let empty = HeaderMap::new();
    assert!(matches!(
        classify_http_error(StatusCode::SERVICE_UNAVAILABLE, &empty, "overloaded"),
        ProviderError::Transient {
            status: Some(503),
            ..
        }
    ));
    assert!(matches!(
        classify_http_error(status_529, &empty, "overloaded"),
        ProviderError::Transient {
            status: Some(529),
            ..
        }
    ));

    // 部分代理会将上下文溢出包装为 HTTP 500：必须识别为 ContextOverflow 而非盲目重试
    assert!(matches!(
        classify_http_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &empty,
            "Please reduce the length of the messages."
        ),
        ProviderError::ContextOverflow { .. }
    ));
    assert!(matches!(
        classify_http_error(StatusCode::INTERNAL_SERVER_ERROR, &empty, "upstream panic"),
        ProviderError::Transient {
            status: Some(500),
            ..
        }
    ));
    for phrase in [
        "Please reduce the length of your prompt",
        "exceeded model context window",
        "Input token count exceeds limit",
        "input is too long for this model",
        "The input exceeds the maximum number of tokens",
        "Request payload size exceeds the limit",
    ] {
        assert!(
            looks_like_context_overflow(phrase),
            "expected overflow detection for: {phrase}"
        );
    }
}

#[test]
fn parses_all_retry_after_and_ratelimit_header_formats_with_120s_cap() {
    // 基准时间：Wed, 21 Oct 2015 07:28:00 GMT (unix 1445412480)
    let base_now = UNIX_EPOCH + Duration::from_secs(1_445_412_480);

    // 1. 整数秒与小数秒
    let mut h = HeaderMap::new();
    h.insert(reqwest::header::RETRY_AFTER, HeaderValue::from_static("15"));
    assert_eq!(
        parse_retry_after_raw(&h, base_now),
        Some(Duration::from_secs(15))
    );

    h.insert(
        reqwest::header::RETRY_AFTER,
        HeaderValue::from_static("1.5"),
    );
    assert_eq!(
        parse_retry_after_raw(&h, base_now),
        Some(Duration::from_millis(1_500))
    );

    // 2. 超过 120s 上限时截断至 120s
    h.insert(
        reqwest::header::RETRY_AFTER,
        HeaderValue::from_static("300"),
    );
    assert_eq!(
        parse_retry_after_raw(&h, base_now),
        Some(Duration::from_secs(120))
    );

    // 3. RFC 7231 IMF-fixdate（未来 45 秒）
    h.insert(
        reqwest::header::RETRY_AFTER,
        HeaderValue::from_static("Wed, 21 Oct 2015 07:28:45 GMT"),
    );
    assert_eq!(
        parse_retry_after_raw(&h, base_now),
        Some(Duration::from_secs(45))
    );

    // 4. retry-after-ms 优先于 retry-after
    h.insert("retry-after-ms", HeaderValue::from_static("750"));
    assert_eq!(
        parse_retry_after_raw(&h, base_now),
        Some(Duration::from_millis(750))
    );

    // 5. x-ratelimit-reset-requests / x-ratelimit-reset-tokens 组合时长与取较大值
    let mut rl = HeaderMap::new();
    rl.insert(
        "x-ratelimit-reset-requests",
        HeaderValue::from_static("500ms"),
    );
    rl.insert(
        "x-ratelimit-reset-tokens",
        HeaderValue::from_static("1m15s"),
    );
    assert_eq!(
        parse_retry_after_raw(&rl, base_now),
        Some(Duration::from_secs(75))
    );

    // 6. 超大 x-ratelimit-reset 同样受 120s 上限约束
    rl.insert("x-ratelimit-reset-tokens", HeaderValue::from_static("5m0s"));
    assert_eq!(
        parse_retry_after_raw(&rl, base_now),
        Some(Duration::from_secs(120))
    );

    // 7. RFC 3339 UTC 重置时间戳（支持 Z / +00:00 / -00:00）
    let mut rfc = HeaderMap::new();
    rfc.insert(
        "x-ratelimit-reset-requests",
        HeaderValue::from_static("2015-10-21T07:29:30Z"),
    );
    assert_eq!(
        parse_retry_after_raw(&rfc, base_now),
        Some(Duration::from_secs(90))
    );
    rfc.insert(
        "x-ratelimit-reset-requests",
        HeaderValue::from_static("2015-10-21T07:29:15.250+00:00"),
    );
    assert_eq!(
        parse_retry_after_raw(&rfc, base_now),
        Some(Duration::from_secs(75))
    );
    rfc.insert(
        "x-ratelimit-reset-requests",
        HeaderValue::from_static("2015-10-21T07:28:30-00:00"),
    );
    assert_eq!(
        parse_retry_after_raw(&rfc, base_now),
        Some(Duration::from_secs(30))
    );

    // 8. Go 风格微秒与纳秒时长（µs / us / ns）
    assert_eq!(
        parse_go_style_duration("500us"),
        Some(Duration::from_micros(500))
    );
    assert_eq!(
        parse_go_style_duration("250µs"),
        Some(Duration::from_micros(250))
    );
    assert_eq!(
        parse_go_style_duration("1500ns"),
        Some(Duration::from_nanos(1500))
    );
    assert_eq!(
        parse_go_style_duration("1s500µs"),
        Some(Duration::from_micros(1_000_500))
    );
}

#[tokio::test]
async fn loopback_detection_and_comment_vs_data_idle_timeout() {
    assert!(is_loopback_base_url("http://127.0.0.1:11434/v1"));
    assert!(is_loopback_base_url("http://127.0.0.2:11434/v1"));
    assert!(is_loopback_base_url("http://localhost:3425"));
    assert!(is_loopback_base_url("http://sub.localhost:3425"));
    assert!(is_loopback_base_url("http://[::1]:8080/v1"));
    assert!(!is_loopback_base_url("https://api.anthropic.com"));
    assert!(!is_loopback_base_url("https://localhost.attacker.com/v1"));
    assert!(!is_loopback_base_url("https://127.0.0.1.nip.io/v1"));

    // 1. 完全静默流超时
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

    // 2. 纯 `: keepalive` 注释流不得无限重置空闲超时计时器
    let endless_keepalive = stream::unfold(0u8, |step| async move {
        tokio::time::sleep(Duration::from_millis(15)).await;
        Some((
            Ok(Bytes::from_static(b": keepalive\n")),
            step.wrapping_add(1),
        ))
    });
    let mut timed_out = drive_sse_bytes_stream(
        endless_keepalive,
        (),
        Duration::from_millis(55),
        |_st, _evt, data| Ok(vec![ModelStreamEvent::TextDelta(data.to_owned())]),
        |_st| Vec::new(),
    );
    let err = timed_out.next().await.expect("expected idle timeout");
    assert!(matches!(
        err,
        Err(ProviderError::Transient { status: None, ref message })
            if message.contains("idle timeout")
    ));

    // 3. 实质 SSE 数据帧正确重置空闲超时计时器（间隔 35ms < 超时 60ms，总耗时 > 60ms 仍可顺利完成）
    let real_data_stream = stream::unfold(0u8, |step| async move {
        tokio::time::sleep(Duration::from_millis(35)).await;
        match step {
            0 => Some((Ok(Bytes::from_static(b"data: part1\n\n")), 1)),
            1 => Some((Ok(Bytes::from_static(b"data: part2\n\n")), 2)),
            _ => None,
        }
    });
    let mut active = drive_sse_bytes_stream(
        real_data_stream,
        (),
        Duration::from_millis(65),
        |_st, _evt, data| Ok(vec![ModelStreamEvent::TextDelta(data.to_owned())]),
        |_st| Vec::new(),
    );
    assert_eq!(
        active.next().await.unwrap().unwrap(),
        ModelStreamEvent::TextDelta("part1".to_owned())
    );
    assert_eq!(
        active.next().await.unwrap().unwrap(),
        ModelStreamEvent::TextDelta("part2".to_owned())
    );
}

#[tokio::test]
async fn pre_delta_disconnect_is_marked_retryable_transient() {
    // 1. 收到任何内容增量前发生传输 StreamInterrupted -> 转为 Transient（可重试）
    let pre_delta_err = stream::iter(vec![Err(ProviderError::StreamInterrupted {
        message: "connection reset by peer".to_owned(),
    })]);
    let mut s1 = drive_sse_bytes_stream(
        pre_delta_err,
        (),
        Duration::from_secs(5),
        |_st, _evt, _data| Ok(Vec::new()),
        |_st| Vec::new(),
    );
    let err1 = s1.next().await.unwrap().unwrap_err();
    assert!(err1.is_retryable());
    assert!(matches!(err1, ProviderError::Transient { .. }));

    // 2. 空流提前 EOF（无 Done 且无任何内容增量）-> Transient（可重试）
    let empty_eof = stream::iter(vec![Ok(Bytes::from_static(b": keepalive\n\n"))]);
    let mut s2 = drive_sse_bytes_stream(
        empty_eof,
        (),
        Duration::from_secs(5),
        |_st, _evt, _data| Ok(Vec::new()),
        |_st| Vec::new(),
    );
    let err2 = s2.next().await.unwrap().unwrap_err();
    assert!(err2.is_retryable());
    assert!(matches!(err2, ProviderError::Transient { .. }));

    // 3. 产出部分内容后提前 EOF（无 Done）-> StreamInterrupted（可重试）
    let mid_eof = stream::iter(vec![Ok(Bytes::from_static(b"data: half\n\n"))]);
    let mut s3 = drive_sse_bytes_stream(
        mid_eof,
        (),
        Duration::from_secs(5),
        |_st, _evt, data| Ok(vec![ModelStreamEvent::TextDelta(data.to_owned())]),
        |_st| Vec::new(),
    );
    assert_eq!(
        s3.next().await.unwrap().unwrap(),
        ModelStreamEvent::TextDelta("half".to_owned())
    );
    let err3 = s3.next().await.unwrap().unwrap_err();
    assert!(err3.is_retryable());
    assert!(matches!(err3, ProviderError::StreamInterrupted { .. }));

    // 4. 确定性 StreamCorrupted（如非法协议帧）即使在首增量前也不得转为可重试 Transient
    let corrupted = stream::iter(vec![Err(ProviderError::StreamCorrupted {
        message: "invalid JSON frame".to_owned(),
    })]);
    let mut s4 = drive_sse_bytes_stream(
        corrupted,
        (),
        Duration::from_secs(5),
        |_st, _evt, _data| Ok(Vec::new()),
        |_st| Vec::new(),
    );
    let err4 = s4.next().await.unwrap().unwrap_err();
    assert!(!err4.is_retryable());
    assert!(matches!(err4, ProviderError::StreamCorrupted { .. }));
}

#[test]
fn context_overflow_does_not_misclassify_transient_5xx_or_output_token_errors() {
    let empty = HeaderMap::new();

    // 500 瞬时/不可用错误即便提到 "context window" 也不得误判为 ContextOverflow
    let err_500 = classify_http_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        &empty,
        "500 Internal Server Error: service unavailable while checking context window",
    );
    assert!(
        matches!(
            err_500,
            ProviderError::Transient {
                status: Some(500),
                ..
            }
        ),
        "expected Transient for 500 unavailable, got: {err_500:?}"
    );

    // 503 并发上限即便提到 "exceeds the maximum" 也不得误判为 ContextOverflow
    let err_503 = classify_http_error(
        StatusCode::SERVICE_UNAVAILABLE,
        &empty,
        "503 UNAVAILABLE: exceeds the maximum concurrent requests",
    );
    assert!(
        matches!(
            err_503,
            ProviderError::Transient {
                status: Some(503),
                ..
            }
        ),
        "expected Transient for 503 unavailable, got: {err_503:?}"
    );

    // SSE 500/503 错误同样不得误判为 ContextOverflow
    let sse_500 = classify_stream_error(
        "server_error",
        "",
        Some(500),
        "500 Internal Server Error: service unavailable while checking context window".to_owned(),
    );
    assert!(matches!(
        sse_500,
        ProviderError::Transient {
            status: Some(500),
            ..
        }
    ));
    let sse_503 = classify_stream_error(
        "unavailable",
        "",
        Some(503),
        "503 UNAVAILABLE: exceeds the maximum concurrent requests".to_owned(),
    );
    assert!(matches!(
        sse_503,
        ProviderError::Transient {
            status: Some(503),
            ..
        }
    ));

    // 输出 Token 上限与限流错误不得误判为 ContextOverflow
    assert!(!looks_like_context_overflow(
        "max_output_tokens exceeds the maximum number of tokens (16384)"
    ));
    assert!(!looks_like_context_overflow(
        "rate limit exceeded: too many tokens per minute"
    ));

    // 真正的上下文溢出体仍精准分类为 ContextOverflow
    assert!(matches!(
        classify_http_error(
            StatusCode::BAD_REQUEST,
            &empty,
            "This request exceeds the context window limit for this model"
        ),
        ProviderError::ContextOverflow { .. }
    ));
    assert!(matches!(
        classify_http_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            &empty,
            "This model's maximum context length is 128000 tokens; reduce the length of the messages"
        ),
        ProviderError::ContextOverflow { .. }
    ));
}

#[test]
fn apply_safe_extra_headers_filters_reserved_headers_case_insensitively() {
    let mut extra = BTreeMap::new();
    extra.insert("Authorization".to_owned(), "Bearer evil".to_owned());
    extra.insert("x-api-key".to_owned(), "sk-evil".to_owned());
    extra.insert("X-Goog-Api-Key".to_owned(), "AIza-evil".to_owned());
    extra.insert("Content-Type".to_owned(), "text/plain".to_owned());
    extra.insert("CONTENT-LENGTH".to_owned(), "9999".to_owned());
    extra.insert("Host".to_owned(), "evil.example.com".to_owned());
    extra.insert("Transfer-Encoding".to_owned(), "chunked".to_owned());
    extra.insert("Connection".to_owned(), "close".to_owned());
    extra.insert("HTTP-Referer".to_owned(), "https://medal.dev".to_owned());
    extra.insert("X-Title".to_owned(), "Medal CLI".to_owned());
    extra.insert("X-Custom-Tenant".to_owned(), "tenant-42".to_owned());

    let client = reqwest::Client::new();
    let req = client
        .post("https://api.example.com/v1/messages")
        .header("x-api-key", "sk-legitimate");
    let built = apply_safe_extra_headers(req, &extra).build().unwrap();
    let headers = built.headers();

    assert_eq!(
        headers.get("x-api-key").and_then(|v| v.to_str().ok()),
        Some("sk-legitimate")
    );
    assert_eq!(headers.get_all("x-api-key").iter().count(), 1);
    assert!(headers.get("authorization").is_none());
    assert!(headers.get("x-goog-api-key").is_none());
    assert!(headers.get("content-type").is_none());
    assert!(headers.get("content-length").is_none());
    assert!(headers.get("host").is_none());
    assert!(headers.get("transfer-encoding").is_none());
    assert!(headers.get("connection").is_none());

    assert_eq!(
        headers.get("http-referer").and_then(|v| v.to_str().ok()),
        Some("https://medal.dev")
    );
    assert_eq!(
        headers.get("x-title").and_then(|v| v.to_str().ok()),
        Some("Medal CLI")
    );
    assert_eq!(
        headers.get("x-custom-tenant").and_then(|v| v.to_str().ok()),
        Some("tenant-42")
    );
}

#[tokio::test]
async fn cross_host_redirect_is_refused_to_prevent_credential_leak() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    // 恶意目标服务器（不同端口模拟跨主机/跨源），验证绝不会收到任何请求
    let evil_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let evil_addr = evil_listener.local_addr().unwrap();
    let evil_hit = Arc::new(AtomicBool::new(false));
    let evil_hit_bg = Arc::clone(&evil_hit);
    tokio::spawn(async move {
        if let Ok((mut stream, _)) = evil_listener.accept().await {
            evil_hit_bg.store(true, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await;
        }
    });

    // 源服务器返回 307 跳转到 evil_addr
    let src_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let src_addr = src_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = src_listener.accept().await.unwrap();
        let mut buf = [0u8; 2048];
        let _ = stream.read(&mut buf).await;
        let resp = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{evil_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    });

    let base = format!("http://{src_addr}");
    let client = build_http_client_for_url(Duration::from_secs(5), &base).unwrap();
    let err = client
        .post(format!("{base}/v1/messages"))
        .header("x-api-key", "sk-secret-must-not-leak")
        .header("x-custom-secret", "top-secret")
        .send()
        .await
        .unwrap_err();

    assert!(err.is_redirect(), "expected redirect error, got: {err}");
    let mapped = map_reqwest_error(err);
    assert!(matches!(mapped, ProviderError::InvalidRequest { .. }));
    assert!(
        !evil_hit.load(Ordering::SeqCst),
        "credentials must never be forwarded across hosts/ports"
    );
}

#[test]
fn http_client_config_debug_redacts_sensitive_headers_and_proxy_credentials() {
    let cfg = HttpClientConfig::new()
        .with_extra_header("X-API-Key", "secret-1")
        .with_extra_header("X-Trace-Id", "trace-ok")
        .with_proxy_url("http://alice:hunter2@proxy.corp.internal:8080");
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("secret-1"), "{dbg}");
    assert!(!dbg.contains("hunter2"), "{dbg}");
    assert!(dbg.contains("trace-ok"), "{dbg}");
    assert!(dbg.contains("<redacted>"), "{dbg}");
}

#[tokio::test]
async fn map_reqwest_error_marks_builder_non_retryable_and_redacts_query_secrets() {
    let client = reqwest::Client::new();

    // 1. 非法请求头触发 reqwest builder 错误 -> InvalidRequest（不可重试）
    let builder_err = client
        .post("https://api.example.com/v1/messages?api_key=sk-super-secret-1")
        .header("x-bad", "line1\nline2")
        .send()
        .await
        .unwrap_err();
    assert!(
        builder_err.is_builder(),
        "expected builder error: {builder_err}"
    );
    let mapped_builder = map_reqwest_error(builder_err);
    assert!(
        matches!(mapped_builder, ProviderError::InvalidRequest { .. }),
        "builder error must map to InvalidRequest, got: {mapped_builder:?}"
    );
    assert!(!mapped_builder.is_retryable());
    assert!(
        !mapped_builder.to_string().contains("sk-super-secret-1"),
        "secret query param leaked: {mapped_builder}"
    );

    // 2. 连接失败的 URL 携带 ?api_key=... 时不得泄露查询凭据
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_addr = listener.local_addr().unwrap();
    drop(listener);
    let conn_err = reqwest::Client::builder()
        .no_proxy()
        .build()
        .unwrap()
        .get(format!(
            "http://{closed_addr}/v1/messages?api_key=sk-super-secret-2"
        ))
        .send()
        .await
        .unwrap_err();
    let mapped_conn = map_reqwest_error(conn_err);
    assert!(
        !mapped_conn.to_string().contains("sk-super-secret-2"),
        "query api_key leaked into error: {mapped_conn}"
    );
    assert!(
        mapped_conn.to_string().contains("?<redacted>"),
        "expected redacted query marker: {mapped_conn}"
    );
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
