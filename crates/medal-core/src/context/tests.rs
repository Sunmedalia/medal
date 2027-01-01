use std::collections::HashMap;

use medal_protocol::{
    ContentBlock, EntryId, EntryPayload, Message, Role, SessionEntry, SessionId, StopReason,
    TodoItem, TodoStatus, TokenUsage, ToolCallId, ToolOutputBlock, TurnId,
};

use super::micro_compact::prune_tool_result_blocks;
use super::*;

#[test]
fn projection_repairs_interrupted_history_without_replaying_or_rewriting() {
    let mut state = SessionState::new(SessionId::new());
    let id = medal_protocol::ToolCallId::new("lost").unwrap();
    for payload in [
        EntryPayload::SessionCreated {
            model: "mock".into(),
            provider: None,
            system_prompt: String::new(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("first")],
        },
        EntryPayload::AssistantMessage {
            turn_id: TurnId::new(),
            content: vec![ContentBlock::ToolUse {
                id: id.clone(),
                name: "write_file".into(),
                input: serde_json::json!({}),
            }],
            usage: TokenUsage::default(),
            stop_reason: StopReason::ToolUse,
        },
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("next")],
        },
    ] {
        state
            .apply(SessionEntry::new(state.head(), 0, payload))
            .unwrap();
    }
    let projected = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();
    let messages = projected.request.messages;
    assert_eq!(messages[2].role, Role::Tool);
    assert!(matches!(&messages[2].content[..],
        [ContentBlock::ToolResult {tool_use_id, is_error: true, ..}] if *tool_use_id == id));
    assert_eq!(messages[3], Message::user_text("next"));
    assert_eq!(state.len(), 4);
}

#[test]
fn projection_starts_from_latest_compaction_checkpoint_with_stable_prefix() {
    let mut state = SessionState::new(SessionId::new());
    let e1 = SessionEntry::new(
        None,
        100,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-4".to_owned(),
            provider: None,
            system_prompt: "You are medal.".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        200,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("old question")],
        },
    );
    let e3 = SessionEntry::new(
        Some(e2.id),
        300,
        EntryPayload::AssistantMessage {
            turn_id: TurnId::new(),
            content: vec![ContentBlock::text("old answer")],
            usage: TokenUsage::default(),
            stop_reason: StopReason::EndTurn,
        },
    );
    let e4 = SessionEntry::new(
        Some(e3.id),
        400,
        EntryPayload::CompactionCheckpoint {
            summary: "User asked old question and got old answer.".to_owned(),
            covers_up_to: e3.id,
            original_entry_count: 2,
            estimated_tokens: 15,
            usage: TokenUsage::default(),
        },
    );
    let e5 = SessionEntry::new(
        Some(e4.id),
        500,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("follow-up")],
        },
    );

    for entry in [&e1, &e2, &e3, &e4, &e5] {
        state.apply(entry.clone()).unwrap();
    }

    let tools = ToolRegistry::new();
    let budget = ContextBudget::default();
    let projected = ContextProjector::project(
        &state,
        &tools,
        &budget,
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();

    assert_eq!(projected.checkpoint_id, Some(e4.id));
    assert_eq!(projected.message_count, 2);
    assert_eq!(projected.request.messages[0].role, Role::User);
    assert!(matches!(
        &projected.request.messages[0].content[0],
        ContentBlock::Text { text } if text.contains("old question")
    ));
    assert_eq!(
        projected.request.messages[1],
        Message::user_text("follow-up")
    );
    assert!(!projected.needs_compaction);
}

#[test]
fn budget_triggers_compaction_when_threshold_exceeded() {
    let mut state = SessionState::new(SessionId::new());
    let e1 = SessionEntry::new(
        None,
        100,
        EntryPayload::SessionCreated {
            model: "test-model".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        200,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("a".repeat(2_000))],
        },
    );
    state.apply(e1).unwrap();
    state.apply(e2).unwrap();

    let tight_budget = ContextBudget {
        context_window: 500,
        reserve_output_tokens: 100,
        compaction_threshold_percent: 80, // 有效上限 400 的 80% = 320 Token 触发
        max_compaction_trigger_tokens: None,
    };

    let projected = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &tight_budget,
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();

    assert!(projected.estimated_tokens > 320);
    assert!(projected.needs_compaction);
}

