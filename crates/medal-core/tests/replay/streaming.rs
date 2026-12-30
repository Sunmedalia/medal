#![allow(unused_imports)]
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    AgentRuntime, CompactionRequest, CompactionResult, CompactionStrategy, ContextBudget,
    CoreError, DeterministicCompactor, HeuristicTokenEstimator, Hook, ModelProvider, ModelRequest,
    ModelStreamEvent, PolicyAction, PolicyConfig, PolicyEngine, PolicyRule, PostToolHookAction,
    ProjectionConfig, ProtectedPathPolicy, ProviderCapabilities, ProviderError, ReasoningEffort,
    RuntimeConfig, RuntimeDeps, SessionStore, ShellPrefixPolicy, StateError, StoreError,
    SubagentSpawner, SubagentSpec, ThinkingConfig, Tool, ToolContext, ToolError, ToolHookAction,
    ToolHookContext, ToolOutput, ToolRegistry, TruncationConfig,
};
use medal_protocol::{
    AgentEvent, ApprovalDecision, CapabilityKind, ConcurrencySafety, ContentBlock, EntryPayload,
    ErrorCode, PolicyMode, SessionEntry, SessionId, SessionMeta, StopReason, TokenUsage,
    ToolCallId, ToolOutputBlock, ToolSpec,
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::{Barrier, Mutex, Notify};
use tokio_util::sync::CancellationToken;

use super::harness::*;

#[tokio::test]
async fn mid_turn_cancellation_aborts_blocked_tool() -> TestResult {
    let was_cancelled = Arc::new(AtomicBool::new(false));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(BlockingTool {
        was_cancelled: Arc::clone(&was_cancelled),
    }))?;

    reg.register(Arc::new(EchoNamedTool {
        name: "echo".to_owned(),
        capability: CapabilityKind::Pure,
    }))?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![
            ("before", "echo", json!({})),
            ("blk1", "blocking_tool", json!({})),
            ("after", "echo", json!({})),
        ])?,
        text_reply("continued"),
    ]));

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            provider.clone(),
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;

    handle.prompt("start blocking").await?;
    loop {
        let evt = next_event(&mut rx).await?;
        if matches!(&evt, AgentEvent::ToolStarted { tool_name, .. } if tool_name == "blocking_tool")
        {
            handle.cancel().await?;
        }
        if let AgentEvent::TurnCompleted { stop_reason, .. } = evt {
            assert_eq!(stop_reason, StopReason::Cancelled);
            break;
        }
    }
    assert!(was_cancelled.load(Ordering::SeqCst));
    handle.prompt("next question").await?;
    drain_until_turn_done(&mut rx).await?;
    let requests = provider.recorded_requests().await;
    let results: Vec<_> = requests[1]
        .messages
        .iter()
        .flat_map(|msg| &msg.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                is_error,
                ..
            } => Some((tool_use_id.as_str(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        results,
        [("before", false), ("blk1", true), ("after", true)]
    );
    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn mid_turn_steering_injects_guidance_into_next_step() -> TestResult {
    let gate = Arc::new(Notify::new());
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(GateTool {
        gate: Arc::clone(&gate),
    }))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("g1", "gate_tool", json!({}))])?,
        text_reply("acknowledged steering"),
    ]));

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;

    handle.prompt("run gate").await?;
    loop {
        let evt = next_event(&mut rx).await?;
        if matches!(evt, AgentEvent::ToolStarted { .. }) {
            handle.steer("focus on performance").await?;
            tokio::task::yield_now().await;
            gate.notify_one();
        }
        if let AgentEvent::TurnCompleted { stop_reason, .. } = evt {
            assert_eq!(stop_reason, StopReason::EndTurn);
            break;
        }
    }

    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 2);
    assert!(format!("{:?}", reqs[1].messages).contains("focus on performance"));
    handle.shutdown().await?;
    Ok(())
}

// =============================================================================
// 测试 5：ContextOverflow 自动压缩检查点并重试成功
// =============================================================================

