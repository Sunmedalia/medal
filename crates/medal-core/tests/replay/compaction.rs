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
async fn context_overflow_auto_compaction_and_retry() -> TestResult {
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::Fail(ProviderError::ContextOverflow {
            prompt_tokens: Some(210_000),
            limit: Some(200_000),
            message: "prompt too long".to_owned(),
        }),
        text_reply("recovered after compaction"),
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

    handle.prompt("giant request").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ContextCompacted { .. }))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        }
    )));

    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 2);
    assert!(format!("{:?}", reqs[1].messages).contains("Conversation Summary"));

    let entries = store.entries(&handle.session_id()).await;
    assert!(
        entries
            .iter()
            .any(|e| matches!(e.payload, EntryPayload::CompactionCheckpoint { .. }))
    );

    handle.shutdown().await?;
    Ok(())
}

// =============================================================================
// 测试 6：Pre/Post Hooks 改参、阻断、脱敏与多字节 UTF-8 截断落盘
// =============================================================================

struct SlowCancelCompactor {
    started: Arc<Notify>,
    saw_cancel: Arc<AtomicBool>,
}

#[async_trait]
impl CompactionStrategy for SlowCancelCompactor {
    async fn compact(
        &self,
        _request: CompactionRequest,
        cancel: CancellationToken,
    ) -> Result<CompactionResult, CoreError> {
        self.started.notify_one();
        cancel.cancelled().await;
        self.saw_cancel.store(true, Ordering::SeqCst);
        Err(CoreError::Cancelled)
    }
}

#[tokio::test]
async fn manual_compact_empty_branch_emits_error_and_in_flight_compact_is_cancellable() -> TestResult
{
    let started = Arc::new(Notify::new());
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let mut deps = base_deps(
        Arc::new(ScriptedProvider::new(vec![text_reply("ok")])),
        Arc::new(InMemoryStore::default()),
        ToolRegistry::new(),
        PolicyEngine::safe_defaults(),
    );
    deps.compactor = Arc::new(SlowCancelCompactor {
        started: Arc::clone(&started),
        saw_cancel: Arc::clone(&saw_cancel),
    });

    let (handle, mut rx) =
        AgentRuntime::spawn_new(RuntimeConfig::new("mock", "sys", "/tmp"), deps).await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::SessionReady { .. }
    ));

    // 空分支手动 /compact 立即返回 InvalidState 错误，不挂起超时
    handle.compact(None).await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::Error {
            code: ErrorCode::InvalidState,
            ..
        }
    ));

    // 有消息后启动异步压缩并在运行中 Cancel
    handle.prompt("hello").await?;
    drain_until_turn_done(&mut rx).await?;

    handle.compact(Some("focus".to_owned())).await?;
    tokio::time::timeout(Duration::from_secs(2), started.notified()).await?;
    handle.cancel().await?;

    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::Error {
            code: ErrorCode::Cancelled,
            ..
        }
    ));
    assert!(saw_cancel.load(Ordering::SeqCst));

    handle.shutdown().await?;
    Ok(())
}

struct RecordingCompactor {
    calls: Mutex<Vec<Vec<SessionEntry>>>,
}

#[async_trait]
impl CompactionStrategy for RecordingCompactor {
    async fn compact(
        &self,
        request: CompactionRequest,
        cancel: CancellationToken,
    ) -> Result<CompactionResult, CoreError> {
        self.calls.lock().await.push(request.entries.clone());
        DeterministicCompactor.compact(request, cancel).await
    }
}