#[test]
fn budget_cap_and_projection_cache_key_defaults() {
    let budget = ContextBudget {
        context_window: 1_050_000,
        reserve_output_tokens: 32_000,
        compaction_threshold_percent: 80,
        max_compaction_trigger_tokens: Some(240_000),
    };
    assert_eq!(budget.compaction_trigger_tokens(), 240_000);
    assert!(budget.should_compact(240_000));
    assert!(!budget.should_compact(239_999));

    let sid = SessionId::new();
    let mut state = SessionState::new(sid);
    state
        .apply(SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "gpt-6.3-astra".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        ))
        .unwrap();

    let projected = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &budget,
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();
    assert_eq!(
        projected.request.cache_key.as_deref(),
        Some(format!("medal-session-{sid}").as_str())
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn projection_drops_orphan_tool_results_and_aligns_partial_results() {
    let mut state = SessionState::new(SessionId::new());
    let id_a = medal_protocol::ToolCallId::new("t_a").unwrap();
    let id_b = medal_protocol::ToolCallId::new("t_b").unwrap();
    let orphan_id = medal_protocol::ToolCallId::new("orphan").unwrap();

    let root = SessionEntry::new(
        None,
        10,
        EntryPayload::SessionCreated {
            model: "mock".into(),
            provider: None,
            system_prompt: String::new(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let u1 = SessionEntry::new(
        Some(root.id),
        20,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("old")],
        },
    );
    let cp = SessionEntry::new(
        Some(u1.id),
        30,
        EntryPayload::CompactionCheckpoint {
            summary: "sum".into(),
            covers_up_to: u1.id,
            original_entry_count: 1,
            estimated_tokens: 4,
            usage: TokenUsage::default(),
        },
    );
    // 检查点之后的孤立 ToolResults（前序为合成 User 摘要而非 ToolUse）应被过滤
    let orphan_tr = SessionEntry::new(
        Some(cp.id),
        40,
        EntryPayload::ToolResults {
            turn_id: TurnId::new(),
            results: vec![ContentBlock::tool_result_text(orphan_id, "stale", false)],
            delegated_usage: TokenUsage::default(),
        },
    );
    let a1 = SessionEntry::new(
        Some(orphan_tr.id),
        50,
        EntryPayload::AssistantMessage {
            turn_id: TurnId::new(),
            content: vec![
                ContentBlock::ToolUse {
                    id: id_a.clone(),
                    name: "read".into(),
                    input: serde_json::json!({ "n": 42, "arr": [true, null] }),
                },
                ContentBlock::ToolUse {
                    id: id_b.clone(),
                    name: "read".into(),
                    input: serde_json::json!({}),
                },
            ],
            usage: TokenUsage::default(),
            stop_reason: StopReason::ToolUse,
        },
    );
    // 仅包含乱序/重复的 t_b 结果，缺失 t_a
    let partial_tr = SessionEntry::new(
        Some(a1.id),
        60,
        EntryPayload::ToolResults {
            turn_id: TurnId::new(),
            results: vec![
                ContentBlock::tool_result_text(id_b.clone(), "ok_b", false),
                ContentBlock::tool_result_text(id_b.clone(), "dup_b", false),
            ],
            delegated_usage: TokenUsage::default(),
        },
    );

    for e in [root, u1, cp, orphan_tr, a1, partial_tr] {
        state.apply(e).unwrap();
    }

    let projected = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget {
            context_window: 100,
            reserve_output_tokens: 100,
            ..ContextBudget::default()
        },
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();

    // 零有效上限下不应误触发压缩
    assert!(!projected.needs_compaction);
    // 仅保留 Summary + Assistant + 对齐后的 ToolResults（孤立项被丢弃）
    assert_eq!(projected.request.messages.len(), 3);
    assert_eq!(projected.request.messages[2].role, Role::Tool);
    assert_eq!(projected.request.messages[2].content.len(), 2);
    assert!(matches!(
        &projected.request.messages[2].content[0],
        ContentBlock::ToolResult { tool_use_id, is_error: true, .. } if *tool_use_id == id_a
    ));
    assert!(matches!(
        &projected.request.messages[2].content[1],
        ContentBlock::ToolResult { tool_use_id, is_error: false, .. } if *tool_use_id == id_b
    ));
}

#[test]
fn context_inspect_breakdown_sums_to_total_estimated_tokens() {
    let mut state = SessionState::new(SessionId::new());
    let root = SessionEntry::new(
        None,
        100,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: None,
            system_prompt: "You are medal.".to_owned(),
            workspace_root: Some("/tmp/repo".to_owned()),
            thinking: None,
            policy_mode: None,
        },
    );
    let u1 = SessionEntry::new(
        Some(root.id),
        200,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("first turn")],
        },
    );
    let cp = SessionEntry::new(
        Some(u1.id),
        300,
        EntryPayload::CompactionCheckpoint {
            summary: "Compacted first turn.".to_owned(),
            covers_up_to: u1.id,
            original_entry_count: 1,
            estimated_tokens: 10,
            usage: TokenUsage::default(),
        },
    );
    let u2 = SessionEntry::new(
        Some(cp.id),
        400,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("follow up prompt")],
        },
    );
    for e in [root, u1, cp, u2] {
        state.apply(e).unwrap();
    }

    let breakdown = ContextProjector::inspect(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();

    assert_eq!(
        breakdown.system_prompt_tokens
            + breakdown.tools_tokens
            + breakdown.compaction_summary_tokens
            + breakdown.messages_tokens,
        breakdown.total_estimated_tokens
    );
    assert!(breakdown.compaction_summary_tokens > 0);
    assert!(breakdown.messages_tokens > 0);
    assert_eq!(breakdown.active_message_count, 2);
    assert_eq!(breakdown.active_entry_count, 4);
    assert_eq!(breakdown.total_dag_entries, 4);
}