#[tokio::test]
async fn incomplete_stream_never_commits_partial_messages_or_dispatches_tools() -> TestResult {
    let start = ModelStreamEvent::ToolCallStart {
        id: ToolCallId::new("pending")?,
        name: "mut_tool".to_owned(),
    };
    for events in [
        vec![Ok(ModelStreamEvent::TextDelta("partial".to_owned()))],
        vec![Ok(start.clone())],
        vec![
            Ok(start),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::ToolUse,
            }),
        ],
    ] {
        let provider = Arc::new(ScriptedProvider::new(vec![ScriptedResponse::Events(
            events,
        )]));
        let store = Arc::new(InMemoryStore::default());
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(MutTool))?;
        let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
        cfg.max_provider_retries = 0;
        let (handle, mut rx) = AgentRuntime::spawn_new(
            cfg,
            base_deps(
                provider,
                store.clone(),
                reg,
                PolicyEngine::new(PolicyConfig::allow_all()),
            ),
        )
        .await?;
        handle.prompt("start").await?;
        let seen = drain_until_turn_done(&mut rx).await?;
        assert!(matches!(
            seen.last(),
            Some(AgentEvent::TurnCompleted {
                stop_reason: StopReason::Failed,
                ..
            })
        ));
        assert!(
            !seen
                .iter()
                .any(|evt| matches!(evt, AgentEvent::ToolStarted { .. }))
        );
        assert_eq!(store.entries(&handle.session_id()).await.len(), 2);
        handle.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn pause_turn_continues_automatically_and_max_steps_stops_with_max_steps() -> TestResult {
    // 1) PauseTurn 自动续跑直到 EndTurn
    let provider_pause = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::Events(vec![
            Ok(ModelStreamEvent::TextDelta("part 1 ".to_owned())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::PauseTurn,
            }),
        ]),
        text_reply("part 2"),
    ]));
    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&provider_pause) as Arc<dyn ModelProvider>,
            Arc::new(InMemoryStore::default()),
            ToolRegistry::new(),
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    handle.prompt("pause turn").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));
    assert_eq!(provider_pause.recorded_requests().await.len(), 2);
    handle.shutdown().await?;

    // 2) 触及 max_turn_steps 应精确返回 StopReason::MaxSteps
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(EchoNamedTool {
        name: "echo".to_owned(),
        capability: CapabilityKind::Pure,
    }))?;
    let provider_steps = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("s1", "echo", json!({}))])?,
        tool_call_events(vec![("s2", "echo", json!({}))])?,
        tool_call_events(vec![("s3", "echo", json!({}))])?,
    ]));
    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.max_turn_steps = Some(2);
    cfg.synthesize_on_max_steps = false;
    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            Arc::clone(&provider_steps) as Arc<dyn ModelProvider>,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    handle.prompt("loop steps").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::MaxSteps,
            ..
        })
    ));
    assert_eq!(provider_steps.recorded_requests().await.len(), 2);
    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn stream_accumulator_preserves_multiple_and_redacted_thinking_blocks() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(EchoNamedTool {
        name: "echo".to_owned(),
        capability: CapabilityKind::Pure,
    }))?;
    let call_id = ToolCallId::new("mt1")?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::Events(vec![
            Ok(ModelStreamEvent::ThinkingDelta("t1".to_owned())),
            Ok(ModelStreamEvent::ThinkingSignature("sig1".to_owned())),
            Ok(ModelStreamEvent::RedactedThinking),
            Ok(ModelStreamEvent::ThinkingSignature("sig2".to_owned())),
            Ok(ModelStreamEvent::ThinkingDelta("t3".to_owned())),
            Ok(ModelStreamEvent::ThinkingSignature("sig3".to_owned())),
            Ok(ModelStreamEvent::ToolCallStart {
                id: call_id.clone(),
                name: "echo".to_owned(),
            }),
            Ok(ModelStreamEvent::ToolCallArgsDelta {
                id: call_id.clone(),
                delta: "{}".to_owned(),
            }),
            Ok(ModelStreamEvent::ToolCallEnd { id: call_id }),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::ToolUse,
            }),
        ]),
        text_reply("final"),
    ]));

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;

    handle.prompt("multi thinking").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));

    let reqs = provider.recorded_requests().await;
    let assistant_blocks = &reqs[1].messages[1].content;
    let thinking_blocks: Vec<(&str, Option<&str>, bool)> = assistant_blocks
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Thinking {
                text,
                signature,
                redacted,
            } => Some((text.as_str(), signature.as_deref(), *redacted)),
            _ => None,
        })
        .collect();
    assert_eq!(
        thinking_blocks,
        vec![
            ("t1", Some("sig1"), false),
            ("", Some("sig2"), true),
            ("t3", Some("sig3"), false),
        ]
    );

    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn post_hook_failure_keeps_raw_output_and_diagnostics_out_of_history() -> TestResult {
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(VerboseTool))?;
    let provider = Arc::new(ScriptedProvider::new(vec![tool_call_events(vec![(
        "private",
        "verbose_tool",
        json!({"mode":"fail"}),
    )])?]));
    let store = Arc::new(InMemoryStore::default());
    let mut deps = base_deps(
        provider.clone(),
        store.clone(),
        registry,
        PolicyEngine::safe_defaults(),
    );
    deps.hooks.push(Arc::new(GuardHook {
        observed_after_inputs: Arc::default(),
    }));
    let spill = tempdir()?;
    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.truncation = TruncationConfig {
        max_inline_bytes: 48,
        spill_dir: Some(spill.path().to_owned()),
    };
    let (handle, mut rx) = AgentRuntime::spawn_new(cfg, deps).await?;
    handle.prompt("run hook").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Error { message, recoverable: true, .. } if message.contains("private hook diagnostics"))));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));
    let reqs = provider.recorded_requests().await;
    let entries = store.entries(&handle.session_id()).await;
    let visible = format!(
        "{:?} {:?} {entries:?}",
        extract_tool_finished(&events),
        reqs[1].messages
    );
    let spilled = std::fs::read_to_string(spill.path().join("private.txt"))?;
    for secret in ["SECRET_TOKEN_123", "private hook diagnostics"] {
        assert!(!visible.contains(secret));
        assert!(!spilled.contains(secret));
    }
    handle.shutdown().await?;
    Ok(())
}

