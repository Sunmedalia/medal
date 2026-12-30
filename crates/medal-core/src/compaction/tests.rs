use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::stream;
use medal_protocol::{
    ContentBlock, EntryPayload, Message, SessionEntry, SessionId, StopReason, TokenUsage,
    ToolCallId, ToolOutputBlock, TurnId,
};
use tokio_util::sync::CancellationToken;

use super::transcript::{fit_transcript_line, format_entries_for_model};
use super::{DeterministicCompactor, ModelCompactor};
use crate::context::{HeuristicTokenEstimator, TokenEstimator};
use crate::error::ProviderError;
use crate::ports::{
    CacheTtl, CompactionCachePrefix, CompactionRequest, CompactionStrategy, ModelProvider,
    ModelRequest, ModelStreamEvent, ProviderCapabilities, ThinkingConfig,
};

type StreamItems = Vec<Result<ModelStreamEvent, ProviderError>>;

struct StubCompactionProvider {
    caps: ProviderCapabilities,
    responses: Mutex<VecDeque<Result<StreamItems, ProviderError>>>,
    captured_requests: Mutex<Vec<ModelRequest>>,
}

#[async_trait]
impl ModelProvider for StubCompactionProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        self.caps.clone()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<
        crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
        ProviderError,
    > {
        self.captured_requests.lock().unwrap().push(request);
        let next = self.responses.lock().unwrap().pop_front().unwrap();
        match next {
            Ok(items) => Ok(Box::pin(stream::iter(items))),
            Err(err) => Err(err),
        }
    }
}

