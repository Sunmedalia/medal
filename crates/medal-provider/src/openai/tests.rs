use async_trait::async_trait;
use medal_core::{
    CacheTtl, ModelRequest, ModelStreamEvent, ProviderError, ReasoningEffort, ThinkingConfig,
    ToolRegistry,
};
use medal_protocol::{
    CapabilityKind, ConcurrencySafety, ContentBlock, Message, Role, StopReason, TokenUsage,
    ToolCallId, ToolSpec,
};
use serde_json::{Value, json};

use super::{MaxTokensField, OpenAiConfig, OpenAiSseParser, SystemRole, build_request_body};

#[test]
fn wire_builder_respects_developer_role_completion_tokens_effort_and_cache_key() {
    let mut reg = ToolRegistry::new();
    reg.register(std::sync::Arc::new(StubSpecTool)).unwrap();

    let call_a = ToolCallId::new("call_a").unwrap();
    let call_b = ToolCallId::new("call_b").unwrap();

    let req = ModelRequest {
        model: "gpt-6.2-sol".to_owned(),
        system_prompt: "You are concise.".to_owned(),
        messages: vec![
            Message::user_text("read two files"),
            Message::assistant(vec![
                ContentBlock::ToolUse {
                    id: call_a.clone(),
                    name: "read_file".to_owned(),
                    input: json!({"path": "a.rs"}),
                },
                ContentBlock::ToolUse {
                    id: call_b.clone(),
                    name: "read_file".to_owned(),
                    input: json!({"path": "b.rs"}),
                },
            ]),
            Message::tool_results(vec![
                ContentBlock::tool_result_text(call_a, "content a", false),
                ContentBlock::tool_result_text(call_b, "content b", true),
            ]),
        ],
        tools: reg.specs(),
        max_tokens: 2048,
        temperature: Some(0.1),
        thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
        enable_prompt_cache: true,
        cache_ttl: CacheTtl::Standard,
        cache_key: Some("session-xyz".to_owned()),
    };

    let cfg = OpenAiConfig::new("sk-secret")
        .with_system_role(SystemRole::Developer)
        .with_max_tokens_field(MaxTokensField::MaxCompletionTokens);
    let debug_str = format!("{cfg:?}");
    assert!(!debug_str.contains("sk-secret"));
    assert!(debug_str.contains("<redacted>"));

    let body = build_request_body(&req, &cfg);
    assert_eq!(body["max_completion_tokens"], 2048);
    assert!(body.get("max_tokens").is_none());
    assert_eq!(body["reasoning_effort"], "high");
    assert!(body.get("temperature").is_none());
    assert_eq!(body["prompt_cache_key"], "session-xyz");
    assert_eq!(body["stream_options"]["include_usage"], true);

    let msgs = body["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 5);
    assert_eq!(msgs[0]["role"], "developer");
    assert_eq!(msgs[3]["role"], "tool");
    assert_eq!(msgs[3]["tool_call_id"], "call_a");
    assert_eq!(msgs[3]["content"], "content a");
    assert_eq!(msgs[4]["role"], "tool");
    assert_eq!(msgs[4]["tool_call_id"], "call_b");
    assert_eq!(msgs[4]["content"], "[ERROR]\ncontent b");
}

#[test]
fn deepseek_v4_1_flash_preserves_reasoning_content_across_tool_calls() {
    let cfg = OpenAiConfig::deepseek("sk-ds-secret");
    let call_id = ToolCallId::new("call_ds_1").unwrap();

    let req = ModelRequest {
        model: "deepseek-flash".to_owned(),
        system_prompt: "You are a coding agent.".to_owned(),
        messages: vec![
            Message::user_text("inspect Cargo.toml"),
            Message::assistant(vec![
                ContentBlock::Thinking {
                    text: "step 1: read Cargo.toml".to_owned(),
                    signature: None,
                    redacted: false,
                },
                ContentBlock::ToolUse {
                    id: call_id.clone(),
                    name: "read_file".to_owned(),
                    input: json!({"path": "Cargo.toml"}),
                },
            ]),
            Message::tool_results(vec![ContentBlock::tool_result_text(call_id, "ok", false)]),
        ],
        tools: Vec::new(),
        max_tokens: 4096,
        temperature: Some(0.7),
        thinking: ThinkingConfig::adaptive(ReasoningEffort::Medium),
        enable_prompt_cache: true,
        cache_ttl: CacheTtl::Standard,
        cache_key: Some("session-1".to_owned()),
    };

    let body = build_request_body(&req, &cfg);
    assert_eq!(body["thinking"]["type"], "enabled");
    assert!(body.get("temperature").is_none());
    assert!(body.get("prompt_cache_key").is_none());

    let assistant_msg = &body["messages"][2];
    assert_eq!(assistant_msg["role"], "assistant");
    assert_eq!(
        assistant_msg["reasoning_content"],
        "step 1: read Cargo.toml"
    );
    assert_eq!(assistant_msg["tool_calls"][0]["id"], "call_ds_1");
}

#[test]
fn sse_parser_handles_reasoning_multi_tool_calls_cached_usage_and_done() {
    let mut parser = OpenAiSseParser::default();
    let chunks = [
        r#"{"choices":[{"index":0,"delta":{"reasoning_content":"analyzing "}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"content":"Let me run tools."}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_0","type":"function","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs\"}"}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_1","type":"function","function":{"name":"glob","arguments":"{\"pattern\":\"*.rs\"}"}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":42,"prompt_tokens_details":{"cached_tokens":750}}}"#,
        "[DONE]",
    ];

    let mut events = Vec::new();
    for chunk in chunks {
        events.extend(parser.feed(chunk).unwrap());
    }

    assert!(events.contains(&ModelStreamEvent::ThinkingDelta("analyzing ".to_owned())));
    assert!(events.contains(&ModelStreamEvent::TextDelta("Let me run tools.".to_owned())));
    assert!(events.contains(&ModelStreamEvent::ToolCallStart {
        id: ToolCallId::new("call_0").unwrap(),
        name: "read_file".to_owned(),
    }));
    assert!(events.contains(&ModelStreamEvent::ToolCallArgsDelta {
        id: ToolCallId::new("call_0").unwrap(),
        delta: "\"a.rs\"}".to_owned(),
    }));
    assert!(events.contains(&ModelStreamEvent::ToolCallEnd {
        id: ToolCallId::new("call_0").unwrap(),
    }));
    assert!(events.contains(&ModelStreamEvent::ToolCallEnd {
        id: ToolCallId::new("call_1").unwrap(),
    }));
    assert!(events.contains(&ModelStreamEvent::Usage(TokenUsage {
        input_tokens: 250,
        output_tokens: 42,
        cache_read_tokens: 750,
        cache_write_tokens: 0,
    })));
    assert_eq!(
        events.last(),
        Some(&ModelStreamEvent::Done {
            stop_reason: StopReason::ToolUse
        })
    );
}

#[test]
fn sse_parser_handles_eof_without_done_and_promotes_stop_with_tool_calls() {
    // 1. 收到明确 finish_reason 但网关漏发 [DONE]：EOF 正常补发 Done
    let mut clean_eof = OpenAiSseParser::default();
    let _ = clean_eof
        .feed(r#"{"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#)
        .unwrap();
    assert_eq!(
        clean_eof.finish_on_eof(),
        vec![ModelStreamEvent::Done {
            stop_reason: StopReason::EndTurn
        }]
    );

    // 2. 流式返回 tool_calls 但兼容网关误报 finish_reason="stop"：升级为 ToolUse
    let mut misreported = OpenAiSseParser::default();
    let _ = misreported
        .feed(r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_x","type":"function","function":{"name":"read_file","arguments":"{}"}}]}}]}"#)
        .unwrap();
    let _ = misreported
        .feed(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#)
        .unwrap();
    let done_events = misreported.finish_on_eof();
    assert_eq!(
        done_events.last(),
        Some(&ModelStreamEvent::Done {
            stop_reason: StopReason::ToolUse
        })
    );

    // 3. 中途断流（无 finish_reason 且无 [DONE]）：绝不补发 Done
    let mut truncated = OpenAiSseParser::default();
    let _ = truncated
        .feed(r#"{"choices":[{"index":0,"delta":{"content":"partial"}}]}"#)
        .unwrap();
    assert_eq!(truncated.finish_on_eof(), [] as [ModelStreamEvent; 0]);

    // 4. 空字符串 finish_reason="" 不得视为有效结束原因（防早断流伪成功）
    let mut empty_finish = OpenAiSseParser::default();
    let _ = empty_finish
        .feed(r#"{"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":""}]}"#)
        .unwrap();
    assert_eq!(empty_finish.finish_on_eof(), [] as [ModelStreamEvent; 0]);

    // 5. 畸形非对象 ToolUse::input 回传时应包裹为合法 JSON 对象字符串而非裸字符串
    let cfg = OpenAiConfig::new("sk-test");
    let bad_req = ModelRequest {
        model: "gpt-4o".to_owned(),
        system_prompt: String::new(),
        messages: vec![
            Message::user_text("hi"),
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::ToolUse {
                    id: ToolCallId::new("call_bad").unwrap(),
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
    let raw_args = body["messages"][1]["tool_calls"][0]["function"]["arguments"]
        .as_str()
        .unwrap();
    let parsed_args: Value = serde_json::from_str(raw_args).unwrap();
    assert!(
        parsed_args.is_object(),
        "expected JSON object, got {raw_args}"
    );
    assert_eq!(parsed_args["_invalid_input"], "{broken");
}

#[test]
fn encodes_multimodal_user_images_pdfs_and_tool_result_images() {
    let call_id = ToolCallId::new("call_oa_mm").unwrap();
    let req = ModelRequest {
        model: "gpt-4o".to_owned(),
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
            Message::assistant(vec![ContentBlock::ToolUse {
                id: call_id.clone(),
                name: "read_file".to_owned(),
                input: json!({"path": "img.png"}),
            }]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_use_id: call_id,
                content: vec![
                    medal_protocol::ToolOutputBlock::text("img.png"),
                    medal_protocol::ToolOutputBlock::image_base64(
                        "image/png",
                        "AAAA",
                        Some("img.png".to_owned()),
                    ),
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

    let body = build_request_body(&req, &OpenAiConfig::new("sk-test"));
    assert_eq!(body["messages"][0]["content"][1]["type"], "image_url");
    assert!(
        body["messages"][0]["content"][1]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    assert_eq!(body["messages"][0]["content"][2]["type"], "file");
    assert_eq!(body["messages"][2]["role"], "tool");
    // 工具返回的图片应通过紧随其后的 user 视觉补丁消息送达模型
    assert_eq!(body["messages"][3]["role"], "user");
    assert_eq!(body["messages"][3]["content"][1]["type"], "image_url");
}

#[test]
fn sse_parser_handles_delayed_function_name_duplicate_index_and_stream_errors() {
    // 1. function.name 在后续分片到达（分片 1 无 name 仅有 id，分片 2 补齐 name 与参数）
    let mut delayed = OpenAiSseParser::default();
    let mut ev1 = Vec::new();
    for chunk in [
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_late","type":"function","function":{"name":"","arguments":""}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
        "[DONE]",
    ] {
        ev1.extend(delayed.feed(chunk).unwrap());
    }
    assert_eq!(
        ev1,
        vec![
            ModelStreamEvent::ToolCallStart {
                id: ToolCallId::new("call_late").unwrap(),
                name: "read_file".to_owned(),
            },
            ModelStreamEvent::ToolCallArgsDelta {
                id: ToolCallId::new("call_late").unwrap(),
                delta: r#"{"path":"a.rs"}"#.to_owned(),
            },
            ModelStreamEvent::ToolCallEnd {
                id: ToolCallId::new("call_late").unwrap(),
            },
            ModelStreamEvent::Done {
                stop_reason: StopReason::ToolUse,
            },
        ]
    );

    // 1b. 参数先到、name 后到的极端分片顺序：补发带 name 的 ToolCallStart
    let mut args_first = OpenAiSseParser::default();
    let mut ev1b = Vec::new();
    for chunk in [
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_af","function":{"arguments":"{\"k\":"}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"name":"grep","arguments":"1}"}}]}}]}"#,
        "[DONE]",
    ] {
        ev1b.extend(args_first.feed(chunk).unwrap());
    }
    assert!(ev1b.contains(&ModelStreamEvent::ToolCallStart {
        id: ToolCallId::new("call_af").unwrap(),
        name: "grep".to_owned(),
    }));

    // 2. 并行工具调用重复 index: 0（或省略 index）按 id 正确分槽不互相覆盖
    let mut dup_idx = OpenAiSseParser::default();
    let mut ev2 = Vec::new();
    for chunk in [
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_p1","function":{"name":"read_file","arguments":"{\"path\":\"1.rs\"}"}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_p2","function":{"name":"read_file","arguments":"{\"path\":\"2.rs\"}"}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"id":"call_p3","function":{"name":"glob","arguments":"{\"pattern\":\"*.rs\"}"}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
        "[DONE]",
    ] {
        ev2.extend(dup_idx.feed(chunk).unwrap());
    }
    for id_str in ["call_p1", "call_p2", "call_p3"] {
        let id = ToolCallId::new(id_str).unwrap();
        assert!(
            ev2.contains(&ModelStreamEvent::ToolCallEnd { id }),
            "missing ToolCallEnd for {id_str}: {ev2:?}"
        );
    }

    // 3. 流内错误精确分类（server_error / overloaded_error / rate_limit_error / context_length）
    let mut err_parser = OpenAiSseParser::default();
    assert!(matches!(
        err_parser
            .feed(r#"{"error":{"type":"server_error","message":"backend boom"}}"#)
            .unwrap_err(),
        ProviderError::Transient { .. }
    ));
    assert!(matches!(
        err_parser
            .feed(r#"{"error":{"type":"overloaded_error","message":"at capacity"}}"#)
            .unwrap_err(),
        ProviderError::Transient {
            status: Some(529),
            ..
        }
    ));
    assert!(matches!(
        err_parser
            .feed(r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#)
            .unwrap_err(),
        ProviderError::RateLimited { .. }
    ));
    assert!(matches!(
        err_parser
            .feed(r#"{"error":{"code":"context_length_exceeded","message":"too long"}}"#)
            .unwrap_err(),
        ProviderError::ContextOverflow { .. }
    ));
}

#[test]
fn normalizes_xhigh_and_max_effort_to_high_for_openai_chat() {
    let cfg = OpenAiConfig::new("sk-test");
    for effort in [ReasoningEffort::XHigh, ReasoningEffort::Max] {
        let req = ModelRequest {
            model: "o3-mini".to_owned(),
            system_prompt: String::new(),
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            max_tokens: 1024,
            temperature: None,
            thinking: ThinkingConfig::adaptive(effort),
            enable_prompt_cache: false,
            cache_ttl: CacheTtl::Standard,
            cache_key: None,
        };
        let body = build_request_body(&req, &cfg);
        assert_eq!(body["reasoning_effort"], "high");
    }
}

#[test]
fn max_tokens_leaves_tool_calls_unclosed_and_synthetic_ids_are_unique_across_parsers() {
    // 1. finish_reason == "length" 时不得补发 ToolCallEnd，防止上层把截断参数当作空对象执行
    let mut trunc = OpenAiSseParser::new();
    let mut evts = Vec::new();
    for chunk in [
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_trunc","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"a.rs\",\"content\":\"part"}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}"#,
        "[DONE]",
    ] {
        evts.extend(trunc.feed(chunk).unwrap());
    }
    assert!(evts.iter().any(|e| matches!(
        e,
        ModelStreamEvent::ToolCallStart { id, name }
            if id.as_str() == "call_trunc" && name == "write_file"
    )));
    assert!(
        !evts
            .iter()
            .any(|e| matches!(e, ModelStreamEvent::ToolCallEnd { .. })),
        "MaxTokens must not emit ToolCallEnd for truncated calls: {evts:?}"
    );
    assert_eq!(
        evts.last(),
        Some(&ModelStreamEvent::Done {
            stop_reason: StopReason::MaxTokens
        })
    );

    // 1b. 并行两路工具调用中，call 0 参数为完整 JSON 对象而 call 1 截断时：
    //     仅 call 0 发射 ToolCallEnd，call 1 保持未闭合由上层丢弃。
    let mut parallel_trunc = OpenAiSseParser::new();
    let mut p_evts = Vec::new();
    for chunk in [
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_ok","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_cut","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"b"}}]}}]}"#,
        r#"{"choices":[{"index":0,"delta":{},"finish_reason":"length"}]}"#,
        "[DONE]",
    ] {
        p_evts.extend(parallel_trunc.feed(chunk).unwrap());
    }
    assert!(
        p_evts
            .iter()
            .any(|e| matches!(e, ModelStreamEvent::ToolCallEnd { id } if id.as_str() == "call_ok")),
        "complete parallel call must emit ToolCallEnd on MaxTokens: {p_evts:?}"
    );
    assert!(
        !p_evts.iter().any(
            |e| matches!(e, ModelStreamEvent::ToolCallEnd { id } if id.as_str() == "call_cut")
        ),
        "truncated parallel call must not emit ToolCallEnd on MaxTokens: {p_evts:?}"
    );
    assert_eq!(
        p_evts.last(),
        Some(&ModelStreamEvent::Done {
            stop_reason: StopReason::MaxTokens
        })
    );

    // 2. 两个独立 parser 在网关省略 tool_call id 时必须生成互不冲突的唯一合成 ID
    let mut p1 = OpenAiSseParser::new();
    let mut p2 = OpenAiSseParser::new();
    let chunk_no_id = r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"type":"function","function":{"name":"read_file","arguments":"{}"}}]}}]}"#;
    let ev1 = p1.feed(chunk_no_id).unwrap();
    let ev2 = p2.feed(chunk_no_id).unwrap();
    let id1 = ev1
        .iter()
        .find_map(|e| match e {
            ModelStreamEvent::ToolCallStart { id, .. } => Some(id.as_str().to_owned()),
            _ => None,
        })
        .unwrap();
    let id2 = ev2
        .iter()
        .find_map(|e| match e {
            ModelStreamEvent::ToolCallStart { id, .. } => Some(id.as_str().to_owned()),
            _ => None,
        })
        .unwrap();
    assert!(id1.starts_with("call_") && id1.ends_with("_0"), "{id1}");
    assert!(id2.starts_with("call_") && id2.ends_with("_0"), "{id2}");
    assert_ne!(
        id1, id2,
        "synthetic IDs across parser instances must not collide"
    );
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
