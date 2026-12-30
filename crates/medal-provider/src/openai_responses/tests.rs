use async_trait::async_trait;
use medal_core::{
    CacheTtl, ModelRequest, ModelStreamEvent, ProviderError, ReasoningEffort, ThinkingConfig,
    ThinkingDisplay, ToolRegistry,
};
use medal_protocol::{
    CapabilityKind, ConcurrencySafety, ContentBlock, Message, Role, StopReason, TokenUsage,
    ToolCallId, ToolSpec,
};
use serde_json::{Value, json};

use super::{OpenAiResponsesConfig, OpenAiResponsesSseParser, build_request_body};

#[test]
fn responses_wire_builder_handles_astra_reasoning_cache_and_round_trip() {
    let mut reg = ToolRegistry::new();
    reg.register(std::sync::Arc::new(StubSpecTool)).unwrap();

    let call_id = ToolCallId::new("call_resp_1").unwrap();
    let req = ModelRequest {
        model: "gpt-6.3-astra".to_owned(),
        system_prompt: "You are medal.".to_owned(),
        messages: vec![
            Message::user_text("read Cargo.toml"),
            Message::assistant(vec![
                ContentBlock::Thinking {
                    text: "need Cargo.toml".to_owned(),
                    signature: Some("enc_blob_xyz".to_owned()),
                    redacted: true,
                },
                ContentBlock::ToolUse {
                    id: call_id.clone(),
                    name: "read_file".to_owned(),
                    input: json!({"path": "Cargo.toml"}),
                },
            ]),
            Message::tool_results(vec![ContentBlock::tool_result_text(call_id, "ok", false)]),
        ],
        tools: reg.specs(),
        max_tokens: 16_384,
        temperature: Some(0.3),
        thinking: ThinkingConfig::adaptive_with_display(
            ReasoningEffort::High,
            ThinkingDisplay::Summarized,
        ),
        enable_prompt_cache: true,
        cache_ttl: CacheTtl::Extended,
        cache_key: Some("medal-session-123".to_owned()),
    };

    let cfg = OpenAiResponsesConfig::new("sk-resp-secret").with_service_tier("fast");
    let debug_str = format!("{cfg:?}");
    assert!(!debug_str.contains("sk-resp-secret"));
    assert!(debug_str.contains("<redacted>"));

    let body = build_request_body(&req, &cfg);
    assert_eq!(body["model"], "gpt-6.3-astra");
    assert_eq!(body["instructions"], "You are medal.");
    assert_eq!(body["max_output_tokens"], 16_384);
    assert_eq!(body["store"], false);
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["reasoning"]["effort"], "high");
    assert_eq!(body["reasoning"]["summary"], "auto");
    assert_eq!(body["prompt_cache_key"], "medal-session-123");
    assert_eq!(body["prompt_cache_retention"], "24h");
    assert_eq!(body["service_tier"], "fast");
    assert!(body.get("temperature").is_none());

    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["name"], "read_file");

    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 4);
    assert_eq!(input[0]["role"], "user");
    assert_eq!(input[1]["type"], "reasoning");
    assert_eq!(input[1]["encrypted_content"], "enc_blob_xyz");
    assert_eq!(input[2]["type"], "function_call");
    assert_eq!(input[2]["call_id"], "call_resp_1");
    assert_eq!(input[3]["type"], "function_call_output");
    assert_eq!(input[3]["call_id"], "call_resp_1");
}