struct PauseAfterTurn {
    entered: Notify,
    release: Notify,
}

#[async_trait]
impl Hook for PauseAfterTurn {
    fn name(&self) -> &'static str {
        "pause-after-turn"
    }
    async fn after_turn(
        &self,
        _: SessionId,
        _: medal_protocol::TurnId,
        _: TokenUsage,
        _: StopReason,
    ) -> Result<(), CoreError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(())
    }
}

#[tokio::test]
async fn cancel_during_after_turn_suppresses_queued_steer() -> TestResult {
    let hook = Arc::new(PauseAfterTurn {
        entered: Notify::new(),
        release: Notify::new(),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![text_reply("ok")]));
    let mut deps = base_deps(
        provider.clone(),
        Arc::new(InMemoryStore::default()),
        ToolRegistry::new(),
        PolicyEngine::safe_defaults(),
    );
    deps.hooks.push(hook.clone());
    let (handle, mut rx) =
        AgentRuntime::spawn_new(RuntimeConfig::new("mock", "sys", "/tmp"), deps).await?;
    handle.prompt("first").await?;
    tokio::time::timeout(Duration::from_secs(2), hook.entered.notified()).await?;
    handle.steer("queued followup").await?;
    handle.cancel().await?;
    // 使用同一指令队列上的确认事件作为屏障，确保 Cancel 已被处理。
    handle.set_policy_mode(PolicyMode::AutoEdit).await?;
    while !matches!(
        next_event(&mut rx).await?,
        AgentEvent::PolicyModeChanged { .. }
    ) {}
    hook.release.notify_one();
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::Cancelled,
            ..
        })
    ));
    handle.shutdown().await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await?
            .is_none()
    );
    assert_eq!(provider.recorded_requests().await.len(), 1);
    Ok(())
}

