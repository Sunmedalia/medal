use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use medal_core::{
    CacheTtl, ModelProvider, ModelRequest, ModelStreamEvent, ProviderError, ReasoningEffort,
    ThinkingConfig, ThinkingDisplay, ToolRegistry,
};
use medal_protocol::{
    CapabilityKind, ConcurrencySafety, ContentBlock, Message, Role, StopReason, TokenUsage,
    ToolCallId, ToolSpec,
};
use serde_json::{Value, json};

use super::compat::{is_legacy_2023_api_version, should_attempt_legacy_2023_fallback};
use super::{
    AnthropicAuth, AnthropicConfig, AnthropicProvider, AnthropicSseParser, build_request_body,
};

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
                let body = r#"{"error":{"type":"authentication_error","message":"use x-api-key"}}"#;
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

#[test]
fn message_event_fallback_exact_output_tokens_and_stream_error_classification() {
    let mut parser = AnthropicSseParser::default();
    let frames = [
        (
            "message",
            r#"{"type":"message_start","message":{"usage":{"input_tokens":100,"output_tokens":4,"cache_read_input_tokens":20,"cache_creation_input_tokens":10}}}"#,
        ),
        (
            "message",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "message",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#,
        ),
        (
            "message",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":45}}"#,
        ),
        ("message", r#"{"type":"message_stop"}"#),
    ];

    let mut total_usage = TokenUsage::default();
    let mut text = String::new();
    let mut saw_done = false;
    for (evt, data) in frames {
        for ev in parser.feed(evt, data).unwrap() {
            match ev {
                ModelStreamEvent::Usage(u) => total_usage.accumulate(&u),
                ModelStreamEvent::TextDelta(t) => text.push_str(&t),
                ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                } => saw_done = true,
                _ => {}
            }
        }
    }
    assert_eq!(text, "hello");
    assert!(saw_done);
    // message_start(4) + message_delta(cumulative 45 -> delta 41) == 45，绝不双计为 49
    assert_eq!(total_usage.output_tokens, 45);
    assert_eq!(total_usage.input_tokens, 100);
    assert_eq!(total_usage.cache_read_tokens, 20);
    assert_eq!(total_usage.cache_write_tokens, 10);

    let mut err_parser = AnthropicSseParser::default();
    assert!(matches!(
        err_parser
            .feed(
                "message",
                r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#
            )
            .unwrap_err(),
        ProviderError::Transient {
            status: Some(529),
            ..
        }
    ));
    assert!(matches!(
        err_parser
            .feed(
                "error",
                r#"{"type":"error","error":{"type":"server_error","message":"oops"}}"#
            )
            .unwrap_err(),
        ProviderError::Transient { .. }
    ));
    assert!(matches!(
        err_parser
            .feed(
                "error",
                r#"{"type":"error","error":{"type":"rate_limit_error","message":"slow down"}}"#
            )
            .unwrap_err(),
        ProviderError::RateLimited { .. }
    ));
}