#[tokio::test]
async fn deterministic_compactor_respects_budget_and_instructions() {
    let e1 = SessionEntry::new(
        None,
        100,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text(
                "Please inspect Cargo.toml and fix tests.",
            )],
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        200,
        EntryPayload::AssistantMessage {
            turn_id: TurnId::new(),
            content: vec![ContentBlock::text("Checked Cargo.toml and ran tests.")],
            usage: TokenUsage::default(),
            stop_reason: StopReason::EndTurn,
        },
    );

    let res = DeterministicCompactor
        .compact(
            CompactionRequest {
                session_id: SessionId::new(),
                model: "test-model".to_owned(),
                entries: vec![e1, e2],
                instructions: Some("Keep Cargo.toml details".to_owned()),
                target_max_tokens: 512,
                cached_prefix: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(res.summary.contains("Keep Cargo.toml details"));
    assert!(res.summary.contains("Cargo.toml"));
    assert!(res.estimated_tokens > 0);
    assert!(res.usage.is_empty());
}

#[tokio::test]
async fn deterministic_compactor_preserves_newest_entries_under_tight_budget() {
    let mut entries = Vec::new();
    let mut parent = None;
    for idx in 0..8 {
        let e = SessionEntry::new(
            parent,
            idx,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text(format!(
                    "step_{idx}_payload_detail_alpha_beta_gamma"
                ))],
            },
        );
        parent = Some(e.id);
        entries.push(e);
    }

    let res = DeterministicCompactor
        .compact(
            CompactionRequest {
                session_id: SessionId::new(),
                model: "test-model".to_owned(),
                entries,
                instructions: None,
                target_max_tokens: 64,
                cached_prefix: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(
        res.summary
            .contains("[older details omitted to fit budget]")
    );
    assert!(res.summary.contains("step_7_payload"));
    assert!(!res.summary.contains("step_0_payload"));
    let omit_pos = res.summary.find("older details omitted").unwrap();
    let newest_pos = res.summary.find("step_7_payload").unwrap();
    assert!(omit_pos < newest_pos);
}

#[tokio::test]
async fn model_compactor_bounds_transcript_and_retries_transient_errors() {
    let provider = Arc::new(StubCompactionProvider {
        caps: ProviderCapabilities {
            context_window: 3_000,
            max_output_tokens: 512,
            ..ProviderCapabilities::default()
        },
        responses: Mutex::new(VecDeque::from([
            Err(ProviderError::Transient {
                status: Some(503),
                message: "busy".to_owned(),
            }),
            Ok(vec![
                Ok(ModelStreamEvent::TextDelta("compacted summary".to_owned())),
                Ok(ModelStreamEvent::Usage(TokenUsage {
                    input_tokens: 400,
                    output_tokens: 60,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                })),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]),
        ])),
        captured_requests: Mutex::new(Vec::new()),
    });

    let mut entries = Vec::new();
    let mut parent = None;
    for idx in 0..10 {
        let e = SessionEntry::new(
            parent,
            idx,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text(format!(
                    "msg_{idx} {} end_{idx}",
                    "文".repeat(2_000)
                ))],
            },
        );
        parent = Some(e.id);
        entries.push(e);
    }

    let compactor = ModelCompactor::new(provider.clone(), Arc::new(HeuristicTokenEstimator));
    let res = compactor
        .compact(
            CompactionRequest {
                session_id: SessionId::new(),
                model: "m".to_owned(),
                entries,
                instructions: None,
                target_max_tokens: 1_000,
                cached_prefix: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert_eq!(res.summary, "compacted summary");
    assert_eq!(res.usage.input_tokens, 400);
    assert_eq!(res.usage.output_tokens, 60);
    let captured = provider.captured_requests.lock().unwrap();
    assert_eq!(captured.len(), 2);
    assert_eq!(captured[0].max_tokens, 512);
    let prompt = format!("{:?}", captured[0].messages);
    assert!(prompt.contains("msg_9") && prompt.contains("end_9"));
    assert!(!prompt.contains("msg_8"));
    let req_tokens = HeuristicTokenEstimator.estimate_request(&captured[0]);
    assert!(
        req_tokens < 2_600,
        "expected bounded prompt tokens, got {req_tokens}"
    );
}

#[tokio::test]
async fn cache_warm_compaction_reuses_hot_prefix() {
    let warm_provider = Arc::new(StubCompactionProvider {
        caps: ProviderCapabilities {
            context_window: 50_000,
            max_output_tokens: 4_096,
            ..ProviderCapabilities::default()
        },
        responses: Mutex::new(VecDeque::from([Ok(vec![
            Ok(ModelStreamEvent::TextDelta(
                "## Goal & Constraints\n- Ship phase 2".to_owned(),
            )),
            Ok(ModelStreamEvent::Usage(TokenUsage {
                input_tokens: 120,
                output_tokens: 55,
                cache_read_tokens: 9_800,
                cache_write_tokens: 0,
            })),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ])])),
        captured_requests: Mutex::new(Vec::new()),
    });

    let entry = SessionEntry::new(
        None,
        1,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("ship phase 2")],
        },
    );
    let prefix = CompactionCachePrefix {
        system_prompt: "MAIN_SYSTEM_PROMPT".to_owned(),
        tools: Vec::new(),
        messages: vec![Message::user_text("ship phase 2")],
        thinking: ThinkingConfig::disabled(),
        cache_ttl: CacheTtl::Extended,
        cache_key: Some("medal-session-test".to_owned()),
    };

    let compactor = ModelCompactor::new(warm_provider.clone(), Arc::new(HeuristicTokenEstimator));
    let res = compactor
        .compact(
            CompactionRequest {
                session_id: SessionId::new(),
                model: "claude-sonnet-5-6".to_owned(),
                entries: vec![entry],
                instructions: None,
                target_max_tokens: 2_048,
                cached_prefix: Some(prefix),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(res.summary.contains("Ship phase 2"));
    assert_eq!(res.usage.cache_read_tokens, 9_800);
    let warm_reqs = warm_provider.captured_requests.lock().unwrap();
    assert_eq!(warm_reqs.len(), 1);
    assert_eq!(warm_reqs[0].system_prompt, "MAIN_SYSTEM_PROMPT");
    assert!(warm_reqs[0].enable_prompt_cache);
    assert_eq!(warm_reqs[0].cache_ttl, CacheTtl::Extended);
    assert_eq!(
        warm_reqs[0].cache_key.as_deref(),
        Some("medal-session-test")
    );
    assert_eq!(warm_reqs[0].messages.len(), 2);
}

#[tokio::test]
async fn cache_warm_max_tokens_falls_back_to_transcript_and_preserves_spill_path() {
    let entry = SessionEntry::new(
        None,
        1,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("ship phase 2")],
        },
    );
    let prefix = CompactionCachePrefix {
        system_prompt: "MAIN_SYSTEM_PROMPT".to_owned(),
        tools: Vec::new(),
        messages: vec![Message::user_text("ship phase 2")],
        thinking: ThinkingConfig::disabled(),
        cache_ttl: CacheTtl::Extended,
        cache_key: Some("medal-session-test".to_owned()),
    };
    let fallback_provider = Arc::new(StubCompactionProvider {
        caps: ProviderCapabilities {
            context_window: 50_000,
            max_output_tokens: 4_096,
            ..ProviderCapabilities::default()
        },
        responses: Mutex::new(VecDeque::from([
            Ok(vec![
                Ok(ModelStreamEvent::TextDelta("cut off...".to_owned())),
                Ok(ModelStreamEvent::Usage(TokenUsage {
                    input_tokens: 50,
                    output_tokens: 200,
                    cache_read_tokens: 4_000,
                    cache_write_tokens: 0,
                })),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::MaxTokens,
                }),
            ]),
            Ok(vec![
                Ok(ModelStreamEvent::TextDelta(
                    "## Goal & Constraints\n- Fallback complete".to_owned(),
                )),
                Ok(ModelStreamEvent::Usage(TokenUsage {
                    input_tokens: 300,
                    output_tokens: 90,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                })),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]),
        ])),
        captured_requests: Mutex::new(Vec::new()),
    });

    let tr_entry = SessionEntry::new(
        Some(entry.id),
        2,
        EntryPayload::ToolResults {
            turn_id: TurnId::new(),
            results: vec![ContentBlock::ToolResult {
                tool_use_id: ToolCallId::new("c1").unwrap(),
                content: vec![
                    ToolOutputBlock::text("line1\nline2\n".repeat(120)),
                    ToolOutputBlock::TruncatedNotice {
                        original_bytes: 50_000,
                        kept_bytes: 32_000,
                        spill_path: Some("/tmp/medal-spill/c1.txt".to_owned()),
                    },
                ],
                is_error: false,
            }],
            delegated_usage: TokenUsage::default(),
        },
    );
    let fallback_compactor =
        ModelCompactor::new(fallback_provider.clone(), Arc::new(HeuristicTokenEstimator));
    let outcome = fallback_compactor
        .compact(
            CompactionRequest {
                session_id: SessionId::new(),
                model: "claude-sonnet-5-6".to_owned(),
                entries: vec![entry, tr_entry],
                instructions: None,
                target_max_tokens: 2_048,
                cached_prefix: Some(prefix),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

    assert!(outcome.summary.contains("Fallback complete"));
    assert_eq!(outcome.usage.input_tokens, 350);
    assert_eq!(outcome.usage.cache_read_tokens, 4_000);
    assert_eq!(outcome.usage.output_tokens, 290);
    let captured_reqs = fallback_provider.captured_requests.lock().unwrap();
    assert_eq!(captured_reqs.len(), 2);
    assert!(!captured_reqs[1].enable_prompt_cache);
    let transcript_dump = format!("{:?}", captured_reqs[1].messages);
    assert!(transcript_dump.contains("spill_path=/tmp/medal-spill/c1.txt"));
}

#[tokio::test]
async fn deterministic_compactor_keeps_oversized_newest_line() {
    let entry = SessionEntry::new(
        None,
        0,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text(format!(
                "begin {} end",
                "文".repeat(100)
            ))],
        },
    );
    let result = DeterministicCompactor
        .compact(
            CompactionRequest {
                session_id: SessionId::new(),
                model: "mock".to_owned(),
                entries: vec![entry],
                instructions: None,
                target_max_tokens: 64,
                cached_prefix: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(result.summary.contains("begin") && result.summary.contains("end"));
    assert!(result.estimated_tokens <= 64);
}

#[test]
fn empty_conversation_cannot_produce_a_checkpoint() {
    let entry = SessionEntry::new(
        None,
        0,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("  ")],
        },
    );
    assert!(
        format_entries_for_model(
            &[entry],
            1024,
            &HeuristicTokenEstimator,
            &CancellationToken::new()
        )
        .is_err()
    );
}

