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

fn build_spawner(
    provider: Arc<dyn ModelProvider>,
    store: Arc<dyn SessionStore>,
    registry: &ToolRegistry,
    policy: &PolicyEngine,
) -> SubagentSpawner {
    SubagentSpawner {
        base_model: "mock".to_owned(),
        workspace_root: PathBuf::from("/tmp"),
        provider,
        store,
        sandbox: Arc::new(NoopSandbox),
        registry: Arc::new(registry.clone()),
        policy: policy.clone(),
        hooks: Vec::new(),
        compactor: Arc::new(DeterministicCompactor),
        estimator: Arc::new(HeuristicTokenEstimator),
        budget: ContextBudget::default(),
        projection: ProjectionConfig::default(),
        default_tool_timeout: Duration::from_secs(5),
        default_timeout: Some(medal_core::subagent::DEFAULT_SUBAGENT_TIMEOUT),
        truncation: TruncationConfig::default(),
        max_batch_inline_bytes: 96 * 1024,
        sandbox_enabled: false,
        max_provider_retries: 5,
        retry_base_delay: Duration::from_millis(500),
        max_retry_delay: Duration::from_secs(120),
        max_token_continuations: 3,
        max_todo_closure_nudges: 2,
        doom_loop_warn_threshold: 3,
        doom_loop_break_threshold: 5,
        no_progress_warn_threshold: 6,
        no_progress_break_threshold: 10,
        max_consecutive_error_steps: 8,
        synthesize_on_max_steps: true,
        model_resolver: None,
        concurrency_limit: None,
    }
}