#[tokio::test]
async fn set_thinking_persists_to_dag_and_applies_to_next_step_mid_turn() -> TestResult {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(ThinkingGateTool {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    }))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("g1", "gate_tool", json!({}))])?,
        text_reply("step 2 saw max effort"),
    ]));
    let store = Arc::new(InMemoryStore::default());
    let deps = base_deps(
        provider.clone(),
        store.clone(),
        reg,
        PolicyEngine::safe_defaults(),
    );

    let (handle, mut rx) =
        AgentRuntime::spawn_new(RuntimeConfig::new("mock", "sys", "/tmp"), deps).await?;
    let sid = handle.session_id();
    let _ = next_event(&mut rx).await?;

    handle.prompt("start gated turn").await?;
    tokio::time::timeout(Duration::from_secs(2), entered.notified()).await?;

    // 在 Turn 进行到工具执行阶段时动态切换 Thinking，并验证下一推理步即时生效且已持久化
    handle
        .set_thinking(ThinkingConfig::adaptive(ReasoningEffort::Max))
        .await?;
    release.notify_one();
    let _ = drain_until_turn_done(&mut rx).await?;

    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[1].thinking.effort, Some(ReasoningEffort::Max));

    let persisted = store.load_entries(&sid).await?;
    assert!(persisted.iter().any(|e| matches!(
        &e.payload,
        EntryPayload::ThinkingChanged { thinking } if thinking.effort == Some(ReasoningEffort::Max)
    )));

    let root_id = persisted.first().ok_or("missing root")?.id;
    // 分叉回 ThinkingChanged 之前，运行时应同步恢复为初始配置且不破坏 Fork 单事件契约
    handle.fork(root_id).await?;
    let fork_evt = next_event(&mut rx).await?;
    assert!(matches!(fork_evt, AgentEvent::SessionForked { .. }));
    let snap_after_fork = handle.snapshot().await?;
    assert!(!snap_after_fork.thinking.is_enabled());

    // 重新设置为 High 后关机再 resume，验证未显式指定思考配置时自动延续持久化的 ThinkingChanged
    handle
        .set_thinking(ThinkingConfig::adaptive(ReasoningEffort::High))
        .await?;
    let _ = next_event(&mut rx).await?;
    handle.shutdown().await?;

    let resume_provider = Arc::new(ScriptedProvider::new(vec![text_reply("resumed ok")]));
    let resume_deps = base_deps(
        resume_provider.clone(),
        store.clone(),
        ToolRegistry::new(),
        PolicyEngine::safe_defaults(),
    );
    let (resumed, mut rx2) =
        AgentRuntime::resume(sid, RuntimeConfig::new("mock", "sys", "/tmp"), resume_deps).await?;
    let _ = next_event(&mut rx2).await?;
    resumed.prompt("check resumed thinking").await?;
    let _ = drain_until_turn_done(&mut rx2).await?;

    let resumed_reqs = resume_provider.recorded_requests().await;
    assert_eq!(resumed_reqs.len(), 1);
    assert_eq!(resumed_reqs[0].thinking.effort, Some(ReasoningEffort::High));
    resumed.shutdown().await?;
    Ok(())
}

struct ThinkingGateTool {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Tool for ThinkingGateTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "gate_tool".to_owned(),
            description: "blocks until notified".to_owned(),
            input_schema: json!({"type": "object"}),
            concurrency: ConcurrencySafety::ReadOnlyParallel,
            capability: CapabilityKind::FsRead,
        }
    }

    async fn execute(&self, _ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(ToolOutput::text("released"))
    }
}

// =============================================================================
// Pillar 2 回放测试：中途断流重试、MaxTokens 续写、空回复恢复、无限步数与死循环护栏
// =============================================================================