#[test]
fn enforces_budget_tokens_below_max_tokens_and_rebuilds_legacy_2023_body() {
    let legacy_cfg = AnthropicConfig::legacy_2023("sk-old");

    // budget_tokens >= max_tokens 自动钳位为 max_tokens - 1
    let clamped_req = ModelRequest {
        model: "claude-sonnet-4".to_owned(),
        system_prompt: "sys".to_owned(),
        messages: vec![Message::user_text("hi")],
        tools: Vec::new(),
        max_tokens: 2048,
        temperature: None,
        thinking: ThinkingConfig::budget(4096),
        enable_prompt_cache: true,
        cache_ttl: CacheTtl::Extended,
        cache_key: None,
    };
    let clamped_body = build_request_body(&clamped_req, &legacy_cfg);
    assert_eq!(clamped_body["thinking"]["budget_tokens"], 2047);
    // 2023-06-01 未配 extended-cache-ttl beta 头时必须剥离 ttl: "1h"
    assert!(
        clamped_body["system"][0]["cache_control"]
            .get("ttl")
            .is_none()
    );

    // 配了 extended-cache-ttl beta 头时保留 ttl: "1h"
    let beta_legacy = legacy_cfg
        .clone()
        .with_beta_header("extended-cache-ttl-2025-04-11");
    let beta_body = build_request_body(&clamped_req, &beta_legacy);
    assert_eq!(beta_body["system"][0]["cache_control"]["ttl"], "1h");

    // max_tokens <= 1024 时关闭 budget thinking，防止 Anthropic 400
    let tiny_req = ModelRequest {
        max_tokens: 1024,
        ..clamped_req.clone()
    };
    let tiny_body = build_request_body(&tiny_req, &legacy_cfg);
    assert!(tiny_body.get("thinking").is_none());

    // 2023-06-01 剥离 adaptive thinking 与 output_config.effort
    let adaptive_req = ModelRequest {
        max_tokens: 4096,
        thinking: ThinkingConfig::adaptive(ReasoningEffort::XHigh),
        ..clamped_req
    };
    let legacy_adaptive = build_request_body(&adaptive_req, &legacy_cfg);
    assert!(legacy_adaptive.get("thinking").is_none());
    assert!(legacy_adaptive.get("output_config").is_none());

    // 2026-10-21 将不支持的 XHigh 规范化为 "high"，Max 保持为 "max"
    let modern_cfg = AnthropicConfig::new("sk-modern");
    let modern_xhigh = build_request_body(&adaptive_req, &modern_cfg);
    assert_eq!(modern_xhigh["output_config"]["effort"], "high");

    let max_req = ModelRequest {
        thinking: ThinkingConfig::adaptive(ReasoningEffort::Max),
        ..adaptive_req
    };
    let modern_max = build_request_body(&max_req, &modern_cfg);
    assert_eq!(modern_max["output_config"]["effort"], "max");
}

#[tokio::test]
async fn anthropic_remembers_downgrade_rebuilds_body_and_preserves_query_params() {
    use futures::StreamExt;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hit_count = Arc::new(AtomicUsize::new(0));
    let hit_count_bg = Arc::clone(&hit_count);

    tokio::spawn(async move {
        // 总共应仅收到 3 个请求：第 1 次 2026 失败 + 第 2 次 2023 降级成功 + 第 3 次直接走 2023（不再试 2026！）
        for idx in 0..3 {
            let (mut stream, _) = listener.accept().await.unwrap();
            hit_count_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).await.unwrap();
            let raw_req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let (head, body_str) = raw_req.split_once("\r\n\r\n").unwrap_or((&raw_req, ""));
            let head_lower = head.to_ascii_lowercase();
            // 必须完整保留 ?api-version=2025-01&tenant=acme 查询参数
            assert!(
                head_lower.starts_with("post /v1/messages?api-version=2025-01&tenant=acme "),
                "query params lost: {head}"
            );
            let parsed: Value = serde_json::from_str(body_str).unwrap();

            if idx == 0 {
                assert!(head_lower.contains("anthropic-version: 2026-10-21"));
                assert_eq!(parsed["thinking"]["type"], "adaptive");
                assert_eq!(parsed["output_config"]["effort"], "high");
                assert_eq!(parsed["system"][0]["cache_control"]["ttl"], "1h");
                let err_body =
                    r#"{"error":{"type":"invalid_request_error","message":"unsupported version"}}"#;
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
                    err_body.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            } else {
                // idx 1（首次降级）和 idx 2（记忆降级后第二次调用）都必须使用 2023-06-01 + x-api-key 且剥离不兼容字段
                assert!(
                    head_lower.contains("anthropic-version: 2023-06-01"),
                    "{head}"
                );
                assert!(head_lower.contains("x-api-key: sk-downgrade"), "{head}");
                assert!(
                    parsed.get("thinking").is_none(),
                    "adaptive thinking not stripped: {parsed}"
                );
                assert!(
                    parsed.get("output_config").is_none(),
                    "output_config not stripped: {parsed}"
                );
                assert!(
                    parsed["system"][0]["cache_control"].get("ttl").is_none(),
                    "1h ttl not stripped: {parsed}"
                );
                let sse = "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\ndata: {\"type\":\"message_stop\"}";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            }
            stream.shutdown().await.unwrap();
        }
    });

    let provider = AnthropicProvider::new(
        AnthropicConfig::new("sk-downgrade")
            .with_base_url(format!("http://{addr}/v1?api-version=2025-01&tenant=acme")),
    )
    .unwrap();
    let req = ModelRequest {
        model: "claude-sonnet-5-6".to_owned(),
        system_prompt: "sys".to_owned(),
        messages: vec![Message::user_text("hi")],
        tools: Vec::new(),
        max_tokens: 4096,
        temperature: None,
        thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
        enable_prompt_cache: true,
        cache_ttl: CacheTtl::Extended,
        cache_key: None,
    };

    // 第 1 次调用触发降级（2 次 HTTP 往返），末尾无 \n\n 也应通过 EOF flush 正常收到 Done
    let mut s1 = provider.stream(req.clone()).await.unwrap();
    let mut done1 = false;
    while let Some(ev) = s1.next().await {
        if matches!(ev.unwrap(), ModelStreamEvent::Done { .. }) {
            done1 = true;
        }
    }
    assert!(done1);

    // 第 2 次调用直接走已记忆的 2023-06-01（仅 1 次 HTTP 往返）
    let mut s2 = provider.stream(req).await.unwrap();
    let mut done2 = false;
    while let Some(ev) = s2.next().await {
        if matches!(ev.unwrap(), ModelStreamEvent::Done { .. }) {
            done2 = true;
        }
    }
    assert!(done2);
    assert_eq!(hit_count.load(Ordering::SeqCst), 3);
}