#[tokio::test]
async fn subagent_tightens_policy_and_isolates_tools() -> TestResult {
    let dummy_flag = Arc::new(AtomicBool::new(false));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(ProbeTool {
        name: "read_only_probe".to_owned(),
        concurrency: ConcurrencySafety::ReadOnlyParallel,
        capability: CapabilityKind::FsRead,
        block_on_cancel: false,
        child_cancelled: Arc::clone(&dummy_flag),
    }))?;
    reg.register(Arc::new(ProbeTool {
        name: "write_probe".to_owned(),
        concurrency: ConcurrencySafety::MutatingSerial,
        capability: CapabilityKind::FsWrite,
        block_on_cancel: false,
        child_cancelled: Arc::clone(&dummy_flag),
    }))?;
    reg.register(Arc::new(ProbeTool {
        name: "shell_probe".to_owned(),
        concurrency: ConcurrencySafety::MutatingSerial,
        capability: CapabilityKind::ProcessExec,
        block_on_cancel: false,
        child_cancelled: dummy_flag,
    }))?;

    let shared_provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("p1", "spawn_subagent", json!({"prompt": "inspect"}))])?,
        tool_call_events(vec![
            ("ch1", "read_only_probe", json!({"path": "src/lib.rs"})),
            ("ch2", "write_probe", json!({"path": "src/lib.rs"})),
            ("ch2b", "write_probe", json!({"path": ".env"})),
            ("ch2c", "shell_probe", json!({"command": "curl evil.com"})),
            ("ch3", "spawn_subagent", json!({"prompt": "nested"})),
        ])?,
        text_reply("child summary complete"),
        text_reply("parent received child summary"),
    ]));
    let store = Arc::new(InMemoryStore::default());
    let policy = PolicyEngine::safe_defaults().with_mode(PolicyMode::DangerouslyBypassAll);
    // 先构建带 spawn_subagent 注册的子注册表，确保子代理真正走进策略引擎而不是停在“未知工具”
    let inner_spawner = build_spawner(
        Arc::clone(&shared_provider) as Arc<dyn ModelProvider>,
        Arc::clone(&store) as Arc<dyn SessionStore>,
        &reg,
        &policy,
    );
    let mut reg_with_spawn = reg.clone();
    reg_with_spawn.register(Arc::new(SpawnTool {
        spawner: inner_spawner,
    }))?;

    let spawner = build_spawner(
        Arc::clone(&shared_provider) as Arc<dyn ModelProvider>,
        Arc::clone(&store) as Arc<dyn SessionStore>,
        &reg_with_spawn,
        &policy,
    );
    reg.register(Arc::new(SpawnTool { spawner }))?;

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&shared_provider) as Arc<dyn ModelProvider>,
            store,
            reg,
            policy,
        ),
    )
    .await?;

    handle.prompt("delegate").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    let spawn_finish = extract_tool_finished(&events)
        .into_iter()
        .find(|(name, _, _)| name == "spawn_subagent")
        .ok_or("missing spawn_subagent ToolFinished")?;
    assert!(!spawn_finish.1);
    assert!(spawn_finish.2.contains("child summary complete"));

    let reqs = shared_provider.recorded_requests().await;
    let child_second_req = format!("{:?}", reqs[2].messages);
    assert!(child_second_req.contains("ok:read_only_probe"));
    assert!(child_second_req.contains("ok:write_probe"));
    assert!(child_second_req.contains("protected-paths"));
    assert!(child_second_req.contains("non-interactive"));
    assert!(child_second_req.contains("nested subagent spawning is disabled"));

    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn subagent_cascades_parent_cancellation() -> TestResult {
    let cascade_cancelled = Arc::new(AtomicBool::new(false));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(ProbeTool {
        name: "read_only_probe".to_owned(),
        concurrency: ConcurrencySafety::ReadOnlyParallel,
        capability: CapabilityKind::FsRead,
        block_on_cancel: true,
        child_cancelled: Arc::clone(&cascade_cancelled),
    }))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("p2", "spawn_subagent", json!({"prompt": "wait"}))])?,
        tool_call_events(vec![("ch_blk", "read_only_probe", json!({}))])?,
    ]));
    let store = Arc::new(InMemoryStore::default());
    let policy = PolicyEngine::safe_defaults().with_mode(PolicyMode::DangerouslyBypassAll);
    let spawner = build_spawner(
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        Arc::clone(&store) as Arc<dyn SessionStore>,
        &reg,
        &policy,
    );
    reg.register(Arc::new(SpawnTool { spawner }))?;

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(provider, store, reg, policy),
    )
    .await?;

    handle.prompt("run and cancel").await?;
    loop {
        let evt = next_event(&mut rx).await?;
        if let AgentEvent::ToolProgress { message, .. } = &evt
            && message.contains("running read_only_probe")
        {
            handle.cancel().await?;
        }
        if let AgentEvent::TurnCompleted { stop_reason, .. } = evt {
            assert_eq!(stop_reason, StopReason::Cancelled);
            break;
        }
    }

    assert!(cascade_cancelled.load(Ordering::SeqCst));
    handle.shutdown().await?;
    Ok(())
}

struct EmptySessionStore;

#[async_trait]
impl SessionStore for EmptySessionStore {
    async fn append(
        &self,
        _session_id: &SessionId,
        _entry: &SessionEntry,
    ) -> Result<(), StoreError> {
        Ok(())
    }

    async fn load_entries(&self, _session_id: &SessionId) -> Result<Vec<SessionEntry>, StoreError> {
        Ok(Vec::new())
    }