#[test]
fn responses_sse_parser_extracts_reasoning_tool_calls_usage_and_incomplete() {
    let mut parser = OpenAiResponsesSseParser::default();
    let frames = [
        (
            "response.reasoning_summary_text.delta",
            r#"{"delta":"analyzing deps"}"#,
        ),
        (
            "response.output_item.done",
            r#"{"output_index":0,"item":{"id":"rs_1","type":"reasoning","encrypted_content":"enc_999"}}"#,
        ),
        ("response.output_text.delta", r#"{"delta":"Reading now."}"#),
        (
            "response.output_item.added",
            r#"{"output_index":1,"item":{"id":"fc_1","type":"function_call","call_id":"call_42","name":"read_file"}}"#,
        ),
        (
            "response.function_call_arguments.delta",
            r#"{"item_id":"fc_1","output_index":1,"delta":"{\"path\":\"a.rs\"}"}"#,
        ),
        (
            "response.output_item.done",
            r#"{"output_index":1,"item":{"id":"fc_1","type":"function_call","call_id":"call_42"}}"#,
        ),
        (
            "response.completed",
            r#"{"response":{"status":"completed","usage":{"input_tokens":1000,"output_tokens":60,"input_tokens_details":{"cached_tokens":750}}}}"#,
        ),
    ];

    let mut events = Vec::new();
    for (evt, data) in frames {
        events.extend(parser.feed(evt, data).unwrap());
    }

    assert!(events.contains(&ModelStreamEvent::ThinkingDelta(
        "analyzing deps".to_owned()
    )));
    assert!(events.contains(&ModelStreamEvent::ThinkingSignature("enc_999".to_owned())));
    assert!(events.contains(&ModelStreamEvent::TextDelta("Reading now.".to_owned())));
    assert!(events.contains(&ModelStreamEvent::ToolCallStart {
        id: ToolCallId::new("call_42").unwrap(),
        name: "read_file".to_owned(),
    }));
    assert!(events.contains(&ModelStreamEvent::ToolCallArgsDelta {
        id: ToolCallId::new("call_42").unwrap(),
        delta: r#"{"path":"a.rs"}"#.to_owned(),
    }));
    assert!(events.contains(&ModelStreamEvent::ToolCallEnd {
        id: ToolCallId::new("call_42").unwrap(),
    }));
    assert!(events.contains(&ModelStreamEvent::Usage(TokenUsage {
        input_tokens: 250,
        output_tokens: 60,
        cache_read_tokens: 750,
        cache_write_tokens: 0,
    })));
    assert_eq!(
        events.last(),
        Some(&ModelStreamEvent::Done {
            stop_reason: StopReason::ToolUse
        })
    );

    let mut inc_parser = OpenAiResponsesSseParser::default();
    let inc_evts = inc_parser
        .feed(
            "response.incomplete",
            r#"{"response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
        )
        .unwrap();
    assert_eq!(
        inc_evts,
        vec![ModelStreamEvent::Done {
            stop_reason: StopReason::MaxTokens
        }]
    );

    let mut overflow_parser = OpenAiResponsesSseParser::default();
    let err = overflow_parser
        .feed(
            "response.incomplete",
            r#"{"response":{"incomplete_details":{"reason":"context_length_exceeded"}}}"#,
        )
        .unwrap_err();
    assert!(err.is_context_overflow());
}

#[test]
fn responses_incomplete_max_tokens_leaves_open_tool_calls_unclosed() {
    // MaxTokens 截断时未闭合的 function_call 不得补发 ToolCallEnd，避免执行截断后的空参数
    let mut trunc_call_parser = OpenAiResponsesSseParser::default();
    let mut trunc_evts = Vec::new();
    for (evt, data) in [
        (
            "response.output_item.added",
            r#"{"output_index":0,"item":{"id":"fc_open","type":"function_call","call_id":"call_open_trunc","name":"write_file"}}"#,
        ),
        (
            "response.function_call_arguments.delta",
            r#"{"item_id":"fc_open","output_index":0,"delta":"{\"path\":\"a.rs\",\"content\":\"cut"}"#,
        ),
        (
            "response.incomplete",
            r#"{"response":{"incomplete_details":{"reason":"max_output_tokens"}}}"#,
        ),
    ] {
        trunc_evts.extend(trunc_call_parser.feed(evt, data).unwrap());
    }
    assert!(trunc_evts.iter().any(|e| matches!(
        e,
        ModelStreamEvent::ToolCallStart { id, name }
            if id.as_str() == "call_open_trunc" && name == "write_file"
    )));
    assert!(
        !trunc_evts
            .iter()
            .any(|e| matches!(e, ModelStreamEvent::ToolCallEnd { .. })),
        "MaxTokens incomplete must not emit ToolCallEnd for open calls: {trunc_evts:?}"
    );
    assert_eq!(
        trunc_evts.last(),
        Some(&ModelStreamEvent::Done {
            stop_reason: StopReason::MaxTokens
        })
    );
}

#[test]
fn malformed_non_object_tool_use_input_is_wrapped_as_json_object() {
    // 畸形非对象 ToolUse::input 回传时应包裹为合法 JSON 对象字符串
    let cfg = OpenAiResponsesConfig::new("sk-resp-test");
    let bad_req = ModelRequest {
        model: "gpt-6.3-astra".to_owned(),
        system_prompt: String::new(),
        messages: vec![
            Message::user_text("hi"),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: ToolCallId::new("call_resp_bad").unwrap(),
                    name: "edit_file".to_owned(),
                    input: Value::String("{broken".to_owned()),
                }],
            },
        ],
        tools: Vec::new(),
        max_tokens: 128,
        temperature: None,
        thinking: ThinkingConfig::disabled(),
        enable_prompt_cache: false,
        cache_ttl: CacheTtl::Standard,
        cache_key: None,
    };
    let body = build_request_body(&bad_req, &cfg);
    let raw_args = body["input"][1]["arguments"].as_str().unwrap();
    let parsed_args: Value = serde_json::from_str(raw_args).unwrap();
    assert!(
        parsed_args.is_object(),
        "expected JSON object, got {raw_args}"
    );
    assert_eq!(parsed_args["_invalid_input"], "{broken");
}