#[test]
fn parses_prefixed_legacy_api_versions_and_places_cache_breakpoint_before_system_reminder() {
    // 1. 显式 YYYY-MM-DD 解析：bedrock/vertex 2023 版本必须识别为 legacy，现代版本识别为 modern
    assert!(is_legacy_2023_api_version("2023-06-01"));
    assert!(is_legacy_2023_api_version("bedrock-2023-05-31"));
    assert!(is_legacy_2023_api_version("vertex-2023-10-16"));
    assert!(is_legacy_2023_api_version("unknown-version"));
    assert!(!is_legacy_2023_api_version("2026-10-21"));
    assert!(!is_legacy_2023_api_version("bedrock-2026-10-21"));
    assert!(!is_legacy_2023_api_version("2027-01-01"));

    // 2. /plan 注入的 <system_reminder> 紧跟在 tool_result 之后合并到同一 user 消息时，
    //    cache_control 必须放在 tool_result 上而非临时 <system_reminder> 块上
    let cfg = AnthropicConfig::new("sk-ant-plan");
    let call_id = ToolCallId::new("toolu_plan_1").unwrap();
    let req_merged = ModelRequest {
        model: "claude-opus-5-6".to_owned(),
        system_prompt: "sys".to_owned(),
        messages: vec![
            Message::user_text("draft plan"),
            Message::assistant(vec![ContentBlock::ToolUse {
                id: call_id.clone(),
                name: "read_file".to_owned(),
                input: json!({"path": "lib.rs"}),
            }]),
            Message::tool_results(vec![ContentBlock::tool_result_text(
                call_id,
                "file content",
                false,
            )]),
            Message::user_text("<system_reminder>Plan mode active</system_reminder>"),
        ],
        tools: Vec::new(),
        max_tokens: 4096,
        temperature: None,
        thinking: ThinkingConfig::disabled(),
        enable_prompt_cache: true,
        cache_ttl: CacheTtl::Extended,
        cache_key: None,
    };
    let body_merged = build_request_body(&req_merged, &cfg);
    let merged_blocks = body_merged["messages"][2]["content"].as_array().unwrap();
    assert_eq!(merged_blocks.len(), 2);
    assert_eq!(merged_blocks[0]["type"], "tool_result");
    assert_eq!(merged_blocks[0]["cache_control"]["type"], "ephemeral");
    assert_eq!(merged_blocks[0]["cache_control"]["ttl"], "1h");
    assert!(
        merged_blocks[1].get("cache_control").is_none(),
        "<system_reminder> must not carry cache_control: {merged_blocks:?}"
    );

    // 3. 若最后一条 user 消息仅包含 <system_reminder>，断点回退至前一条消息的最后一个可缓存块
    let req_solo = ModelRequest {
        messages: vec![
            Message::user_text("hello"),
            Message::assistant(vec![
                ContentBlock::Thinking {
                    text: "thought".to_owned(),
                    signature: Some("sig_1".to_owned()),
                    redacted: false,
                },
                ContentBlock::Text {
                    text: "answer".to_owned(),
                },
            ]),
            Message::user_text("<system_reminder>Plan mode reminder</system_reminder>"),
        ],
        ..req_merged
    };
    let body_solo = build_request_body(&req_solo, &cfg);
    let prev_blocks = body_solo["messages"][1]["content"].as_array().unwrap();
    assert!(prev_blocks[0].get("cache_control").is_none());
    assert_eq!(prev_blocks[1]["cache_control"]["type"], "ephemeral");
    let reminder_blocks = body_solo["messages"][2]["content"].as_array().unwrap();
    assert!(reminder_blocks[0].get("cache_control").is_none());
}