#[test]
fn anchors_token_estimate_on_provider_usage_and_resets_after_model_change() {
    let mut state = SessionState::new(SessionId::new());
    let root = SessionEntry::new(
        None,
        10,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let u1 = SessionEntry::new(
        Some(root.id),
        20,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("let x = vec![1, 2, 3];".repeat(20))],
        },
    );
    let a1 = SessionEntry::new(
        Some(u1.id),
        30,
        EntryPayload::AssistantMessage {
            turn_id: TurnId::new(),
            content: vec![ContentBlock::text("analyzed")],
            usage: TokenUsage {
                input_tokens: 200,
                output_tokens: 15,
                cache_read_tokens: 800,
                cache_write_tokens: 0,
            },
            stop_reason: StopReason::EndTurn,
        },
    );
    let u2 = SessionEntry::new(
        Some(a1.id),
        40,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("next step")],
        },
    );
    for e in [root, u1, a1, u2] {
        state.apply(e).unwrap();
    }

    let projected = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();
    assert_eq!(
        projected.estimate_source,
        TokenEstimateSource::AnchoredUsage
    );
    assert!(projected.estimated_tokens >= 1_000);

    let breakdown = ContextProjector::inspect(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();
    assert_eq!(
        breakdown.estimate_source,
        TokenEstimateSource::AnchoredUsage
    );
    assert_eq!(
        breakdown.system_prompt_tokens
            + breakdown.tools_tokens
            + breakdown.compaction_summary_tokens
            + breakdown.messages_tokens,
        breakdown.total_estimated_tokens
    );

    // ModelChanged 之后应自动清空旧锚点，回退启发式
    let mc = SessionEntry::new(
        state.head(),
        50,
        EntryPayload::ModelChanged {
            previous: "claude-sonnet-5-6".to_owned(),
            current: "gpt-6.3-astra".to_owned(),
            provider: None,
        },
    );
    state.apply(mc).unwrap();
    let after_switch = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();
    assert_eq!(after_switch.estimate_source, TokenEstimateSource::Heuristic);
}

#[test]
fn sticky_micro_compaction_prunes_stale_large_results_and_keeps_recent_and_spill_paths() {
    let mut state = SessionState::new(SessionId::new());
    let root = SessionEntry::new(
        None,
        10,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    state.apply(root).unwrap();
    state
        .apply(SessionEntry::new(
            state.head(),
            20,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("investigate repo")],
            },
        ))
        .unwrap();

    let mut tr_ids = Vec::new();
    for step in 0..3_usize {
        let call_id = ToolCallId::new(format!("call_{step}")).unwrap();
        let turn_id = TurnId::new();
        state
            .apply(SessionEntry::new(
                state.head(),
                30 + i64::try_from(step * 2).unwrap(),
                EntryPayload::AssistantMessage {
                    turn_id,
                    content: vec![ContentBlock::ToolUse {
                        id: call_id.clone(),
                        name: "read_file".to_owned(),
                        input: serde_json::json!({"path": format!("src/file_{step}.rs")}),
                    }],
                    usage: TokenUsage::default(),
                    stop_reason: StopReason::ToolUse,
                },
            ))
            .unwrap();
        let tr = SessionEntry::new(
            state.head(),
            31 + i64::try_from(step * 2).unwrap(),
            EntryPayload::ToolResults {
                turn_id,
                results: vec![ContentBlock::ToolResult {
                    tool_use_id: call_id,
                    content: vec![
                        ToolOutputBlock::text(format!("DATA_{step}_").repeat(800)),
                        ToolOutputBlock::TruncatedNotice {
                            original_bytes: 9_000,
                            kept_bytes: 5_600,
                            spill_path: Some(format!("/tmp/spill_{step}.txt")),
                        },
                    ],
                    is_error: false,
                }],
                delegated_usage: TokenUsage::default(),
            },
        );
        tr_ids.push(tr.id);
        state.apply(tr).unwrap();
    }

    // 保留最近 2 批工具结果 -> 计划应覆盖第 0 批
    let plan = plan_micro_compaction(&state, 2).unwrap().unwrap();
    assert_eq!(plan.covers_up_to, tr_ids[0]);
    assert_eq!(plan.pruned_count, 1);
    assert!(plan.saved_bytes >= MICRO_COMPACT_MIN_SAVED_BYTES);

    state
        .apply(SessionEntry::new(
            state.head(),
            100,
            EntryPayload::ToolResultsPruned {
                covers_up_to: plan.covers_up_to,
                pruned_count: plan.pruned_count,
                saved_bytes: plan.saved_bytes,
            },
        ))
        .unwrap();

    // 重复规划同一水位应返回 None（粘性不抖动）
    assert!(plan_micro_compaction(&state, 2).unwrap().is_none());

    let projected = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();
    let dump = format!("{:?}", projected.request.messages);
    assert!(dump.contains("Tool result cleared to save context: read_file(src/file_0.rs)"));
    assert!(dump.contains("/tmp/spill_0.txt"));
    assert!(!dump.contains("DATA_0_DATA_0_"));
    // 最近两批保持原样
    assert!(dump.contains("DATA_1_"));
    assert!(dump.contains("DATA_2_"));
}

