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
        let (handle, mut rx) = AgentRuntime::spawn_new(
            RuntimeConfig::new("mock", "sys", "/tmp"),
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
    cfg.max_turn_steps = 2;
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
    assert!(events.iter().any(|e| matches!(e, AgentEvent::Error { message, .. } if message.contains("private hook diagnostics"))));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::Failed,
            ..
        })
    ));
    handle.prompt("continue").await?;
    drain_until_turn_done(&mut rx).await?;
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