#[tokio::test]
async fn anthropic_does_not_downgrade_on_context_overflow_or_invalid_tool_schema() {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    assert!(!should_attempt_legacy_2023_fallback(
        reqwest::StatusCode::BAD_REQUEST,
        r#"{"error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000"}}"#
    ));
    assert!(!should_attempt_legacy_2023_fallback(
        reqwest::StatusCode::BAD_REQUEST,
        r#"{"error":{"type":"invalid_request_error","message":"tools.0.input_schema: invalid JSON schema"}}"#
    ));
    assert!(should_attempt_legacy_2023_fallback(
        reqwest::StatusCode::BAD_REQUEST,
        r#"{"error":{"type":"invalid_request_error","message":"output_config: Extra inputs are not permitted"}}"#
    ));
    assert!(should_attempt_legacy_2023_fallback(
        reqwest::StatusCode::UNAUTHORIZED,
        r#"{"error":{"type":"authentication_error","message":"invalid x-api-key"}}"#
    ));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        hits_bg.fetch_add(1, Ordering::SeqCst);
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf).await.unwrap();
        let err_body = r#"{"error":{"type":"invalid_request_error","message":"prompt is too long: 210000 tokens > 200000"}}"#;
        let resp = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err_body}",
            err_body.len()
        );
        stream.write_all(resp.as_bytes()).await.unwrap();
        stream.shutdown().await.unwrap();
    });

    let provider = AnthropicProvider::new(
        AnthropicConfig::new("sk-no-downgrade").with_base_url(format!("http://{addr}")),
    )
    .unwrap();
    let req = ModelRequest {
        model: "claude-opus-5-6".to_owned(),
        system_prompt: String::new(),
        messages: vec![Message::user_text("too long")],
        tools: Vec::new(),
        max_tokens: 1024,
        temperature: None,
        thinking: ThinkingConfig::disabled(),
        enable_prompt_cache: false,
        cache_ttl: CacheTtl::Standard,
        cache_key: None,
    };
    let Err(err) = provider.stream(req).await else {
        panic!("expected context overflow error");
    };
    assert!(err.is_context_overflow(), "got: {err:?}");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "context overflow 400 must not trigger legacy 2023 retry"
    );
}