#[test]
fn encodes_multimodal_input_images_files_and_tool_outputs() {
    let call_id = ToolCallId::new("call_resp_mm").unwrap();
    let req = ModelRequest {
        model: "gpt-6.3-astra".to_owned(),
        system_prompt: String::new(),
        messages: vec![
            Message::new(
                Role::User,
                vec![
                    ContentBlock::text("Inspect"),
                    ContentBlock::image_base64("image/png", "iVBORw0KGgo="),
                    ContentBlock::document_base64(
                        "application/pdf",
                        "JVBERi0=",
                        Some("doc.pdf".to_owned()),
                        None,
                    ),
                ],
            ),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: call_id,
                content: vec![
                    medal_protocol::ToolOutputBlock::text("chart.png"),
                    medal_protocol::ToolOutputBlock::image_base64("image/png", "AAAA", None),
                ],
                is_error: false,
            }]),
        ],
        tools: Vec::new(),
        max_tokens: 512,
        temperature: None,
        thinking: ThinkingConfig::disabled(),
        enable_prompt_cache: false,
        cache_ttl: CacheTtl::Standard,
        cache_key: None,
    };

    let body = build_request_body(&req, &OpenAiResponsesConfig::new("sk-test"));
    assert_eq!(body["input"][0]["content"][1]["type"], "input_image");
    assert_eq!(body["input"][0]["content"][2]["type"], "input_file");
    assert_eq!(body["input"][1]["type"], "function_call_output");
    assert_eq!(body["input"][1]["output"][1]["type"], "input_image");
}