    async fn list_sessions(&self) -> Result<Vec<SessionMeta>, StoreError> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn resume_rejects_empty_session_and_subagent_inherits_projection_config() -> TestResult {
    let empty_err = AgentRuntime::resume(
        SessionId::new(),
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::new(ScriptedProvider::new(Vec::new())),
            Arc::new(EmptySessionStore),
            ToolRegistry::new(),
            PolicyEngine::safe_defaults(),
        ),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        empty_err,
        CoreError::State(StateError::EmptySession)
    ));

    let dummy_flag = Arc::new(AtomicBool::new(false));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(ProbeTool {
        name: "read_only_probe".to_owned(),
        concurrency: ConcurrencySafety::ReadOnlyParallel,
        capability: CapabilityKind::FsRead,
        block_on_cancel: false,
        child_cancelled: dummy_flag,
    }))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![(
            "p_cfg",
            "spawn_subagent",
            json!({"prompt": "check"}),
        )])?,
        text_reply("child ok"),
        text_reply("parent ok"),
    ]));
    let store = Arc::new(InMemoryStore::default());
    let policy = PolicyEngine::safe_defaults();
    let mut spawner = build_spawner(
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        Arc::clone(&store) as Arc<dyn SessionStore>,
        &reg,
        &policy,
    );
    spawner.projection = ProjectionConfig {
        model_override: Some("parent-override".to_owned()),
        system_prompt_override: Some("parent-sys".to_owned()),
        system_prompt_suffix: Some("parent-only".to_owned()),
        max_tokens: 2_048,
        thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
        cache_key: Some("parent-cache-key".to_owned()),
        ..ProjectionConfig::default()
    };
    reg.register(Arc::new(SpawnTool { spawner }))?;

    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.projection.cache_key = Some("parent-cache-key".to_owned());
    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            store,
            reg,
            policy,
        ),
    )
    .await?;

    handle.prompt("delegate").await?;
    loop {
        match next_event(&mut rx).await? {
            AgentEvent::ApprovalRequested { call_id, .. } => {
                handle
                    .approve_tool(call_id, ApprovalDecision::ApproveOnce)
                    .await?;
            }
            AgentEvent::TurnCompleted { .. } => break,
            _ => {}
        }
    }

    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 3);
    let child_req = &reqs[1];
    assert_eq!(child_req.max_tokens, 2_048);
    assert_eq!(
        child_req.thinking,
        ThinkingConfig::adaptive(ReasoningEffort::High)
    );
    assert_ne!(child_req.cache_key.as_deref(), Some("parent-cache-key"));
    assert_eq!(child_req.system_prompt, "child");

    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn subagent_routes_model_effort_rolls_up_usage_and_propagates_errors() -> TestResult {
    let child_provider = Arc::new(ScriptedProvider::new(vec![
        text_reply("fast research findings"),
        ScriptedResponse::Fail(ProviderError::InvalidRequest {
            message: "unsupported filter param".to_owned(),
        }),
    ]));
    let parent_provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![
            (
                "s1",
                "spawn_subagent",
                json!({"prompt": "scan A", "model": "fast", "effort": "low"}),
            ),
            (
                "s2",
                "spawn_subagent",
                json!({"prompt": "scan B", "model": "fast"}),
            ),
        ])?,
        text_reply("parent synthesized"),
    ]));

    let store = Arc::new(InMemoryStore::default());
    let policy = PolicyEngine::safe_defaults().with_mode(PolicyMode::BypassApprovals);
    let spawner = build_spawner(
        Arc::clone(&parent_provider) as Arc<dyn ModelProvider>,
        Arc::clone(&store) as Arc<dyn SessionStore>,
        &ToolRegistry::new(),
        &policy,
    )
    .with_concurrency_limit(2)
    .with_model_resolver(Arc::new(StaticModelResolver {
        target_id: "fast-model-v2".to_owned(),
        provider: Arc::clone(&child_provider) as Arc<dyn ModelProvider>,
    }));

    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(Phase3SpawnTool { spawner }))?;

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("parent-model", "sys", "/tmp"),
        base_deps(
            Arc::clone(&parent_provider) as Arc<dyn ModelProvider>,
            store,
            reg,
            policy,
        ),
    )
    .await?;

    handle.prompt("run research").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    let child_reqs = child_provider.recorded_requests().await;
    assert_eq!(child_reqs.len(), 2);
    assert!(child_reqs.iter().all(|r| r.model == "fast-model-v2"));
    assert!(
        child_reqs
            .iter()
            .any(|r| r.thinking.effort == Some(ReasoningEffort::Low))
    );

    let finished = extract_tool_finished(&events);
    assert!(
        finished
            .iter()
            .any(|(_, is_err, out)| !is_err && out.contains("fast research findings"))
    );
    assert!(
        finished
            .iter()
            .any(|(_, is_err, out)| *is_err && out.contains("unsupported filter param")),
        "expected real subagent error propagation, got: {finished:?}"
    );

    let turn_usage = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::TurnCompleted { usage, .. } => Some(*usage),
            _ => None,
        })
        .ok_or("missing TurnCompleted")?;
    assert_eq!(turn_usage.input_tokens, 50);
    let snap = handle.snapshot().await?;
    assert_eq!(snap.cumulative_usage.input_tokens, 50);

    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn subagent_synthesizes_final_report_when_hitting_max_steps() -> TestResult {
    let mut child_reg = ToolRegistry::new();
    child_reg.register(Arc::new(ProbeTool {
        name: "read_only_probe".to_owned(),
        concurrency: ConcurrencySafety::ReadOnlyParallel,
        capability: CapabilityKind::FsRead,
        block_on_cancel: false,
        child_cancelled: Arc::new(AtomicBool::new(false)),
    }))?;

    let child_provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("c1", "read_only_probe", json!({}))])?,
        text_reply("Synthesized report from read_only_probe."),
    ]));
    let parent_provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![(
            "p1",
            "spawn_subagent",
            json!({"prompt": "inspect with 1 step", "max_steps": 1}),
        )])?,
        text_reply("parent done"),
    ]));

    let store = Arc::new(InMemoryStore::default());
    let policy = PolicyEngine::safe_defaults().with_mode(PolicyMode::BypassApprovals);
    let spawner = build_spawner(
        Arc::clone(&child_provider) as Arc<dyn ModelProvider>,
        Arc::clone(&store) as Arc<dyn SessionStore>,
        &child_reg,
        &policy,
    );
    let mut parent_reg = ToolRegistry::new();
    parent_reg.register(Arc::new(Phase3SpawnTool { spawner }))?;

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(parent_provider, store, parent_reg, policy),
    )
    .await?;

    handle.prompt("delegate").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    let spawn_finish = extract_tool_finished(&events)
        .into_iter()
        .find(|(name, _, _)| name == "spawn_subagent")
        .ok_or("missing spawn_subagent result")?;
    assert!(!spawn_finish.1);
    assert!(spawn_finish.2.contains("stop=MaxSteps"));
    assert!(
        spawn_finish
            .2
            .contains("Synthesized report from read_only_probe.")
    );

    let child_reqs = child_provider.recorded_requests().await;
    assert_eq!(child_reqs.len(), 2);
    assert!(format!("{:?}", child_reqs[1].messages).contains("Step budget exhausted"));

    handle.shutdown().await?;
    Ok(())
}