#[test]
fn project_messages_slice_respects_external_prune_watermark() {
    let root = SessionEntry::new(
        None,
        10,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let u1 = SessionEntry::new(
        Some(root.id),
        20,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("inspect")],
        },
    );
    let c0 = ToolCallId::new("call_0").unwrap();
    let c1 = ToolCallId::new("call_1").unwrap();
    let t = TurnId::new();
    let a0 = SessionEntry::new(
        Some(u1.id),
        30,
        EntryPayload::AssistantMessage {
            turn_id: t,
            content: vec![ContentBlock::ToolUse {
                id: c0.clone(),
                name: "read_file".to_owned(),
                input: serde_json::json!({"path": "src/file_0.rs"}),
            }],
            usage: TokenUsage::default(),
            stop_reason: StopReason::ToolUse,
        },
    );
    let tr0 = SessionEntry::new(
        Some(a0.id),
        31,
        EntryPayload::ToolResults {
            turn_id: t,
            results: vec![ContentBlock::tool_result_text(
                c0,
                "DATA_0_".repeat(600),
                false,
            )],
            delegated_usage: TokenUsage::default(),
        },
    );
    let a1 = SessionEntry::new(
        Some(tr0.id),
        32,
        EntryPayload::AssistantMessage {
            turn_id: t,
            content: vec![ContentBlock::ToolUse {
                id: c1.clone(),
                name: "read_file".to_owned(),
                input: serde_json::json!({"path": "src/file_1.rs"}),
            }],
            usage: TokenUsage::default(),
            stop_reason: StopReason::ToolUse,
        },
    );
    let tr1 = SessionEntry::new(
        Some(a1.id),
        33,
        EntryPayload::ToolResults {
            turn_id: t,
            results: vec![ContentBlock::tool_result_text(
                c1,
                "DATA_1_".repeat(600),
                false,
            )],
            delegated_usage: TokenUsage::default(),
        },
    );

    let tr0_id = tr0.id;
    let warm_msgs = project_messages_slice(&[root, u1, a0, tr0, a1, tr1], Some(tr0_id), &[]);
    let warm_dump = format!("{warm_msgs:?}");
    assert!(warm_dump.contains("Tool result cleared to save context: read_file(src/file_0.rs)"));
    assert!(!warm_dump.contains("DATA_0_DATA_0_"));
    assert!(warm_dump.contains("DATA_1_"));
}

#[test]
fn compaction_checkpoint_invalidates_pre_compaction_usage_anchor_on_retained_tail() {
    let mut state = SessionState::new(SessionId::new());
    let root = SessionEntry::new(
        None,
        10,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let u1 = SessionEntry::new(
        Some(root.id),
        20,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("huge old turn ".repeat(2_000))],
        },
    );
    let a1 = SessionEntry::new(
        Some(u1.id),
        30,
        EntryPayload::AssistantMessage {
            turn_id: TurnId::new(),
            content: vec![ContentBlock::text("old reply")],
            usage: TokenUsage {
                input_tokens: 9_000,
                output_tokens: 50,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            stop_reason: StopReason::EndTurn,
        },
    );
    let u2 = SessionEntry::new(
        Some(a1.id),
        40,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("recent retained step")],
        },
    );
    // 保留尾部中的 AssistantMessage 携带压缩前的高额 usage（12_000）
    let a2 = SessionEntry::new(
        Some(u2.id),
        50,
        EntryPayload::AssistantMessage {
            turn_id: TurnId::new(),
            content: vec![ContentBlock::text("short recent reply")],
            usage: TokenUsage {
                input_tokens: 12_000,
                output_tokens: 20,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            stop_reason: StopReason::EndTurn,
        },
    );
    // 检查点覆盖 u1..a1，保留 u2..a2
    let cp = SessionEntry::new(
        Some(a2.id),
        60,
        EntryPayload::CompactionCheckpoint {
            summary: "compact summary".to_owned(),
            covers_up_to: a1.id,
            original_entry_count: 2,
            estimated_tokens: 12,
            usage: TokenUsage::default(),
        },
    );
    for e in [root, u1, a1, u2, a2, cp] {
        state.apply(e).unwrap();
    }

    let projected = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();
    assert_eq!(projected.estimate_source, TokenEstimateSource::Heuristic);
    assert!(
        projected.estimated_tokens < 1_000,
        "stale pre-compaction usage must not inflate post-compaction estimate, got {}",
        projected.estimated_tokens
    );
}

