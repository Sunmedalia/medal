use std::time::Duration;

use bytes::Bytes;
use futures::{StreamExt, stream};
use medal_core::{ModelStreamEvent, ProviderError};
use medal_protocol::StopReason;
use time::OffsetDateTime;

use super::stream::{
    BedrockConverseParser, EventStreamDecoder, drive_bedrock_eventstream, ieee_crc32,
};
use super::{SigV4Params, sign_sigv4_headers};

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
    assert!(auth.starts_with(
        "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20231114/us-east-1/bedrock/aws4_request"
    ));
    assert!(
        auth.contains("SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token")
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
    let mut batched = EventStreamDecoder::default();
    assert_eq!(
        batched.push(&combined[..combined.len() - 1]).unwrap().len(),
        2
    );
    assert_eq!(
        batched.push(&combined[combined.len() - 1..]).unwrap().len(),
        1
    );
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