struct Phase3SpawnTool {
    spawner: SubagentSpawner,
}

#[async_trait]
impl Tool for Phase3SpawnTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "spawn_subagent".to_owned(),
            description: "phase3 subagent".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::ReadOnlyParallel,
            capability: CapabilityKind::Subagent,
        }
    }

    fn concurrency_for(&self, input: &Value) -> ConcurrencySafety {
        if input.get("read_only").and_then(Value::as_bool) == Some(false) {
            ConcurrencySafety::MutatingSerial
        } else {
            ConcurrencySafety::ReadOnlyParallel
        }
    }

    async fn execute(&self, ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let prompt = input["prompt"].as_str().unwrap_or("work").to_owned();
        let model_override = input["model"].as_str().map(str::to_owned);
        let read_only = input
            .get("read_only")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let max_steps = input
            .get("max_steps")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok());
        let timeout = input
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .map(Duration::from_millis);
        let thinking_override = input
            .get("effort")
            .and_then(Value::as_str)
            .and_then(|s| match s {
                "low" => Some(ThinkingConfig::adaptive(ReasoningEffort::Low)),
                "off" => Some(ThinkingConfig::disabled()),
                _ => None,
            });
        let res = self
            .spawner
            .run(
                SubagentSpec {
                    prompt,
                    system_prompt: "child".to_owned(),
                    model_override,
                    thinking_override,
                    read_only,
                    allowed_tools: None,
                    max_steps,
                    timeout,
                },
                ctx.cancel,
                &ctx.progress,
            )
            .await
            .map_err(|err| match err {
                CoreError::Cancelled => ToolError::Cancelled,
                other => ToolError::ExecutionFailed {
                    message: other.to_string(),
                },
            })?;
        Ok(
            ToolOutput::text(format!("[stop={:?}] {}", res.stop_reason, res.final_text))
                .with_delegated_usage(res.usage),
        )
    }
}