#[tokio::test]
async fn proactive_compaction_preserves_latest_turn_and_second_compaction_keeps_sliding_tail()
-> TestResult {
    let recorder = Arc::new(RecordingCompactor {
        calls: Mutex::new(Vec::new()),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_reply("answer_one"),
        text_reply("answer_two"),
        text_reply("answer_three"),
        text_reply("answer_four"),
    ]));
    let store = Arc::new(InMemoryStore::default());

    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.budget = ContextBudget {
        context_window: 240,
        reserve_output_tokens: 40,
        compaction_threshold_percent: 40, // trigger = 80 tokens
        max_compaction_trigger_tokens: None,
    };

    let mut deps = base_deps(
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        Arc::clone(&store) as Arc<dyn SessionStore>,
        ToolRegistry::new(),
        PolicyEngine::safe_defaults(),
    );
    deps.compactor = Arc::clone(&recorder) as Arc<dyn CompactionStrategy>;

    let (handle, mut rx) = AgentRuntime::spawn_new(cfg, deps).await?;

    let short_pad = "word ".repeat(6);
    handle.prompt(format!("turn1 {short_pad}")).await?;
    drain_until_turn_done(&mut rx).await?;

    handle.prompt(format!("turn2 {short_pad}")).await?;
    drain_until_turn_done(&mut rx).await?;

    let medium_pad = "word ".repeat(12);
    handle
        .prompt(format!("turn3_latest_question {medium_pad}"))
        .await?;
    drain_until_turn_done(&mut rx).await?;

    let large_pad = "extra ".repeat(35);
    handle.prompt(format!("turn4_followup {large_pad}")).await?;
    drain_until_turn_done(&mut rx).await?;

    let reqs = provider.recorded_requests().await;
    // 第 3 轮请求前触发第 1 次主动压缩，但保留最新一轮提问不被压没
    let req3_msgs = format!("{:?}", reqs[2].messages);
    assert!(req3_msgs.contains("Conversation Summary"));
    assert!(req3_msgs.contains("turn3_latest_question"));

    // 第 4 轮触发第 2 次主动压缩，必须把上次检查点 + 上次保留的尾部一起传入 compactor
    let recorded_calls = recorder.calls.lock().await;
    assert_eq!(recorded_calls.len(), 2);
    let second_call_dump = format!("{:?}", recorded_calls[1]);
    assert!(second_call_dump.contains("CompactionCheckpoint"));
    assert!(second_call_dump.contains("turn3_latest_question"));

    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn proactive_compaction_never_consumes_the_only_turn_or_its_tool_steps() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(VerboseTool))?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("read", "verbose_tool", json!({}))])?,
        text_reply("done"),
    ]));
    let deps = base_deps(
        provider.clone(),
        Arc::new(InMemoryStore::default()),
        reg,
        PolicyEngine::safe_defaults(),
    );
    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.budget.max_compaction_trigger_tokens = Some(100);
    let (handle, mut rx) = AgentRuntime::spawn_new(cfg, deps).await?;
    let prompt = format!("{} CURRENT_TASK", "word ".repeat(100));
    handle.prompt(prompt.clone()).await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::ContextCompacted { .. }))
    );
    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 2);
    for req in reqs {
        assert_eq!(req.messages[0].content, vec![ContentBlock::text(&prompt)]);
    }
    handle.shutdown().await?;
    Ok(())
}

struct SizedPayloadTool {
    name: &'static str,
    bytes: usize,
}

#[async_trait]
impl Tool for SizedPayloadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.to_owned(),
            description: "returns predictable sized output".to_owned(),
            input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            concurrency: ConcurrencySafety::ReadOnlyParallel,
            capability: CapabilityKind::FsRead,
        }
    }

    async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let tag = input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let unit = format!("[{tag}:payload] ");
        let repeats = (self.bytes / unit.len()).max(1);
        Ok(ToolOutput::text(unit.repeat(repeats)))
    }
}

struct CountingCompactor {
    calls: Arc<AtomicUsize>,
    saw_cache_prefix: Arc<AtomicBool>,
}

#[async_trait]
impl CompactionStrategy for CountingCompactor {
    async fn compact(
        &self,
        request: CompactionRequest,
        cancel: CancellationToken,
    ) -> Result<CompactionResult, CoreError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if request.cached_prefix.is_some() {
            self.saw_cache_prefix.store(true, Ordering::SeqCst);
        }
        let mut res = DeterministicCompactor.compact(request, cancel).await?;
        res.usage = TokenUsage {
            input_tokens: 30,
            output_tokens: 12,
            cache_read_tokens: 100,
            cache_write_tokens: 0,
        };
        Ok(res)
    }
}