#[tokio::test]
async fn mid_stream_retry_emits_step_retry_and_recovers_cleanly() -> TestResult {
    let provider = Arc::new(ScriptedProvider::new(vec![
        // 1. 输出部分文本后中途断流（未收到 Done -> StreamCorrupted）
        ScriptedResponse::Events(vec![Ok(ModelStreamEvent::TextDelta(
            "stale half ".to_owned(),
        ))]),
        // 2. 输出部分文本后收到 429 RateLimited（带 Retry-After）
        ScriptedResponse::Events(vec![
            Ok(ModelStreamEvent::TextDelta("stale again ".to_owned())),
            Err(ProviderError::RateLimited {
                retry_after: Some(Duration::from_millis(5)),
                message: "rate limited mid-stream".to_owned(),
            }),
        ]),
        // 3. 第 3 次完整成功
        text_reply("clean final answer"),
    ]));
    let store = Arc::new(InMemoryStore::default());
    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.retry_base_delay = Duration::from_millis(1);
    cfg.max_retry_delay = Duration::from_millis(20);
    cfg.max_provider_retries = 5;

    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            Arc::clone(&store) as Arc<dyn SessionStore>,
            ToolRegistry::new(),
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;

    handle.prompt("test mid-stream retry").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    let retries: Vec<(u32, u32)> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::StepRetry {
                attempt,
                max_attempts,
                ..
            } => Some((*attempt, *max_attempts)),
            _ => None,
        })
        .collect();
    assert_eq!(retries, vec![(1, 5), (2, 5)]);
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));

    // DAG 中仅落盘最终成功的那条 AssistantMessage，不含中途失败的残缺内容
    let persisted = store.entries(&handle.session_id()).await;
    let assistant_msgs: Vec<String> = persisted
        .iter()
        .filter_map(|e| match &e.payload {
            EntryPayload::AssistantMessage { content, .. } => Some(format!("{content:?}")),
            _ => None,
        })
        .collect();
    assert_eq!(assistant_msgs.len(), 1);
    assert!(assistant_msgs[0].contains("clean final answer"));
    assert!(!assistant_msgs[0].contains("stale"));

    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn max_tokens_auto_continues_text_and_notifies_dropped_truncated_tools() -> TestResult {
    // 1. 纯文本触及 MaxTokens -> 自动续写并收敛到 EndTurn
    let provider_text = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::Events(vec![
            Ok(ModelStreamEvent::TextDelta("Part one. ".to_owned())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::MaxTokens,
            }),
        ]),
        text_reply("Part two."),
    ]));
    let (h1, mut rx1) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&provider_text) as Arc<dyn ModelProvider>,
            Arc::new(InMemoryStore::default()),
            ToolRegistry::new(),
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    h1.prompt("write long answer").await?;
    let evts1 = drain_until_turn_done(&mut rx1).await?;
    assert!(matches!(
        evts1.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));
    let reqs1 = provider_text.recorded_requests().await;
    assert_eq!(reqs1.len(), 2);
    assert!(format!("{:?}", reqs1[1].messages).contains("Continue seamlessly"));
    h1.shutdown().await?;

    // 2. 混合“完整工具调用 + 截断工具调用”触发 MaxTokens：执行完整调用并向模型注入截断提醒
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(EchoNamedTool {
        name: "read_ok".to_owned(),
        capability: CapabilityKind::FsRead,
    }))?;
    let ok_id = ToolCallId::new("ok_1")?;
    let cut_id = ToolCallId::new("cut_2")?;
    let provider_mixed = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::Events(vec![
            Ok(ModelStreamEvent::ToolCallStart {
                id: ok_id.clone(),
                name: "read_ok".to_owned(),
            }),
            Ok(ModelStreamEvent::ToolCallArgsDelta {
                id: ok_id.clone(),
                delta: "{}".to_owned(),
            }),
            Ok(ModelStreamEvent::ToolCallEnd { id: ok_id }),
            Ok(ModelStreamEvent::ToolCallStart {
                id: cut_id.clone(),
                name: "edit_file".to_owned(),
            }),
            Ok(ModelStreamEvent::ToolCallArgsDelta {
                id: cut_id,
                delta: "{\"path\":\"big.rs\",\"new_text\":\"trunc".to_owned(),
            }),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::MaxTokens,
            }),
        ]),
        text_reply("retried cleanly"),
    ]));
    let (h2, mut rx2) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&provider_mixed) as Arc<dyn ModelProvider>,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    h2.prompt("run mixed").await?;
    let evts2 = drain_until_turn_done(&mut rx2).await?;
    let finished = extract_tool_finished(&evts2);
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].0, "read_ok");
    let reqs2 = provider_mixed.recorded_requests().await;
    assert_eq!(reqs2.len(), 2);
    let step2_dump = format!("{:?}", reqs2[1].messages);
    assert!(step2_dump.contains("edit_file"));
    assert!(step2_dump.contains("truncated"));
    h2.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn empty_and_thinking_only_end_turn_recovers_without_persisting_empty_message() -> TestResult
{
    let provider = Arc::new(ScriptedProvider::new(vec![
        // 1. 纯空白 EndTurn
        ScriptedResponse::Events(vec![
            Ok(ModelStreamEvent::TextDelta("   \n ".to_owned())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ]),
        // 2. 纯思考无正文 EndTurn
        ScriptedResponse::Events(vec![
            Ok(ModelStreamEvent::ThinkingDelta("silent thought".to_owned())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ]),
        // 3. 恢复为有效回复
        text_reply("recovered visible reply"),
    ]));
    let store = Arc::new(InMemoryStore::default());
    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            Arc::clone(&store) as Arc<dyn SessionStore>,
            ToolRegistry::new(),
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;

    handle.prompt("hello").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));
    assert_eq!(provider.recorded_requests().await.len(), 3);

    // DAG 仅持久化最后一条有效 AssistantMessage，绝不写入前两次空/纯思考消息
    let assistant_count = store
        .entries(&handle.session_id())
        .await
        .iter()
        .filter(|e| matches!(e.payload, EntryPayload::AssistantMessage { .. }))
        .count();
    assert_eq!(assistant_count, 1);

    handle.shutdown().await?;
    Ok(())
}

struct AlwaysFailTool;