struct StaticModelResolver {
    target_id: String,
    provider: Arc<dyn ModelProvider>,
}

impl medal_core::SubagentModelResolver for StaticModelResolver {
    fn resolve(
        &self,
        model_spec: &str,
    ) -> Result<Option<medal_core::SubagentResolvedModel>, CoreError> {
        if model_spec == "fast" {
            Ok(Some(medal_core::SubagentResolvedModel {
                model_id: self.target_id.clone(),
                provider: Arc::clone(&self.provider),
                budget: ContextBudget::default(),
                max_tokens: 2_048,
            }))
        } else {
            Ok(None)
        }
    }
}

struct SlowProbeTool;

#[async_trait]
impl Tool for SlowProbeTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "slow_probe".to_owned(),
            description: "sleeps briefly".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::ReadOnlyParallel,
            capability: CapabilityKind::FsRead,
        }
    }
    async fn execute(&self, ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        tokio::select! {
            () = ctx.cancel.cancelled() => Err(ToolError::Cancelled),
            () = tokio::time::sleep(Duration::from_millis(40)) => Ok(ToolOutput::text("tick")),
        }
    }
}

#[tokio::test]
async fn subagent_supports_unlimited_steps_survives_step_retry_and_enforces_timeout() -> TestResult
{
    // 1. 子代理无步数上限（None）且遇到中途断流 StepRetry 时不终止、不重复拼接缓冲文本
    let mut child_reg = ToolRegistry::new();
    child_reg.register(Arc::new(ProbeTool {
        name: "read_only_probe".to_owned(),
        concurrency: ConcurrencySafety::ReadOnlyParallel,
        capability: CapabilityKind::FsRead,
        block_on_cancel: false,
        child_cancelled: Arc::new(AtomicBool::new(false)),
    }))?;

    let mut child_steps = vec![ScriptedResponse::Events(vec![Ok(
        ModelStreamEvent::TextDelta("discarded-partial ".to_owned()),
    )])];
    for i in 0..6 {
        child_steps.push(tool_call_events(vec![(
            &format!("u{i}"),
            "read_only_probe",
            json!({}),
        )])?);
    }
    child_steps.push(text_reply("subagent clean conclusion"));
    let child_provider = Arc::new(ScriptedProvider::new(child_steps));

    let store = Arc::new(InMemoryStore::default());
    let policy = PolicyEngine::safe_defaults().with_mode(PolicyMode::BypassApprovals);
    let mut spawner = build_spawner(
        Arc::clone(&child_provider) as Arc<dyn ModelProvider>,
        Arc::clone(&store) as Arc<dyn SessionStore>,
        &child_reg,
        &policy,
    );
    spawner.retry_base_delay = Duration::from_millis(1);
    spawner.max_retry_delay = Duration::from_millis(10);

    let (prog_tx, _prog_rx) = tokio::sync::mpsc::channel(16);
    let res = spawner
        .run(
            SubagentSpec {
                prompt: "deep research".to_owned(),
                system_prompt: "child".to_owned(),
                model_override: None,
                thinking_override: None,
                read_only: true,
                allowed_tools: None,
                max_steps: None,
                timeout: Some(Duration::from_secs(10)),
            },
            CancellationToken::new(),
            &medal_core::ProgressSender::new(prog_tx),
        )
        .await?;
    assert_eq!(res.stop_reason, StopReason::EndTurn);
    assert_eq!(res.final_text, "subagent clean conclusion");
    assert!(!res.final_text.contains("discarded-partial"));

    // 2. 子代理命中 timeout 时触发总结步并返回 MaxSteps
    let mut slow_reg = ToolRegistry::new();
    slow_reg.register(Arc::new(SlowProbeTool))?;
    let slow_provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("t1", "slow_probe", json!({}))])?,
        tool_call_events(vec![("t2", "slow_probe", json!({}))])?,
        text_reply("timeout synthesis report"),
    ]));
    let slow_spawner = build_spawner(
        Arc::clone(&slow_provider) as Arc<dyn ModelProvider>,
        Arc::clone(&store) as Arc<dyn SessionStore>,
        &slow_reg,
        &policy,
    )
    .with_default_timeout(Some(Duration::from_millis(60)));

    let (prog_tx2, _prog_rx2) = tokio::sync::mpsc::channel(16);
    let timeout_res = slow_spawner
        .run(
            SubagentSpec {
                prompt: "slow work".to_owned(),
                system_prompt: "child".to_owned(),
                model_override: None,
                thinking_override: None,
                read_only: true,
                allowed_tools: None,
                max_steps: None,
                timeout: None,
            },
            CancellationToken::new(),
            &medal_core::ProgressSender::new(prog_tx2),
        )
        .await?;
    assert_eq!(timeout_res.stop_reason, StopReason::MaxSteps);
    assert!(timeout_res.final_text.contains("timeout synthesis report"));
    Ok(())
}