#[tokio::test]
async fn micro_compaction_prunes_stale_tool_results_and_avoids_llm_compaction() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(SizedPayloadTool {
        name: "read_large",
        bytes: 6_000, // ~1500 tokens each
    }))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("c1", "read_large", json!({"path": "step1.rs"}))])?,
        tool_call_events(vec![("c2", "read_large", json!({"path": "step2.rs"}))])?,
        tool_call_events(vec![("c3", "read_large", json!({"path": "step3.rs"}))])?,
        text_reply("all inspected"),
    ]));
    let compact_calls = Arc::new(AtomicUsize::new(0));
    let saw_prefix = Arc::new(AtomicBool::new(false));
    let mut deps = base_deps(
        provider.clone(),
        Arc::new(InMemoryStore::default()),
        reg,
        PolicyEngine::safe_defaults(),
    );
    deps.compactor = Arc::new(CountingCompactor {
        calls: Arc::clone(&compact_calls),
        saw_cache_prefix: Arc::clone(&saw_prefix),
    });

    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    // 3 * ~1500 = ~4500 tokens 越过 4000 触发线；折叠 step1 后降至 ~3100 < 4000，无需 LLM 压缩
    cfg.budget = ContextBudget {
        context_window: 20_000,
        reserve_output_tokens: 1_000,
        compaction_threshold_percent: 80,
        max_compaction_trigger_tokens: Some(4_000),
    };

    let (handle, mut rx) = AgentRuntime::spawn_new(cfg, deps).await?;
    handle.prompt("inspect 3 big files").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::ContextPruned {
                pruned_count: 1,
                ..
            }
        )),
        "expected ContextPruned event, got: {events:?}"
    );
    assert_eq!(compact_calls.load(Ordering::SeqCst), 0);

    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 4);
    let final_req_dump = format!("{:?}", reqs[3].messages);
    assert!(final_req_dump.contains("Tool result cleared to save context: read_large(step1.rs)"));
    assert!(final_req_dump.contains("[step2.rs:payload]"));
    assert!(final_req_dump.contains("[step3.rs:payload]"));

    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn long_single_turn_triggers_intra_turn_proactive_compaction_preserving_recent_two_steps()
-> TestResult {
    let mut reg = ToolRegistry::new();
    // 每个输出 900B (< 2048B 微压缩门槛)，迫使第 4 步走长单轮主动压缩路径
    reg.register(Arc::new(SizedPayloadTool {
        name: "read_medium",
        bytes: 900,
    }))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("m1", "read_medium", json!({"path": "s1.rs"}))])?,
        tool_call_events(vec![("m2", "read_medium", json!({"path": "s2.rs"}))])?,
        tool_call_events(vec![("m3", "read_medium", json!({"path": "s3.rs"}))])?,
        text_reply("finished long single turn"),
    ]));
    let compact_calls = Arc::new(AtomicUsize::new(0));
    let saw_prefix = Arc::new(AtomicBool::new(false));
    let mut deps = base_deps(
        provider.clone(),
        Arc::new(InMemoryStore::default()),
        reg,
        PolicyEngine::safe_defaults(),
    );
    deps.compactor = Arc::new(CountingCompactor {
        calls: Arc::clone(&compact_calls),
        saw_cache_prefix: Arc::clone(&saw_prefix),
    });

    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.budget = ContextBudget {
        context_window: 10_000,
        reserve_output_tokens: 1_000,
        compaction_threshold_percent: 80,
        max_compaction_trigger_tokens: Some(600),
    };

    let (handle, mut rx) = AgentRuntime::spawn_new(cfg, deps).await?;
    handle.prompt("long turn 1 task").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    assert_eq!(compact_calls.load(Ordering::SeqCst), 1);
    assert!(saw_prefix.load(Ordering::SeqCst));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ContextCompacted { .. }))
    );
    // 验证压缩消耗的 usage 已累加到 TurnCompleted 与 SessionState.cumulative_usage
    let turn_usage = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::TurnCompleted { usage, .. } => Some(*usage),
            _ => None,
        })
        .ok_or("missing TurnCompleted")?;
    assert!(turn_usage.cache_read_tokens >= 100);
    let snap = handle.snapshot().await?;
    assert!(snap.cumulative_usage.cache_read_tokens >= 100);

    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 4);
    let step4_dump = format!("{:?}", reqs[3].messages);
    assert!(step4_dump.contains("Conversation Summary"));
    assert!(step4_dump.contains("[s2.rs:payload]"));
    assert!(step4_dump.contains("[s3.rs:payload]"));

    handle.shutdown().await?;
    Ok(())
}

struct FailingCompactor;

#[async_trait]
impl CompactionStrategy for FailingCompactor {
    async fn compact(
        &self,
        _request: CompactionRequest,
        _cancel: CancellationToken,
    ) -> Result<CompactionResult, CoreError> {
        Err(CoreError::Provider(ProviderError::ContextOverflow {
            prompt_tokens: None,
            limit: None,
            message: "summarizer also overflowed".to_owned(),
        }))
    }
}