#[async_trait]
impl Tool for AlwaysFailTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "failing_tool".to_owned(),
            description: "always fails".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::ReadOnlyParallel,
            capability: CapabilityKind::FsRead,
        }
    }

    async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let code = input["code"].as_str().unwrap_or("E_DEFAULT");
        Err(ToolError::ExecutionFailed {
            message: format!("boom:{code}"),
        })
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn unlimited_steps_allows_deep_work_while_doom_loop_and_error_streak_break_cleanly()
-> TestResult {
    // 1. 默认无步数上限（None）：40 步健康工作全部顺利完成，不受旧 32 步天花板拦截
    let mut ok_reg = ToolRegistry::new();
    ok_reg.register(Arc::new(EchoNamedTool {
        name: "step_tool".to_owned(),
        capability: CapabilityKind::Pure,
    }))?;
    let mut deep_steps = Vec::new();
    for i in 0..40 {
        deep_steps.push(tool_call_events(vec![(
            &format!("s{i}"),
            "step_tool",
            json!({"i": i}),
        )])?);
    }
    deep_steps.push(text_reply("finished 40 steps"));
    let deep_provider = Arc::new(ScriptedProvider::new(deep_steps));
    let (h_deep, mut rx_deep) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&deep_provider) as Arc<dyn ModelProvider>,
            Arc::new(InMemoryStore::default()),
            ok_reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    h_deep.prompt("run 40 productive steps").await?;
    let deep_evts = drain_until_turn_done(&mut rx_deep).await?;
    assert!(matches!(
        deep_evts.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));
    assert_eq!(deep_provider.recorded_requests().await.len(), 41);
    h_deep.shutdown().await?;

    // 2. Doom-Loop：相同失败调用第 3 次注入策略变更提醒，第 5 次干净熔断
    let mut doom_reg = ToolRegistry::new();
    doom_reg.register(Arc::new(AlwaysFailTool))?;
    let doom_steps = (1..=6)
        .map(|i| {
            tool_call_events(vec![(
                &format!("d{i}"),
                "failing_tool",
                json!({"path": "same.rs", "code": "ENOENT"}),
            )])
        })
        .collect::<TestResult<Vec<_>>>()?;
    let doom_provider = Arc::new(ScriptedProvider::new(doom_steps));
    let (h_doom, mut rx_doom) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&doom_provider) as Arc<dyn ModelProvider>,
            Arc::new(InMemoryStore::default()),
            doom_reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    h_doom.prompt("trigger doom loop").await?;
    let doom_evts = drain_until_turn_done(&mut rx_doom).await?;
    assert!(matches!(
        doom_evts.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));
    // 在第 5 步后即刻熔断（不会发起第 6 次请求），且第 4 步请求携带第 3 次触发的 Loop warning
    let doom_reqs = doom_provider.recorded_requests().await;
    assert_eq!(doom_reqs.len(), 5);
    assert!(format!("{:?}", doom_reqs[3].messages).contains("Loop warning"));
    let doom_text: String = doom_evts
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ModelTextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert!(doom_text.contains("failed 5 times"));
    h_doom.shutdown().await?;

    // 3. Consecutive Error-Streak：连续 8 步不同入参工具全失败 -> 干净熔断
    let mut streak_reg = ToolRegistry::new();
    streak_reg.register(Arc::new(AlwaysFailTool))?;
    let streak_steps = (1..=10)
        .map(|i| {
            tool_call_events(vec![(
                &format!("e{i}"),
                "failing_tool",
                json!({"attempt": i, "code": format!("ERR_{i}")}),
            )])
        })
        .collect::<TestResult<Vec<_>>>()?;
    let streak_provider = Arc::new(ScriptedProvider::new(streak_steps));
    let (h_streak, mut rx_streak) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&streak_provider) as Arc<dyn ModelProvider>,
            Arc::new(InMemoryStore::default()),
            streak_reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    h_streak.prompt("trigger error streak").await?;
    let streak_evts = drain_until_turn_done(&mut rx_streak).await?;
    assert!(matches!(
        streak_evts.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));
    assert_eq!(streak_provider.recorded_requests().await.len(), 8);
    let streak_text: String = streak_evts
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ModelTextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert!(streak_text.contains("8 consecutive tool steps"));
    h_streak.shutdown().await?;

    Ok(())
}

#[tokio::test]
async fn max_steps_countdown_and_synthesis_overflow_recovery_work_cleanly() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(EchoNamedTool {
        name: "echo".to_owned(),
        capability: CapabilityKind::Pure,
    }))?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("c1", "echo", json!({}))])?,
        tool_call_events(vec![("c2", "echo", json!({}))])?,
        // 总结步首次触发 ContextOverflow，经自动压缩后重试成功
        ScriptedResponse::Fail(ProviderError::ContextOverflow {
            prompt_tokens: Some(250_000),
            limit: Some(200_000),
            message: "overflow during synthesis".to_owned(),
        }),
        text_reply("Synthesized after overflow recovery."),
    ]));
    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.max_turn_steps = Some(2);
    cfg.synthesize_on_max_steps = true;

    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;

    handle.prompt("bounded work").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::MaxSteps,
            ..
        })
    ));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ContextCompacted { .. }))
    );

    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 4);
    // 剩余步数 <= 3 时在尾部用户消息附带倒计时提示
    assert!(format!("{:?}", reqs[0].messages).contains("2 step(s) remaining"));
    assert!(format!("{:?}", reqs[1].messages).contains("1 step(s) remaining"));
    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn stream_corrupted_fails_immediately_without_retry_while_stream_interrupted_retries()