#[test]
fn finish_on_eof_completes_gracefully_after_message_delta_but_rejects_unclosed_block() {
    // 1. 代理在 content_block_stop + message_delta 后、message_stop 前断开：优雅补发 Done
    let mut clean = AnthropicSseParser::default();
    for (evt, data) in [
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"done"}}"#,
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":12}}"#,
        ),
    ] {
        let _ = clean.feed(evt, data).unwrap();
    }
    assert_eq!(
        clean.finish_on_eof(),
        vec![ModelStreamEvent::Done {
            stop_reason: StopReason::EndTurn
        }]
    );
    // 重复调用幂等，不重复发 Done
    assert_eq!(clean.finish_on_eof(), []);

    // 2. 内容块尚未收到 content_block_stop 即发生 EOF：绝不伪造 Done
    let mut mid_block = AnthropicSseParser::default();
    for (evt, data) in [
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"half"}}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#,
        ),
    ] {
        let _ = mid_block.feed(evt, data).unwrap();
    }
    assert_eq!(mid_block.finish_on_eof(), []);

    // 3. 所有块已闭合但未收到 message_delta（无 stop_reason）：绝不伪造 Done
    let mut no_reason = AnthropicSseParser::default();
    for (evt, data) in [
        (
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        ),
        (
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ),
    ] {
        let _ = no_reason.feed(evt, data).unwrap();
    }
    assert_eq!(no_reason.finish_on_eof(), []);

    // 4. 空字符串或纯空白 stop_reason 不得让 finish_on_eof 伪造 Done
    for blank_reason in ["", "   "] {
        let mut blank = AnthropicSseParser::default();
        let _ = blank
            .feed(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            )
            .unwrap();
        let _ = blank
            .feed(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            )
            .unwrap();
        let delta = json!({
            "type": "message_delta",
            "delta": { "stop_reason": blank_reason }
        })
        .to_string();
        let _ = blank.feed("message_delta", &delta).unwrap();
        assert_eq!(
            blank.finish_on_eof(),
            [],
            "blank stop_reason {blank_reason:?} must not allow finish_on_eof to emit Done"
        );
    }
}

#[test]
fn consecutive_assistant_messages_with_thinking_insert_synthetic_user_separator() {
    let call_id = ToolCallId::new("toolu_seq_1").unwrap();
    let req = ModelRequest {
        model: "claude-sonnet-5-6".to_owned(),
        system_prompt: String::new(),
        messages: vec![
            medal_protocol::Message::user_text("start"),
            medal_protocol::Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::Thinking {
                        text: "first thought".to_owned(),
                        signature: Some("sig_1".to_owned()),
                        redacted: false,
                    },
                    ContentBlock::Text {
                        text: "first answer".to_owned(),
                    },
                ],
            ),
            medal_protocol::Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::Thinking {
                        text: "second thought".to_owned(),
                        signature: Some("sig_2".to_owned()),
                        redacted: false,
                    },
                    ContentBlock::Text {
                        text: "second answer".to_owned(),
                    },
                    ContentBlock::ToolUse {
                        id: call_id,
                        name: "read_file".to_owned(),
                        input: json!({"path": "lib.rs"}),
                    },
                ],
            ),
        ],
        tools: Vec::new(),
        max_tokens: 1024,
        temperature: None,
        thinking: medal_core::ThinkingConfig::disabled(),
        enable_prompt_cache: false,
        cache_ttl: CacheTtl::Standard,
        cache_key: None,
    };

    let body = build_request_body(&req, &AnthropicConfig::new("sk-ant-test"));
    let msgs = body["messages"].as_array().unwrap();
    assert_eq!(
        msgs.len(),
        4,
        "expected user, assistant, synthetic user, assistant: {msgs:?}"
    );
    assert_eq!(msgs[0]["role"], "user");
    assert_eq!(msgs[1]["role"], "assistant");
    assert_eq!(msgs[1]["content"][0]["type"], "thinking");
    assert_eq!(msgs[1]["content"][0]["thinking"], "first thought");
    assert_eq!(msgs[1]["content"][1]["type"], "text");
    assert_eq!(msgs[1]["content"][1]["text"], "first answer");

    assert_eq!(msgs[2]["role"], "user");
    assert_eq!(
        msgs[2]["content"],
        json!([{"type": "text", "text": "Continue."}])
    );

    assert_eq!(msgs[3]["role"], "assistant");
    assert_eq!(msgs[3]["content"][0]["type"], "thinking");
    assert_eq!(msgs[3]["content"][0]["thinking"], "second thought");
    assert_eq!(msgs[3]["content"][1]["type"], "text");
    assert_eq!(msgs[3]["content"][1]["text"], "second answer");
    assert_eq!(msgs[3]["content"][2]["type"], "tool_use");
    assert_eq!(msgs[3]["content"][2]["name"], "read_file");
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