#[test]
fn responses_sse_parser_handles_message_fallback_args_done_eof_and_separated_reasoning() {
    // 1. event="message" 回退 payload["type"] + function_call_arguments.done 补齐未流式下发的参数
    //    + output_item.done 不重复下发已有参数 + 两段独立 reasoning 块不串接加密签名
    let mut parser = OpenAiResponsesSseParser::default();
    let frames = [
        (
            "message",
            r#"{"type":"response.output_item.done","output_index":0,"item":{"id":"rs_1","type":"reasoning","encrypted_content":"enc_block_1"}}"#,
        ),
        (
            "message",
            r#"{"type":"response.output_item.done","output_index":1,"item":{"id":"rs_2","type":"reasoning","encrypted_content":"enc_block_2"}}"#,
        ),
        (
            "message",
            r#"{"type":"response.output_item.added","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_done_args","name":"read_file"}}"#,
        ),
        (
            "message",
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","output_index":2,"arguments":"{\"path\":\"Cargo.toml\"}"}"#,
        ),
        (
            "message",
            r#"{"type":"response.output_item.done","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_done_args","name":"read_file","arguments":"{\"path\":\"Cargo.toml\"}"}}"#,
        ),
        // 跳过 output_item.added 直接在 output_item.done 返回第二个工具调用
        (
            "message",
            r#"{"type":"response.output_item.done","output_index":3,"item":{"id":"fc_2","type":"function_call","call_id":"call_only_done","name":"glob","arguments":"{\"pattern\":\"*.rs\"}"}}"#,
        ),
    ];

    let mut events = Vec::new();
    for (evt, data) in frames {
        events.extend(parser.feed(evt, data).unwrap());
    }
    // 模拟网关省略 response.completed 直接正常 EOF：finish_on_eof 补发 Done
    events.extend(parser.finish_on_eof());

    // 两段 reasoning 块各自被 RedactedThinking 隔开，防止 StreamAccumulator 拼接损坏
    assert_eq!(
        &events[0..4],
        &[
            ModelStreamEvent::RedactedThinking,
            ModelStreamEvent::ThinkingSignature("enc_block_1".to_owned()),
            ModelStreamEvent::RedactedThinking,
            ModelStreamEvent::ThinkingSignature("enc_block_2".to_owned()),
        ]
    );

    let args_for_fc1: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            ModelStreamEvent::ToolCallArgsDelta { id, delta }
                if id.as_str() == "call_done_args" =>
            {
                Some(delta.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(args_for_fc1, vec![r#"{"path":"Cargo.toml"}"#]);

    assert!(events.contains(&ModelStreamEvent::ToolCallStart {
        id: ToolCallId::new("call_only_done").unwrap(),
        name: "glob".to_owned(),
    }));
    assert!(events.contains(&ModelStreamEvent::ToolCallArgsDelta {
        id: ToolCallId::new("call_only_done").unwrap(),
        delta: r#"{"pattern":"*.rs"}"#.to_owned(),
    }));
    assert_eq!(
        events.last(),
        Some(&ModelStreamEvent::Done {
            stop_reason: StopReason::ToolUse
        })
    );

    // 2. 流内错误分类（overloaded_error / server_error / rate_limit_error）
    let mut err_parser = OpenAiResponsesSseParser::default();
    assert!(matches!(
        err_parser
            .feed(
                "message",
                r#"{"type":"error","error":{"type":"overloaded_error","message":"overloaded"}}"#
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
                "response.failed",
                r#"{"response":{"error":{"code":"server_error","message":"internal"}}}"#
            )
            .unwrap_err(),
        ProviderError::Transient { .. }
    ));
    assert!(matches!(
        err_parser
            .feed(
                "response.failed",
                r#"{"response":{"error":{"code":"rate_limit_exceeded","message":"429"}}}"#
            )
            .unwrap_err(),
        ProviderError::RateLimited { .. }
    ));
}

#[test]
fn responses_gates_cache_retention_normalizes_effort_and_marks_tool_errors() {
    let call_err = ToolCallId::new("call_err").unwrap();
    let req = ModelRequest {
        model: "o3".to_owned(),
        system_prompt: String::new(),
        messages: vec![
            Message::user_text("run"),
            Message::tool_results(vec![ContentBlock::tool_result_text(
                call_err,
                "permission denied",
                true,
            )]),
        ],
        tools: Vec::new(),
        max_tokens: 1024,
        temperature: None,
        thinking: ThinkingConfig::adaptive(ReasoningEffort::XHigh),
        enable_prompt_cache: true,
        cache_ttl: CacheTtl::Extended,
        cache_key: None,
    };

    // 第三方网关默认不发送 prompt_cache_retention；o3 不支持 xhigh -> 规范化为 high；is_error 附带 [ERROR]
    let proxy_cfg =
        OpenAiResponsesConfig::new("sk-proxy").with_base_url("https://proxy.corp.internal/v1");
    let proxy_body = build_request_body(&req, &proxy_cfg);
    assert!(proxy_body.get("prompt_cache_retention").is_none());
    assert_eq!(proxy_body["reasoning"]["effort"], "high");
    assert_eq!(
        proxy_body["input"][1]["output"],
        "[ERROR]\npermission denied"
    );

    // 显式覆写 with_extended_cache_retention 时第三方网关也可开启
    let explicit_cfg = proxy_cfg.with_extended_cache_retention("24h");
    let explicit_body = build_request_body(&req, &explicit_cfg);
    assert_eq!(explicit_body["prompt_cache_retention"], "24h");

    // gpt-6.3-astra 支持 xhigh，但 Max 规范化为 high
    let official_cfg = OpenAiResponsesConfig::new("sk-official");
    let astra_xhigh = ModelRequest {
        model: "gpt-6.3-astra".to_owned(),
        thinking: ThinkingConfig::adaptive(ReasoningEffort::XHigh),
        ..req.clone()
    };
    assert_eq!(
        build_request_body(&astra_xhigh, &official_cfg)["reasoning"]["effort"],
        "xhigh"
    );
    let astra_max = ModelRequest {
        model: "gpt-6.3-astra".to_owned(),
        thinking: ThinkingConfig::adaptive(ReasoningEffort::Max),
        ..req
    };
    assert_eq!(
        build_request_body(&astra_max, &official_cfg)["reasoning"]["effort"],
        "high"
    );
}

#[test]
fn responses_sse_does_not_emit_fake_done_after_reasoning_or_mid_text_eof() {
    // 1. reasoning 项结束后紧跟半截输出文本并发生 EOF：绝不能伪造 Done！
    let mut p1 = OpenAiResponsesSseParser::default();
    let _ = p1
        .feed(
            "response.output_item.done",
            r#"{"output_index":0,"item":{"id":"rs_1","type":"reasoning","encrypted_content":"enc_1"}}"#,
        )
        .unwrap();
    let _ = p1
        .feed(
            "response.output_text.delta",
            r#"{"delta":"halfway answer"}"#,
        )
        .unwrap();
    assert_eq!(
        p1.finish_on_eof(),
        [],
        "mid-text EOF after reasoning must not emit fake Done"
    );

    // 2. 仅 reasoning 项完成即发生 EOF（无消息/工具项且无 [DONE]）：也不得伪造 Done
    let mut p2 = OpenAiResponsesSseParser::default();
    let _ = p2
        .feed(
            "response.output_item.done",
            r#"{"output_index":0,"item":{"id":"rs_1","type":"reasoning","encrypted_content":"enc_1"}}"#,
        )
        .unwrap();
    assert_eq!(
        p2.finish_on_eof(),
        [],
        "reasoning-only EOF must not emit fake Done"
    );

    // 3. 前一个非推理项完成后，又开启新项并中途断流：CompletableOnEof 必须被重置回 Streaming
    let mut p3 = OpenAiResponsesSseParser::default();
    let _ = p3
        .feed(
            "response.output_item.done",
            r#"{"output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"glob","arguments":"{}"}}"#,
        )
        .unwrap();
    let _ = p3
        .feed(
            "response.output_item.added",
            r#"{"output_index":1,"item":{"id":"msg_1","type":"message"}}"#,
        )
        .unwrap();
    let _ = p3
        .feed("response.output_text.delta", r#"{"delta":"trunc"}"#)
        .unwrap();
    assert_eq!(
        p3.finish_on_eof(),
        [],
        "EOF with open message item must not emit fake Done"
    );
}

#[test]
fn responses_incomplete_function_call_omits_tool_call_end_and_does_not_complete_on_eof() {
    let mut parser = OpenAiResponsesSseParser::default();
    let mut events = Vec::new();
    events.extend(
        parser
            .feed(
                "response.output_item.added",
                r#"{"output_index":0,"item":{"id":"fc_inc_1","type":"function_call","call_id":"call_inc_1","name":"write_file"}}"#,
            )
            .unwrap(),
    );
    events.extend(
        parser
            .feed(
                "response.function_call_arguments.delta",
                r#"{"item_id":"fc_inc_1","output_index":0,"delta":"{\"path\":\"a.rs\",\"content\":\"hel"}"#,
            )
            .unwrap(),
    );
    events.extend(
        parser
            .feed(
                "response.output_item.done",
                r#"{"output_index":0,"item":{"id":"fc_inc_1","type":"function_call","call_id":"call_inc_1","name":"write_file","arguments":"{\"path\":\"a.rs\",\"content\":\"hel","status":"incomplete"}}"#,
            )
            .unwrap(),
    );

    // 若在 response.incomplete 到达前发生 EOF，绝不伪造 Done { ToolUse }
    assert_eq!(
        parser.finish_on_eof(),
        [],
        "incomplete function_call item must not allow finish_on_eof to fabricate Done"
    );

    events.extend(
        parser
            .feed(
                "response.incomplete",
                r#"{"response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}"#,
            )
            .unwrap(),
    );

    assert!(
        events.iter().any(|e| matches!(
            e,
            ModelStreamEvent::ToolCallStart { id, name }
                if id.as_str() == "call_inc_1" && name == "write_file"
        )),
        "expected ToolCallStart: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, ModelStreamEvent::ToolCallEnd { .. })),
        "incomplete function_call must not emit ToolCallEnd: {events:?}"
    );
    assert_eq!(
        events.last(),
        Some(&ModelStreamEvent::Done {
            stop_reason: StopReason::MaxTokens
        })
    );
}

#[test]
fn responses_output_item_done_falls_back_to_call_id_and_cleans_stale_maps() {
    let mut parser = OpenAiResponsesSseParser::default();
    let mut events = Vec::new();
    events.extend(
        parser
            .feed(
                "response.output_item.added",
                r#"{"output_index":0,"item":{"id":"fc_item_1","type":"function_call","call_id":"call_fallback_1","name":"read_file"}}"#,
            )
            .unwrap(),
    );
    events.extend(
        parser
            .feed(
                "response.function_call_arguments.delta",
                r#"{"item_id":"fc_item_1","output_index":0,"delta":"{\"path\":\"lib.rs\"}"}"#,
            )
            .unwrap(),
    );
    // output_item.done 省略 item.id 与 output_index，仅携带 call_id
    events.extend(
        parser
            .feed(
                "response.output_item.done",
                r#"{"item":{"type":"function_call","call_id":"call_fallback_1","name":"read_file","arguments":"{\"path\":\"lib.rs\"}"}}"#,
            )
            .unwrap(),
    );
    events.extend(
        parser
            .feed(
                "response.completed",
                r#"{"response":{"status":"completed"}}"#,
            )
            .unwrap(),
    );

    let starts = events
        .iter()
        .filter(|e| matches!(e, ModelStreamEvent::ToolCallStart { .. }))
        .count();
    let deltas = events
        .iter()
        .filter(|e| matches!(e, ModelStreamEvent::ToolCallArgsDelta { .. }))
        .count();
    let ends = events
        .iter()
        .filter(|e| matches!(e, ModelStreamEvent::ToolCallEnd { .. }))
        .count();
    assert_eq!(starts, 1, "ToolCallStart must not duplicate: {events:?}");
    assert_eq!(
        deltas, 1,
        "ToolCallArgsDelta must not duplicate: {events:?}"
    );
    assert_eq!(ends, 1, "ToolCallEnd must not duplicate: {events:?}");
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