-> TestResult {
    // 1. 确定性协议错误（未闭合 ToolCall + 非 ToolUse 结束）-> StreamCorrupted 绝不重试，第 1 次即失败
    let corrupted_provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::Events(vec![
            Ok(ModelStreamEvent::ToolCallStart {
                id: ToolCallId::new("broken_1")?,
                name: "read_file".to_owned(),
            }),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ]),
        // 若发生重试才会消费此条
        text_reply("must not be reached"),
    ]));
    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.retry_base_delay = Duration::from_millis(1);
    cfg.max_provider_retries = 3;

    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            Arc::clone(&corrupted_provider) as Arc<dyn ModelProvider>,
            Arc::new(InMemoryStore::default()),
            ToolRegistry::new(),
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    handle.prompt("trigger corrupted stream").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::Failed,
            ..
        })
    ));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::StepRetry { .. }))
    );
    assert_eq!(corrupted_provider.recorded_requests().await.len(), 1);
    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn max_tokens_mixed_valid_and_dropped_tools_emits_dropped_event_and_respects_continuation_cap()
-> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(EchoNamedTool {
        name: "read_ok".to_owned(),
        capability: CapabilityKind::FsRead,
    }))?;

    let mk_mixed = |idx: usize| -> TestResult<ScriptedResponse> {
        let ok_id = ToolCallId::new(format!("ok_{idx}"))?;
        let cut_id = ToolCallId::new(format!("cut_{idx}"))?;
        Ok(ScriptedResponse::Events(vec![
            Ok(ModelStreamEvent::ToolCallStart {
                id: ok_id.clone(),
                name: "read_ok".to_owned(),
            }),
            Ok(ModelStreamEvent::ToolCallArgsDelta {
                id: ok_id.clone(),
                delta: format!("{{\"i\":{idx}}}"),
            }),
            Ok(ModelStreamEvent::ToolCallEnd { id: ok_id }),
            Ok(ModelStreamEvent::ToolCallStart {
                id: cut_id.clone(),
                name: "edit_file".to_owned(),
            }),
            Ok(ModelStreamEvent::ToolCallArgsDelta {
                id: cut_id,
                delta: "{\"path\":\"big.rs\",\"new_text\":\"trunc".to_owned(),
            }),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::MaxTokens,
            }),
        ]))
    };

    // max_token_continuations = 1 -> 第 1 次混合截断继续，第 2 次超限后执行完合法工具即进入总结收敛，绝不死循环
    let provider = Arc::new(ScriptedProvider::new(vec![
        mk_mixed(1)?,
        mk_mixed(2)?,
        text_reply("synthesized after truncation cap"),
    ]));
    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.max_token_continuations = 1;
    cfg.synthesize_on_max_steps = true;

    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    handle.prompt("mixed max tokens loop").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    let dropped_ids: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ModelToolCallDropped { call_id, .. } => Some(call_id.as_str().to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(dropped_ids, vec!["cut_1".to_owned(), "cut_2".to_owned()]);
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::MaxTokens,
            ..
        })
    ));
    assert_eq!(provider.recorded_requests().await.len(), 3);
    handle.shutdown().await?;
    Ok(())
}

struct HangingMidStreamProvider {
    call_idx: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl ModelProvider for HangingMidStreamProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    async fn stream(
        &self,
        _request: ModelRequest,
    ) -> Result<
        medal_core::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
        ProviderError,
    > {
        use futures::StreamExt as _;

        let idx = self
            .call_idx
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if idx == 0 {
            let s = futures::stream::once(async {
                Ok(ModelStreamEvent::TextDelta("aborted half ".to_owned()))
            })
            .chain(futures::stream::pending());
            Ok(Box::pin(s))
        } else {
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta(
                    "clean timeout synthesis".to_owned(),
                )),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])))
        }
    }
}