#[test]
fn micro_compaction_prunes_oversized_multimodal_image_tool_results() {
    let call_id = ToolCallId::new("call_img").unwrap();
    let big_b64 = "A".repeat(8_192);
    let blocks = vec![ContentBlock::ToolResult {
        tool_use_id: call_id.clone(),
        content: vec![
            ToolOutputBlock::text("screenshot.png"),
            ToolOutputBlock::image_base64("image/png", big_b64, Some("screenshot.png".into())),
        ],
        is_error: false,
    }];
    let mut hints = HashMap::new();
    hints.insert(call_id, "read_file(screenshot.png)".to_owned());
    let pruned = prune_tool_result_blocks(&blocks, &hints);
    let ContentBlock::ToolResult { content, .. } = &pruned[0] else {
        panic!("expected ToolResult");
    };
    assert_eq!(content.len(), 1);
    match &content[0] {
        ToolOutputBlock::Text { text } => {
            assert!(text.contains("Tool result cleared"), "{text}");
            assert!(text.contains("read_file(screenshot.png)"), "{text}");
        }
        other => panic!("expected pruned text stub, got {other:?}"),
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn projector_preserves_active_todos_across_compaction_and_invalidates_anchor_on_config_changes() {
    use medal_protocol::{PolicyMode, ReasoningEffort};

    let mut state = SessionState::new(SessionId::new());
    let root = SessionEntry::new(
        None,
        10,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: None,
            system_prompt: "BASE_SYS".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let u1 = SessionEntry::new(
        Some(root.id),
        20,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("implement p0 fixes")],
        },
    );
    let todos = SessionEntry::new(
        Some(u1.id),
        25,
        EntryPayload::TodoListUpdated {
            items: vec![
                TodoItem {
                    id: "1".to_owned(),
                    content: "Harden shell lexer".to_owned(),
                    status: TodoStatus::InProgress,
                },
                TodoItem {
                    id: "2".to_owned(),
                    content: "Preserve todos after compaction".to_owned(),
                    status: TodoStatus::Pending,
                },
            ],
        },
    );
    let a1 = SessionEntry::new(
        Some(todos.id),
        30,
        EntryPayload::AssistantMessage {
            turn_id: TurnId::new(),
            content: vec![ContentBlock::text("started")],
            usage: TokenUsage {
                input_tokens: 1_500,
                output_tokens: 40,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            stop_reason: StopReason::EndTurn,
        },
    );
    let cp = SessionEntry::new(
        Some(a1.id),
        40,
        EntryPayload::CompactionCheckpoint {
            summary: "Prior work summarized.".to_owned(),
            covers_up_to: a1.id,
            original_entry_count: 3,
            estimated_tokens: 20,
            usage: TokenUsage::default(),
        },
    );
    let u2 = SessionEntry::new(
        Some(cp.id),
        50,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("continue")],
        },
    );
    let a2 = SessionEntry::new(
        Some(u2.id),
        60,
        EntryPayload::AssistantMessage {
            turn_id: TurnId::new(),
            content: vec![ContentBlock::text("continuing")],
            usage: TokenUsage {
                input_tokens: 1_200,
                output_tokens: 30,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            stop_reason: StopReason::EndTurn,
        },
    );
    for e in [root, u1, todos, a1, cp, u2, a2.clone()] {
        state.apply(e).unwrap();
    }

    // 1. 压缩后的首条合成摘要消息必须保留压缩前活跃 todos，且 trailing_user_reminder 不改写 system_prompt；
    //    当对话以 Assistant 收尾时（空闲 /context 检视）不追加幽灵用户消息。
    let cfg = ProjectionConfig {
        trailing_user_reminder: Some("Plan reminder".to_owned()),
        ..ProjectionConfig::default()
    };
    let proj = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &cfg,
    )
    .unwrap();
    assert_eq!(proj.request.system_prompt, "BASE_SYS");
    let summary_dump = format!("{:?}", proj.request.messages[0]);
    assert!(summary_dump.contains("[Active Todo List]"));
    assert!(summary_dump.contains("Harden shell lexer"));
    assert!(summary_dump.contains("Preserve todos after compaction"));
    assert_eq!(proj.request.messages.len(), 3);
    assert_eq!(
        proj.request.messages.last().map(|m| m.role),
        Some(Role::Assistant)
    );
    assert!(!format!("{:?}", proj.request.messages.last()).contains("<system_reminder>"));
    assert_eq!(proj.estimate_source, TokenEstimateSource::AnchoredUsage);

    // inspect 同样不得因 trailing_user_reminder 虚增 active_message_count
    let breakdown = ContextProjector::inspect(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &cfg,
    )
    .unwrap();
    assert_eq!(breakdown.active_message_count, 3);

    // 2. usage_anchor_after 边界应使旧锚点失效
    let cfg_invalidated = ProjectionConfig {
        usage_anchor_after: Some(a2.id),
        ..ProjectionConfig::default()
    };
    let proj_inv = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &cfg_invalidated,
    )
    .unwrap();
    assert_eq!(proj_inv.estimate_source, TokenEstimateSource::Heuristic);

    // 3. ThinkingChanged 与 PolicyModeChanged 应使旧锚点失效
    let mut state_thinking = state.clone();
    state_thinking
        .apply(SessionEntry::new(
            state_thinking.head(),
            70,
            EntryPayload::ThinkingChanged {
                thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            },
        ))
        .unwrap();
    let proj_t = ContextProjector::project(
        &state_thinking,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();
    assert_eq!(proj_t.estimate_source, TokenEstimateSource::Heuristic);

    let mut state_mode = state;
    state_mode
        .apply(SessionEntry::new(
            state_mode.head(),
            70,
            EntryPayload::PolicyModeChanged {
                previous: PolicyMode::Standard,
                current: PolicyMode::Plan,
            },
        ))
        .unwrap();
    let proj_m = ContextProjector::project(
        &state_mode,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();
    assert_eq!(proj_m.estimate_source, TokenEstimateSource::Heuristic);
}

#[test]
#[allow(clippy::too_many_lines)]
fn trailing_user_reminder_emits_distinct_text_block_and_skips_trailing_assistant() {
    let mut state = SessionState::new(SessionId::new());
    let root = SessionEntry::new(
        None,
        10,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: None,
            system_prompt: "BASE".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let u1 = SessionEntry::new(
        Some(root.id),
        20,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("plan this feature")],
        },
    );
    state.apply(root).unwrap();
    state.apply(u1).unwrap();

    let cfg = ProjectionConfig {
        trailing_user_reminder: Some("Plan mode active".to_owned()),
        ..ProjectionConfig::default()
    };

    // 末尾为 Role::User：独立追加第 2 个 ContentBlock::Text，不合并进原用户文本块
    let proj_user = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &cfg,
    )
    .unwrap();
    assert_eq!(proj_user.request.messages.len(), 1);
    let user_msg = &proj_user.request.messages[0];
    assert_eq!(user_msg.role, Role::User);
    assert_eq!(user_msg.content.len(), 2);
    assert_eq!(user_msg.content[0], ContentBlock::text("plan this feature"));
    assert_eq!(
        user_msg.content[1],
        ContentBlock::text("<system_reminder>\nPlan mode active\n</system_reminder>")
    );

    // 末尾为 Role::Tool：追加独立 Role::User 提醒消息（便于多步工具循环保持 Plan 约束）
    let call_id = ToolCallId::new("c_plan").unwrap();
    let turn_id = TurnId::new();
    state
        .apply(SessionEntry::new(
            state.head(),
            30,
            EntryPayload::AssistantMessage {
                turn_id,
                content: vec![ContentBlock::ToolUse {
                    id: call_id.clone(),
                    name: "read_file".to_owned(),
                    input: serde_json::json!({"path": "src/lib.rs"}),
                }],
                usage: TokenUsage::default(),
                stop_reason: StopReason::ToolUse,
            },
        ))
        .unwrap();
    state
        .apply(SessionEntry::new(
            state.head(),
            40,
            EntryPayload::ToolResults {
                turn_id,
                results: vec![ContentBlock::tool_result_text(
                    call_id,
                    "fn main() {}",
                    false,
                )],
                delegated_usage: TokenUsage::default(),
            },
        ))
        .unwrap();
    let proj_tool = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &cfg,
    )
    .unwrap();
    assert_eq!(proj_tool.request.messages.len(), 4);
    assert_eq!(proj_tool.request.messages[2].role, Role::Tool);
    assert_eq!(proj_tool.request.messages[3].role, Role::User);
    assert_eq!(
        proj_tool.request.messages[3].content,
        vec![ContentBlock::text(
            "<system_reminder>\nPlan mode active\n</system_reminder>"
        )]
    );

    // 末尾为 Role::Assistant：不追加幽灵用户消息，inspect 计数保持精确
    state
        .apply(SessionEntry::new(
            state.head(),
            50,
            EntryPayload::AssistantMessage {
                turn_id,
                content: vec![ContentBlock::text("Here is the plan.")],
                usage: TokenUsage::default(),
                stop_reason: StopReason::EndTurn,
            },
        ))
        .unwrap();
    let breakdown_standard = ContextProjector::inspect(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();
    let breakdown_plan = ContextProjector::inspect(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &cfg,
    )
    .unwrap();
    assert_eq!(
        breakdown_plan.active_message_count,
        breakdown_standard.active_message_count
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn usage_anchor_fails_closed_on_missing_boundary_and_prompt_overrides() {
    let mut state = SessionState::new(SessionId::new());
    let root = SessionEntry::new(
        None,
        10,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: None,
            system_prompt: "BASE".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let u1 = SessionEntry::new(
        Some(root.id),
        20,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("question ".repeat(40))],
        },
    );
    let a1 = SessionEntry::new(
        Some(u1.id),
        30,
        EntryPayload::AssistantMessage {
            turn_id: TurnId::new(),
            content: vec![ContentBlock::text("answer")],
            usage: TokenUsage {
                input_tokens: 1_200,
                output_tokens: 30,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            stop_reason: StopReason::EndTurn,
        },
    );
    for e in [root, u1, a1.clone()] {
        state.apply(e).unwrap();
    }

    // 基线：无 override 且无边界时使用 AnchoredUsage
    let baseline = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();
    assert_eq!(baseline.estimate_source, TokenEstimateSource::AnchoredUsage);

    // usage_anchor_after 指向不在当前分支的节点时必须 fail-closed 回退 Heuristic
    let missing_id = EntryId::new();
    let proj_missing = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig {
            usage_anchor_after: Some(missing_id),
            ..ProjectionConfig::default()
        },
    )
    .unwrap();
    assert_eq!(proj_missing.estimate_source, TokenEstimateSource::Heuristic);

    // system_prompt_override / system_prompt_suffix 生效且无新锚点时必须回退 Heuristic
    for cfg in [
        ProjectionConfig {
            system_prompt_override: Some("OVERRIDE".to_owned()),
            ..ProjectionConfig::default()
        },
        ProjectionConfig {
            system_prompt_suffix: Some("EXTRA".to_owned()),
            ..ProjectionConfig::default()
        },
    ] {
        let proj = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &cfg,
        )
        .unwrap();
        assert_eq!(proj.estimate_source, TokenEstimateSource::Heuristic);
    }

    // 在 override 边界之后产生新的 AssistantMessage 后恢复 AnchoredUsage
    let u2 = SessionEntry::new(
        Some(a1.id),
        40,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("follow up")],
        },
    );
    let a2 = SessionEntry::new(
        Some(u2.id),
        50,
        EntryPayload::AssistantMessage {
            turn_id: TurnId::new(),
            content: vec![ContentBlock::text("new answer")],
            usage: TokenUsage {
                input_tokens: 1_400,
                output_tokens: 20,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            },
            stop_reason: StopReason::EndTurn,
        },
    );
    state.apply(u2).unwrap();
    state.apply(a2).unwrap();
    let proj_reanchored = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig {
            system_prompt_override: Some("OVERRIDE".to_owned()),
            usage_anchor_after: Some(a1.id),
            ..ProjectionConfig::default()
        },
    )
    .unwrap();
    assert_eq!(
        proj_reanchored.estimate_source,
        TokenEstimateSource::AnchoredUsage
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn consecutive_assistant_messages_with_thinking_insert_continue_boundary() {
    let mut state = SessionState::new(SessionId::new());
    let turn_id = TurnId::new();
    let root = SessionEntry::new(
        None,
        10,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: Some("anthropic".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let u1 = SessionEntry::new(
        Some(root.id),
        20,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("finish all todos")],
        },
    );
    // 第 1 条助手消息（如 MaxTokens 续写或 todo_nudge 前落盘）含 Thinking + Text
    let a1 = SessionEntry::new(
        Some(u1.id),
        30,
        EntryPayload::AssistantMessage {
            turn_id,
            content: vec![
                ContentBlock::Thinking {
                    text: "step 1 thought".to_owned(),
                    signature: Some("sig_1".to_owned()),
                    redacted: false,
                },
                ContentBlock::text("partial part 1"),
            ],
            usage: TokenUsage::default(),
            stop_reason: StopReason::MaxTokens,
        },
    );
    // 第 2 条紧邻助手消息（因 todo_nudge 或 MaxTokens 续写）再次含 Thinking + Text
    let a2 = SessionEntry::new(
        Some(a1.id),
        40,
        EntryPayload::AssistantMessage {
            turn_id,
            content: vec![
                ContentBlock::Thinking {
                    text: "step 2 thought".to_owned(),
                    signature: Some("sig_2".to_owned()),
                    redacted: false,
                },
                ContentBlock::text("finished part 2"),
            ],
            usage: TokenUsage::default(),
            stop_reason: StopReason::EndTurn,
        },
    );
    // 第 3 条紧邻助手消息含 RedactedThinking + Text
    let a3 = SessionEntry::new(
        Some(a2.id),
        50,
        EntryPayload::AssistantMessage {
            turn_id,
            content: vec![
                ContentBlock::Thinking {
                    text: String::new(),
                    signature: Some("redacted_sig".to_owned()),
                    redacted: true,
                },
                ContentBlock::text("todo wrap-up"),
            ],
            usage: TokenUsage::default(),
            stop_reason: StopReason::EndTurn,
        },
    );

    let all = [root, u1, a1, a2, a3];
    for entry in &all {
        state.apply(entry.clone()).unwrap();
    }

    let projected = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();

    let roles: Vec<Role> = projected.request.messages.iter().map(|m| m.role).collect();
    assert_eq!(
        roles,
        vec![
            Role::User,
            Role::Assistant,
            Role::User,
            Role::Assistant,
            Role::User,
            Role::Assistant,
        ]
    );
    assert_eq!(
        projected.request.messages[2],
        Message::user_text("Continue.")
    );
    assert_eq!(
        projected.request.messages[4],
        Message::user_text("Continue.")
    );

    // Cache-Warm 前缀投影必须与主投影完全一致
    let slice_msgs = project_messages_slice(&all, None, &[]);
    assert_eq!(slice_msgs, projected.request.messages);
}

#[test]
fn project_messages_slice_matches_context_projector_with_pre_checkpoint_todos() {
    let mut state = SessionState::new(SessionId::new());
    let root = SessionEntry::new(
        None,
        10,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: Some("anthropic".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let u1 = SessionEntry::new(
        Some(root.id),
        20,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("start")],
        },
    );
    let todos = vec![TodoItem {
        id: "T1".to_owned(),
        content: "Audit prompt cache prefix".to_owned(),
        status: TodoStatus::InProgress,
    }];
    let todo_entry = SessionEntry::new(
        Some(u1.id),
        25,
        EntryPayload::TodoListUpdated {
            items: todos.clone(),
        },
    );
    let cp = SessionEntry::new(
        Some(todo_entry.id),
        30,
        EntryPayload::CompactionCheckpoint {
            summary: "Compacted turn 1".to_owned(),
            covers_up_to: todo_entry.id,
            original_entry_count: 2,
            estimated_tokens: 20,
            usage: TokenUsage::default(),
        },
    );
    let u2 = SessionEntry::new(
        Some(cp.id),
        40,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("continue work")],
        },
    );
    for e in [&root, &u1, &todo_entry, &cp, &u2] {
        state.apply(e.clone()).unwrap();
    }

    let projected = ContextProjector::project(
        &state,
        &ToolRegistry::new(),
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )
    .unwrap();

    // plan_compaction 只会传入 [cp, u2]，需借助 pre_checkpoint_todos 还原与主请求完全一致的首条消息
    let slice_msgs = project_messages_slice(&[cp, u2], None, &todos);
    assert_eq!(slice_msgs, projected.request.messages);
    assert!(format!("{:?}", slice_msgs[0]).contains("[Active Todo List]"));
    assert!(format!("{:?}", slice_msgs[0]).contains("Audit prompt cache prefix"));
}