struct MidStreamHangSubagentProvider {
    call_idx: AtomicUsize,
}

#[async_trait]
impl ModelProvider for MidStreamHangSubagentProvider {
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

        if self.call_idx.fetch_add(1, Ordering::SeqCst) == 0 {
            let s = futures::stream::once(async {
                Ok(ModelStreamEvent::TextDelta(
                    "ABORTED-PARTIAL-PREFIX ".to_owned(),
                ))
            })
            .chain(futures::stream::pending());
            Ok(Box::pin(s))
        } else {
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta(
                    "clean subagent synthesis".to_owned(),
                )),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])))
        }
    }
}

#[tokio::test]
async fn subagent_discards_partial_text_on_mid_stream_timeout_and_forwards_parent_guardrails()
-> TestResult {
    let store = Arc::new(InMemoryStore::default());
    let policy = PolicyEngine::safe_defaults();
    let provider = Arc::new(MidStreamHangSubagentProvider {
        call_idx: AtomicUsize::new(0),
    });

    // 1. 子代理中途流超时 -> 收到 ModelStepReset 后丢弃未落盘部分文本，final_text 仅含干净总结
    let spawner = build_spawner(
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        Arc::clone(&store) as Arc<dyn SessionStore>,
        &ToolRegistry::new(),
        &policy,
    )
    .with_default_timeout(Some(Duration::from_millis(50)));

    let (prog_tx, _prog_rx) = tokio::sync::mpsc::channel(16);
    let res = spawner
        .run(
            SubagentSpec {
                prompt: "hang mid stream".to_owned(),
                system_prompt: "child".to_owned(),
                model_override: None,
                thinking_override: None,
                read_only: true,
                allowed_tools: None,
                max_steps: None,
                // 即使 spec.timeout 为 Duration::ZERO，也必须安全回退至 default_timeout
                timeout: Some(Duration::ZERO),
            },
            CancellationToken::new(),
            &medal_core::ProgressSender::new(prog_tx),
        )
        .await?;
    assert_eq!(res.stop_reason, StopReason::MaxSteps);
    assert_eq!(res.final_text, "clean subagent synthesis");
    assert!(!res.final_text.contains("ABORTED-PARTIAL-PREFIX"));

    // 2. with_runtime_guardrails 必须完整透传 synthesize_on_max_steps / max_token_continuations /
    //    max_todo_closure_nudges / max_batch_inline_bytes / no_progress_* 等父配置字段
    let mut parent_cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    parent_cfg.synthesize_on_max_steps = false;
    parent_cfg.max_token_continuations = 1;
    parent_cfg.max_todo_closure_nudges = 0;
    parent_cfg.max_batch_inline_bytes = 32 * 1024;
    parent_cfg.no_progress_warn_threshold = 4;
    parent_cfg.no_progress_break_threshold = 7;

    let synced = spawner.with_runtime_guardrails(&parent_cfg);
    assert!(!synced.synthesize_on_max_steps);
    assert_eq!(synced.max_token_continuations, 1);
    assert_eq!(synced.max_todo_closure_nudges, 0);
    assert_eq!(synced.max_batch_inline_bytes, 32 * 1024);
    assert_eq!(synced.no_progress_warn_threshold, 4);
    assert_eq!(synced.no_progress_break_threshold, 7);
    Ok(())
}