#[tokio::test]
async fn mid_stream_turn_duration_timeout_emits_model_step_reset_before_synthesis() -> TestResult {
    let provider = Arc::new(HangingMidStreamProvider {
        call_idx: std::sync::atomic::AtomicUsize::new(0),
    });
    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.max_turn_duration = Some(Duration::from_millis(50));
    cfg.synthesize_on_max_steps = true;

    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            provider,
            Arc::new(InMemoryStore::default()),
            ToolRegistry::new(),
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    handle.prompt("hang mid stream").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    let reset_pos = events
        .iter()
        .position(|e| matches!(e, AgentEvent::ModelStepReset { .. }))
        .expect("must emit ModelStepReset on mid-stream timeout");
    let synth_pos = events
        .iter()
        .position(|e| matches!(e, AgentEvent::ModelTextDelta { delta, .. } if delta.contains("clean timeout synthesis")))
        .expect("must emit synthesis text after reset");
    assert!(
        reset_pos < synth_pos,
        "ModelStepReset must precede synthesis deltas"
    );
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::MaxSteps,
            ..
        })
    ));
    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn empty_recovery_exhaustion_persists_valid_turn_and_caps_total_empty_recoveries()
-> TestResult {
    let store = Arc::new(InMemoryStore::default());
    // 连续 3 次空回复：前 2 次恢复不落盘，第 3 次耗尽时落盘兜底文本（绝不静默丢失助手消息）
    let empty = || {
        ScriptedResponse::Events(vec![
            Ok(ModelStreamEvent::TextDelta("   ".to_owned())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ])
    };
    let provider = Arc::new(ScriptedProvider::new(vec![empty(), empty(), empty()]));
    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            Arc::clone(&store) as Arc<dyn SessionStore>,
            ToolRegistry::new(),
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;

    handle.prompt("hello").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));
    assert_eq!(provider.recorded_requests().await.len(), 3);

    let persisted_asst: Vec<_> = store
        .entries(&handle.session_id())
        .await
        .into_iter()
        .filter_map(|e| match e.payload {
            EntryPayload::AssistantMessage { content, .. } => Some(content),
            _ => None,
        })
        .collect();
    assert_eq!(persisted_asst.len(), 1);
    assert!(format!("{:?}", persisted_asst[0]).contains("empty response"));
    handle.shutdown().await?;
    Ok(())
}

struct CountingMutTool {
    executed: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for CountingMutTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "counting_mut".to_owned(),
            description: "mutating tool counting invocations".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::FsWrite,
        }
    }

    async fn execute(&self, _ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        self.executed.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::text("mutated"))
    }
}

struct DelayedToolCallProvider {
    delay: Duration,
    called: AtomicBool,
}

#[async_trait]
impl ModelProvider for DelayedToolCallProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    async fn stream(
        &self,
        _request: ModelRequest,
    ) -> Result<
        medal_core::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
        ProviderError,
    > {
        use futures::StreamExt as _;

        if self.called.swap(true, Ordering::SeqCst) {
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta("budget done".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])))
        } else {
            let d = self.delay;
            let call_id =
                ToolCallId::new("late_mut").map_err(|e| ProviderError::InvalidRequest {
                    message: e.to_string(),
                })?;
            let call_id_end = call_id.clone();
            let s = futures::stream::once(async move {
                tokio::time::sleep(d).await;
                Ok(ModelStreamEvent::ToolCallStart {
                    id: call_id,
                    name: "counting_mut".to_owned(),
                })
            })
            .chain(futures::stream::iter(vec![
                Ok(ModelStreamEvent::ToolCallEnd { id: call_id_end }),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::ToolUse,
                }),
            ]));
            Ok(Box::pin(s))
        }
    }
}

#[tokio::test]
async fn zero_remaining_tool_duration_never_executes_mutating_tool() -> TestResult {
    let executed = Arc::new(AtomicUsize::new(0));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(CountingMutTool {
        executed: Arc::clone(&executed),
    }))?;

    let provider = Arc::new(DelayedToolCallProvider {
        delay: Duration::from_millis(60),
        called: AtomicBool::new(false),
    });
    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.max_turn_duration = Some(Duration::from_millis(40));
    cfg.synthesize_on_max_steps = true;

    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            provider,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::safe_defaults().with_mode(PolicyMode::BypassApprovals),
        ),
    )
    .await?;
    handle.prompt("do not mutate after deadline").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    assert_eq!(
        executed.load(Ordering::SeqCst),
        0,
        "mutating tool must never run once turn duration budget is exhausted"
    );
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::MaxSteps,
            ..
        })
    ));
    handle.shutdown().await?;
    Ok(())
}