#[tokio::test]
async fn emergency_overflow_falls_back_to_deterministic_compactor_on_compactor_failure()
-> TestResult {
    let provider = Arc::new(ScriptedProvider::new(vec![
        ScriptedResponse::Fail(ProviderError::ContextOverflow {
            prompt_tokens: None,
            limit: None,
            message: "context exceeded".to_owned(),
        }),
        text_reply("recovered cleanly"),
    ]));
    let mut deps = base_deps(
        provider.clone(),
        Arc::new(InMemoryStore::default()),
        ToolRegistry::new(),
        PolicyEngine::safe_defaults(),
    );
    deps.compactor = Arc::new(FailingCompactor);

    let (handle, mut rx) =
        AgentRuntime::spawn_new(RuntimeConfig::new("mock", "sys", "/tmp"), deps).await?;
    handle.prompt("huge prompt").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ContextCompacted { .. }))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        }
    )));

    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn long_single_turn_supports_repeated_intra_turn_proactive_compactions() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(SizedPayloadTool {
        name: "read_medium",
        bytes: 900,
    }))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("m1", "read_medium", json!({"path": "s1.rs"}))])?,
        tool_call_events(vec![("m2", "read_medium", json!({"path": "s2.rs"}))])?,
        tool_call_events(vec![("m3", "read_medium", json!({"path": "s3.rs"}))])?,
        tool_call_events(vec![("m4", "read_medium", json!({"path": "s4.rs"}))])?,
        text_reply("completed after 2 intra-turn compactions"),
    ]));
    let compact_calls = Arc::new(AtomicUsize::new(0));
    let saw_prefix = Arc::new(AtomicBool::new(false));
    let mut deps = base_deps(
        provider.clone(),
        Arc::new(InMemoryStore::default()),
        reg,
        PolicyEngine::safe_defaults(),
    );
    deps.compactor = Arc::new(CountingCompactor {
        calls: Arc::clone(&compact_calls),
        saw_cache_prefix: Arc::clone(&saw_prefix),
    });

    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.budget = ContextBudget {
        context_window: 10_000,
        reserve_output_tokens: 1_000,
        compaction_threshold_percent: 80,
        max_compaction_trigger_tokens: Some(600),
    };

    let (handle, mut rx) = AgentRuntime::spawn_new(cfg, deps).await?;
    handle.prompt("very long turn").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    // 第 4 步压缩 m1（覆盖 turn_start），第 5 步在 turn_start 已被覆盖的情况下仍需能继续压缩 m2
    assert!(
        compact_calls.load(Ordering::SeqCst) >= 2,
        "expected >= 2 intra-turn proactive compactions, got {}",
        compact_calls.load(Ordering::SeqCst)
    );
    let compacted_events = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::ContextCompacted { .. }))
        .count();
    assert!(compacted_events >= 2);
    handle.shutdown().await?;
    Ok(())
}

// =============================================================================
// Phase 3 回归测试：并行只读子代理/路由/汇总/MaxSteps 收口、Todo DAG、AskUser
// =============================================================================

#[tokio::test]
async fn reactive_overflow_prunes_oversized_latest_tool_batch_before_full_compaction() -> TestResult
{
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(SizedPayloadTool {
        name: "huge_read",
        bytes: 8_000,
    }))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("r1", "huge_read", json!({"path": "giant.rs"}))])?,
        // 首轮无前置历史：OverflowPreserveTail 返回 None，直接进入阶段 2 应急裁剪最新 ToolResults（发射 ContextPruned），随后重试成功
        ScriptedResponse::Fail(ProviderError::ContextOverflow {
            prompt_tokens: Some(250_000),
            limit: Some(200_000),
            message: "latest tool batch oversized".to_owned(),
        }),
        text_reply("recovered after pruning latest tool batch"),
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

    handle.prompt("read giant file").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::ContextPruned {
                pruned_count: 1,
                ..
            }
        )),
        "expected emergency ContextPruned event before Full compaction, got: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, AgentEvent::ContextCompacted { .. })),
        "should recover via emergency tail prune without destructive Full compaction: {events:?}"
    );
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));

    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 3);
    let recovered_dump = format!("{:?}", reqs[2].messages);
    assert!(recovered_dump.contains("read giant file"));
    assert!(recovered_dump.contains("Tool result cleared to save context: huge_read(giant.rs)"));
    handle.shutdown().await?;
    Ok(())
}