#[test]
fn fit_transcript_line_handles_ultra_tight_budgets() {
    let est = HeuristicTokenEstimator;
    // 极窄预算（低于原 64 字节下界）应平滑收缩而非返回 None
    let ascii =
        fit_transcript_line("USER: hello world this is a long line".to_owned(), 4, &est).unwrap();
    assert_ne!(ascii, "");
    assert!(est.estimate_text(&ascii) <= 4);

    let cjk =
        fit_transcript_line("你好世界这是一段很长的中文对话内容".to_owned(), 2, &est).unwrap();
    assert_ne!(cjk, "");
    assert!(est.estimate_text(&cjk) <= 2);

    assert!(fit_transcript_line("abc".to_owned(), 0, &est).is_none());
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn cache_warm_compaction_preserves_thinking_config_and_active_todos() {
    use medal_protocol::{ReasoningEffort, TodoItem, TodoStatus};

    let warm_provider = Arc::new(StubCompactionProvider {
        caps: ProviderCapabilities {
            context_window: 50_000,
            max_output_tokens: 16_384,
            ..ProviderCapabilities::default()
        },
        responses: Mutex::new(VecDeque::from([Ok(vec![
            Ok(ModelStreamEvent::TextDelta(
                "## Pending Work & Next Steps\n- Keep todo T1".to_owned(),
            )),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ])])),
        captured_requests: Mutex::new(Vec::new()),
    });

    let u1 = SessionEntry::new(
        None,
        1,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("work on tasks")],
        },
    );
    let todo = SessionEntry::new(
        Some(u1.id),
        2,
        EntryPayload::TodoListUpdated {
            items: vec![
                TodoItem {
                    id: "T1".to_owned(),
                    content: "Fix lexer heredoc".to_owned(),
                    status: TodoStatus::InProgress,
                },
                TodoItem {
                    id: "T2".to_owned(),
                    content: "Add regression tests".to_owned(),
                    status: TodoStatus::Pending,
                },
            ],
        },
    );
    let active_thinking = ThinkingConfig::adaptive(ReasoningEffort::High);
    let prefix = CompactionCachePrefix {
        system_prompt: "SYS".to_owned(),
        tools: Vec::new(),
        messages: vec![Message::user_text("work on tasks")],
        thinking: active_thinking.clone(),
        cache_ttl: CacheTtl::Standard,
        cache_key: Some("k1".to_owned()),
    };

    let compactor = ModelCompactor::new(warm_provider.clone(), Arc::new(HeuristicTokenEstimator));
    let _ = compactor
        .compact(
            CompactionRequest {
                session_id: SessionId::new(),
                model: "claude-sonnet-5-6".to_owned(),
                entries: vec![u1.clone(), todo.clone()],
                instructions: None,
                target_max_tokens: 2_048,
                cached_prefix: Some(prefix),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();

    {
        let captured = warm_provider.captured_requests.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].thinking, active_thinking);
        assert!(captured[0].max_tokens >= 2_048);
        let prompt_dump = format!("{:?}", captured[0].messages.last());
        assert!(prompt_dump.contains("Fix lexer heredoc"));
        assert!(prompt_dump.contains("Add regression tests"));
    }

    // DeterministicCompactor 与 Transcript 模式也必须保留活跃 todo
    let det = DeterministicCompactor
        .compact(
            CompactionRequest {
                session_id: SessionId::new(),
                model: "m".to_owned(),
                entries: vec![u1.clone(), todo.clone()],
                instructions: None,
                target_max_tokens: 512,
                cached_prefix: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert!(det.summary.contains("Fix lexer heredoc"));
    assert!(det.summary.contains("Add regression tests"));

    let transcript = format_entries_for_model(
        &[u1, todo],
        2_048,
        &HeuristicTokenEstimator,
        &CancellationToken::new(),
    )
    .unwrap();
    assert!(transcript.contains("ACTIVE_TODOS:"));
    assert!(transcript.contains("Fix lexer heredoc"));
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn cache_warm_compaction_preserves_thinking_with_budget_headroom_and_falls_back_when_tight() {
    let u1 = SessionEntry::new(
        None,
        1,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("summarize session")],
        },
    );

    // 1. Provider 不支持 thinking 时，降级为关闭 thinking 仍可走 cache-warm
    let no_think_provider = Arc::new(StubCompactionProvider {
        caps: ProviderCapabilities {
            context_window: 50_000,
            max_output_tokens: 4_096,
            supports_thinking: false,
            ..ProviderCapabilities::default()
        },
        responses: Mutex::new(VecDeque::from([Ok(vec![
            Ok(ModelStreamEvent::TextDelta("warm summary 1".to_owned())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ])])),
        captured_requests: Mutex::new(Vec::new()),
    });
    let compactor1 =
        ModelCompactor::new(no_think_provider.clone(), Arc::new(HeuristicTokenEstimator));
    let res1 = compactor1
        .compact(
            CompactionRequest {
                session_id: SessionId::new(),
                model: "plain-model".to_owned(),
                entries: vec![u1.clone()],
                instructions: None,
                target_max_tokens: 2_048,
                cached_prefix: Some(CompactionCachePrefix {
                    system_prompt: "SYS".to_owned(),
                    tools: Vec::new(),
                    messages: vec![Message::user_text("summarize session")],
                    thinking: ThinkingConfig::adaptive(medal_protocol::ReasoningEffort::High),
                    cache_ttl: CacheTtl::Standard,
                    cache_key: Some("k1".to_owned()),
                }),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res1.summary, "warm summary 1");
    {
        let captured = no_think_provider.captured_requests.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert!(captured[0].enable_prompt_cache);
        assert!(!captured[0].thinking.is_enabled());
    }

    // 2. Budget 思考模式且 max_output_tokens 充裕：保留原 thinking 配置并自动抬高 max_tokens 给摘要留足余量
    let headroom_provider = Arc::new(StubCompactionProvider {
        caps: ProviderCapabilities {
            context_window: 50_000,
            max_output_tokens: 16_384,
            supports_thinking: true,
            ..ProviderCapabilities::default()
        },
        responses: Mutex::new(VecDeque::from([Ok(vec![
            Ok(ModelStreamEvent::TextDelta("warm summary 2".to_owned())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ])])),
        captured_requests: Mutex::new(Vec::new()),
    });
    let compactor2 =
        ModelCompactor::new(headroom_provider.clone(), Arc::new(HeuristicTokenEstimator));
    let budget_thinking = ThinkingConfig::budget(3_900);
    let res2 = compactor2
        .compact(
            CompactionRequest {
                session_id: SessionId::new(),
                model: "claude-sonnet-5-6".to_owned(),
                entries: vec![u1.clone()],
                instructions: None,
                target_max_tokens: 2_048,
                cached_prefix: Some(CompactionCachePrefix {
                    system_prompt: "SYS".to_owned(),
                    tools: Vec::new(),
                    messages: vec![Message::user_text("summarize session")],
                    thinking: budget_thinking.clone(),
                    cache_ttl: CacheTtl::Standard,
                    cache_key: Some("k2".to_owned()),
                }),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res2.summary, "warm summary 2");
    {
        let captured = headroom_provider.captured_requests.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert!(captured[0].enable_prompt_cache);
        assert_eq!(captured[0].thinking, budget_thinking);
        assert_eq!(captured[0].max_tokens, 3_900 + 2_048);
    }

    // 3. Budget 思考预算接近 cap_max_out 无余量时，干净降级到 transcript compaction（禁用 thinking）
    let tight_budget_provider = Arc::new(StubCompactionProvider {
        caps: ProviderCapabilities {
            context_window: 50_000,
            max_output_tokens: 4_096,
            supports_thinking: true,
            ..ProviderCapabilities::default()
        },
        responses: Mutex::new(VecDeque::from([Ok(vec![
            Ok(ModelStreamEvent::TextDelta(
                "transcript fallback summary".to_owned(),
            )),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ])])),
        captured_requests: Mutex::new(Vec::new()),
    });
    let compactor3 = ModelCompactor::new(
        tight_budget_provider.clone(),
        Arc::new(HeuristicTokenEstimator),
    );
    let res3 = compactor3
        .compact(
            CompactionRequest {
                session_id: SessionId::new(),
                model: "claude-sonnet-5-6".to_owned(),
                entries: vec![u1],
                instructions: None,
                target_max_tokens: 2_048,
                cached_prefix: Some(CompactionCachePrefix {
                    system_prompt: "SYS".to_owned(),
                    tools: Vec::new(),
                    messages: vec![Message::user_text("summarize session")],
                    thinking: ThinkingConfig::budget(3_900),
                    cache_ttl: CacheTtl::Standard,
                    cache_key: Some("k3".to_owned()),
                }),
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(res3.summary, "transcript fallback summary");
    {
        let captured = tight_budget_provider.captured_requests.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert!(!captured[0].enable_prompt_cache);
        assert!(!captured[0].thinking.is_enabled());
    }
}

#[tokio::test]
async fn deterministic_compactor_hard_truncates_instead_of_failing_on_narrow_budget() {
    let entry = SessionEntry::new(
        None,
        0,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("word ".repeat(300))],
        },
    );
    // 超长 instructions 使 header 自身就超过 64-token 预算；必须优雅硬截断而非报错
    let res = DeterministicCompactor
        .compact(
            CompactionRequest {
                session_id: SessionId::new(),
                model: "mock".to_owned(),
                entries: vec![entry],
                instructions: Some("focus ".repeat(400)),
                target_max_tokens: 64,
                cached_prefix: None,
            },
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_ne!(res.summary, "");
    assert!(res.estimated_tokens <= 64);
}