#[test]
fn sliding_checkpoint_preserves_only_covered_todos_on_the_selected_branch() {
    let sid = SessionId::new();
    let todo = |text: &str| EntryPayload::TodoListUpdated {
        items: vec![TodoItem {
            id: "task".into(),
            content: text.into(),
            status: TodoStatus::Pending,
        }],
    };
    let root = SessionEntry::new(
        None,
        0,
        EntryPayload::SessionCreated {
            model: "test".into(),
            provider: None,
            system_prompt: String::new(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let covered = SessionEntry::new(Some(root.id), 1, todo("covered"));
    let sibling = SessionEntry::new(Some(covered.id), 2, todo("abandoned"));
    let switched = SessionEntry::new(
        Some(sibling.id),
        3,
        EntryPayload::BranchSwitched {
            target_entry_id: covered.id,
        },
    );
    let retained = SessionEntry::new(
        Some(covered.id),
        4,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("retained user input")],
        },
    );
    let latest = SessionEntry::new(Some(retained.id), 5, todo("newer"));
    let checkpoint = SessionEntry::new(
        Some(latest.id),
        6,
        EntryPayload::CompactionCheckpoint {
            summary: "summary".into(),
            covers_up_to: covered.id,
            original_entry_count: 2,
            estimated_tokens: 20,
            usage: TokenUsage::default(),
        },
    );
    let entries = vec![
        root,
        covered,
        sibling.clone(),
        switched,
        retained,
        latest,
        checkpoint.clone(),
    ];
    let mut live = SessionState::new(sid);
    for entry in &entries {
        live.apply(entry.clone()).unwrap();
    }
    let replay = SessionState::from_entries(sid, entries).unwrap();
    for mut state in [live, replay] {
        state.fork_to(sibling.id).unwrap();
        assert_eq!(
            state.todos_before(state.active_len()).unwrap()[0].content,
            "abandoned"
        );
        state.fork_to(checkpoint.id).unwrap();
        assert_eq!(state.active_position(sibling.id), None);
        let projected = ContextProjector::project(
            &state,
            &ToolRegistry::new(),
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default(),
        )
        .unwrap();
        let branch: Vec<_> = state
            .active_branch()
            .unwrap()
            .into_iter()
            .cloned()
            .collect();
        assert_eq!(
            projected.request.messages,
            project_messages_slice(&branch, None, &[])
        );
        assert_eq!(
            projected.request.messages[1],
            Message::user_text("retained user input")
        );
        let summary = format!("{:?}", projected.request.messages[0]);
        assert!(summary.contains("covered"));
        assert!(!summary.contains("abandoned") && !summary.contains("newer"));
    }
}
