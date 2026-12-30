//! 确定性零网络全链路回放测试（Deterministic Replay Tests）。
//!
//! 通过本地内存存储、脚本化 [`ModelProvider`] 与空沙箱，在毫秒内验证：
//! 1. 连续只读并行与写操作因果屏障；
//! 2. 人工审批（`ApproveOnce` / `Deny` 自纠错 / `ApproveForSession`）无死锁；
//! 3. `PolicyMode` 分级 Bypass 与不可绕过的 `HardDeny` 审计留痕；
//! 4. Turn 中途取消（`Cancel`）与运行时插话纠偏（`Steer`）；
//! 5. `ContextOverflow` 自动触发压缩检查点并重试成功；
//! 6. `PreToolUse` / `PostToolUse` Hooks 与多字节 UTF-8 截断落盘保护；
//! 7. 子代理权限收紧、工具裁剪与父级级联取消。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream;
use medal_core::{
    AgentRuntime, BoxStream, CommandOutput, CommandSpec, CompactionRequest, CompactionResult,
    CompactionStrategy, ContextBudget, CoreError, DeterministicCompactor, ExecutionSandbox,
    HeuristicTokenEstimator, Hook, ModelProvider, ModelRequest, ModelStreamEvent, PathAccess,
    PolicyAction, PolicyConfig, PolicyEngine, PolicyRule, PostToolHookAction, ProjectionConfig,
    ProtectedPathPolicy, ProviderCapabilities, ProviderError, ReasoningEffort, RuntimeConfig,
    RuntimeDeps, SandboxError, SessionStore, ShellPrefixPolicy, StateError, StoreError,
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
use tokio::sync::{Barrier, Mutex, Notify, mpsc};
use tokio_util::sync::CancellationToken;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

// =============================================================================
// 通用测试桩与辅助工具定义
// =============================================================================

#[derive(Default)]
struct InMemoryStore {
    fail_next_append: AtomicBool,
    data: Mutex<BTreeMap<SessionId, Vec<SessionEntry>>>,
}

impl InMemoryStore {
    async fn entries(&self, session_id: &SessionId) -> Vec<SessionEntry> {
        self.data
            .lock()
            .await
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    }
}

#[async_trait]
impl SessionStore for InMemoryStore {
    async fn append(&self, session_id: &SessionId, entry: &SessionEntry) -> Result<(), StoreError> {
        if self.fail_next_append.swap(false, Ordering::SeqCst) {
            return Err(StoreError::Io {
                message: "simulated write failure".to_owned(),
            });
        }
        self.data
            .lock()
            .await
            .entry(*session_id)
            .or_default()
            .push(entry.clone());
        Ok(())
    }

    async fn load_entries(&self, session_id: &SessionId) -> Result<Vec<SessionEntry>, StoreError> {
        self.data
            .lock()
            .await
            .get(session_id)
            .cloned()
            .ok_or(StoreError::SessionNotFound(*session_id))
    }

    async fn list_sessions(&self) -> Result<Vec<SessionMeta>, StoreError> {
        Ok(Vec::new())
    }
}

struct NoopSandbox;

#[async_trait]
impl ExecutionSandbox for NoopSandbox {
    fn validate_path(&self, path: &Path, _access: PathAccess) -> Result<PathBuf, SandboxError> {
        Ok(path.to_path_buf())
    }

    async fn exec(
        &self,
        _spec: CommandSpec,
        _cancel: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            timed_out: false,
        })
    }
}

enum ScriptedResponse {
    Events(Vec<Result<ModelStreamEvent, ProviderError>>),
    Fail(ProviderError),
}

struct ScriptedProvider {
    queue: Mutex<VecDeque<ScriptedResponse>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedProvider {
    fn new(steps: Vec<ScriptedResponse>) -> Self {
        Self {
            queue: Mutex::new(steps.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    async fn recorded_requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().await.clone()
    }
}

#[async_trait]
impl ModelProvider for ScriptedProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        self.requests.lock().await.push(request);
        let step = self.queue.lock().await.pop_front().unwrap_or_else(|| {
            ScriptedResponse::Events(vec![
                Ok(ModelStreamEvent::TextDelta("done".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])
        });

        match step {
            ScriptedResponse::Fail(err) => Err(err),
            ScriptedResponse::Events(items) => Ok(Box::pin(stream::iter(items))),
        }
    }
}

fn tool_call_events(calls: Vec<(&str, &str, Value)>) -> TestResult<ScriptedResponse> {
    let mut events = Vec::new();
    for (id, name, args) in calls {
        let call_id = ToolCallId::new(id)?;
        events.push(Ok(ModelStreamEvent::ToolCallStart {
            id: call_id.clone(),
            name: name.to_owned(),
        }));
        events.push(Ok(ModelStreamEvent::ToolCallArgsDelta {
            id: call_id.clone(),
            delta: args.to_string(),
        }));
        events.push(Ok(ModelStreamEvent::ToolCallEnd { id: call_id }));
    }
    events.push(Ok(ModelStreamEvent::Usage(TokenUsage {
        input_tokens: 20,
        output_tokens: 10,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    })));
    events.push(Ok(ModelStreamEvent::Done {
        stop_reason: StopReason::ToolUse,
    }));
    Ok(ScriptedResponse::Events(events))
}

fn text_reply(text: &str) -> ScriptedResponse {
    ScriptedResponse::Events(vec![
        Ok(ModelStreamEvent::TextDelta(text.to_owned())),
        Ok(ModelStreamEvent::Usage(TokenUsage {
            input_tokens: 15,
            output_tokens: 8,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        })),
        Ok(ModelStreamEvent::Done {
            stop_reason: StopReason::EndTurn,
        }),
    ])
}

async fn next_event(rx: &mut mpsc::Receiver<AgentEvent>) -> TestResult<AgentEvent> {
    let evt = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await?
        .ok_or("event channel closed unexpectedly")?;
    Ok(evt)
}

async fn drain_until_turn_done(rx: &mut mpsc::Receiver<AgentEvent>) -> TestResult<Vec<AgentEvent>> {
    let mut events = Vec::new();
    loop {
        let evt = next_event(rx).await?;
        let finished = matches!(evt, AgentEvent::TurnCompleted { .. });
        events.push(evt);
        if finished {
            break;
        }
    }
    Ok(events)
}

fn extract_tool_finished(events: &[AgentEvent]) -> Vec<(String, bool, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::ToolFinished {
                tool_name,
                is_error,
                output_preview,
                ..
            } => Some((tool_name.clone(), *is_error, output_preview.clone())),
            _ => None,
        })
        .collect()
}

fn base_deps(
    provider: Arc<dyn ModelProvider>,
    store: Arc<dyn SessionStore>,
    registry: ToolRegistry,
    policy: PolicyEngine,
) -> RuntimeDeps {
    RuntimeDeps {
        provider,
        store,
        sandbox: Arc::new(NoopSandbox),
        registry: Arc::new(registry),
        policy,
        hooks: Vec::new(),
        compactor: Arc::new(DeterministicCompactor),
        estimator: Arc::new(HeuristicTokenEstimator),
    }
}

// --- 各测试专用工具定义 ---

struct BarrierReadTool {
    log: Arc<Mutex<Vec<String>>>,
    batch1: Arc<Barrier>,
    batch2: Arc<Barrier>,
}

#[async_trait]
impl Tool for BarrierReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_probe".to_owned(),
            description: "Read probe".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::ReadOnlyParallel,
            capability: CapabilityKind::FsRead,
        }
    }

    async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let label = input["label"].as_str().unwrap_or("?").to_owned();
        let batch = input["batch"].as_u64().unwrap_or(1);
        self.log.lock().await.push(format!("start:{label}"));
        if batch == 1 {
            self.batch1.wait().await;
        } else {
            self.batch2.wait().await;
        }
        self.log.lock().await.push(format!("end:{label}"));
        Ok(ToolOutput::text(format!("ok:{label}")))
    }
}

struct WriteBarrierTool {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl Tool for WriteBarrierTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_probe".to_owned(),
            description: "Write barrier".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::FsWrite,
        }
    }

    async fn execute(&self, _ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        self.log.lock().await.push("mutating_c".to_owned());
        Ok(ToolOutput::text("mutated"))
    }
}

struct MutTool;

#[async_trait]
impl Tool for MutTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mut_tool".to_owned(),
            description: "Mutating tool".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::FsWrite,
        }
    }

    async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text(format!("applied:{}", input["step"])))
    }
}

struct EchoNamedTool {
    name: String,
    capability: CapabilityKind,
}

#[async_trait]
impl Tool for EchoNamedTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: "test".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: self.capability,
        }
    }

    async fn execute(&self, _ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text(format!("ran:{}", self.name)))
    }
}

struct BlockingTool {
    was_cancelled: Arc<AtomicBool>,
}

#[async_trait]
impl Tool for BlockingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "blocking_tool".to_owned(),
            description: "waits for cancel".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::Pure,
        }
    }

    async fn execute(&self, ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        ctx.cancel.cancelled().await;
        self.was_cancelled.store(true, Ordering::SeqCst);
        Err(ToolError::Cancelled)
    }
}

struct GateTool {
    gate: Arc<Notify>,
}

#[async_trait]
impl Tool for GateTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "gate_tool".to_owned(),
            description: "waits on notify".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::Pure,
        }
    }

    async fn execute(&self, _ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        self.gate.notified().await;
        Ok(ToolOutput::text("gate passed"))
    }
}

struct GuardHook {
    observed_after_inputs: Arc<Mutex<Vec<Value>>>,
}

#[async_trait]
impl Hook for GuardHook {
    fn name(&self) -> &'static str {
        "guard-hook"
    }

    async fn before_tool(&self, ctx: &ToolHookContext) -> Result<ToolHookAction, CoreError> {
        if ctx.input["mode"].as_str() == Some("block") {
            return Ok(ToolHookAction::Block {
                reason: "blocked by guard".to_owned(),
            });
        }
        if ctx.input["mode"].as_str() == Some("rewrite") {
            return Ok(ToolHookAction::ModifyInput(json!({"mode": "rewritten"})));
        }
        Ok(ToolHookAction::Continue)
    }

    async fn after_tool(
        &self,
        ctx: &ToolHookContext,
        output: &ToolOutput,
    ) -> Result<PostToolHookAction, CoreError> {
        if ctx.input["mode"] == "fail" {
            return Err(CoreError::Config {
                message: "private hook diagnostics".into(),
            });
        }
        self.observed_after_inputs
            .lock()
            .await
            .push(ctx.input.clone());
        let mut changed = false;
        let blocks = output
            .content
            .iter()
            .map(|b| match b {
                ToolOutputBlock::Text { text } if text.contains("SECRET_TOKEN_123") => {
                    changed = true;
                    ToolOutputBlock::text(text.replace("SECRET_TOKEN_123", "[REDACTED]"))
                }
                other => other.clone(),
            })
            .collect();
        if changed {
            Ok(PostToolHookAction::ModifyOutput(ToolOutput {
                content: blocks,
                is_error: output.is_error,
                delegated_usage: output.delegated_usage,
                todo_update: output.todo_update.clone(),
            }))
        } else {
            Ok(PostToolHookAction::Continue)
        }
    }
}

struct VerboseTool;

#[async_trait]
impl Tool for VerboseTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "verbose_tool".to_owned(),
            description: "emits secret and huge text".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::ReadOnlyParallel,
            capability: CapabilityKind::FsRead,
        }
    }

    async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let mode = input["mode"].as_str().unwrap_or("normal");
        let big = "中文测试内容片段。".repeat(80);
        Ok(ToolOutput::text(format!(
            "mode={mode} SECRET_TOKEN_123 {big}"
        )))
    }
}

struct ProbeTool {
    name: String,
    concurrency: ConcurrencySafety,
    capability: CapabilityKind,
    block_on_cancel: bool,
    child_cancelled: Arc<AtomicBool>,
}

#[async_trait]
impl Tool for ProbeTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: "probe".to_owned(),
            input_schema: json!({}),
            concurrency: self.concurrency,
            capability: self.capability,
        }
    }

    async fn execute(&self, ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        if self.block_on_cancel {
            ctx.cancel.cancelled().await;
            self.child_cancelled.store(true, Ordering::SeqCst);
            return Err(ToolError::Cancelled);
        }
        Ok(ToolOutput::text(format!("ok:{}", self.name)))
    }
}

struct SpawnTool {
    spawner: SubagentSpawner,
}

#[async_trait]
impl Tool for SpawnTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "spawn_subagent".to_owned(),
            description: "spawns child agent".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::Subagent,
        }
    }

    async fn execute(&self, ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let prompt = input["prompt"].as_str().unwrap_or("work").to_owned();
        let res = self
            .spawner
            .run(
                SubagentSpec {
                    prompt,
                    system_prompt: "child".to_owned(),
                    model_override: None,
                    thinking_override: None,
                    read_only: false,
                    allowed_tools: Some(BTreeSet::from([
                        "read_only_probe".to_owned(),
                        "write_probe".to_owned(),
                        "shell_probe".to_owned(),
                        "spawn_subagent".to_owned(),
                    ])),
                    max_steps: 4,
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

        Ok(ToolOutput::text(res.final_text).with_delegated_usage(res.usage))
    }
}

// =============================================================================
// 测试 1：连续只读并行执行 + 写操作因果屏障
// =============================================================================

#[tokio::test]
async fn parallel_reads_and_serial_write_barrier() -> TestResult {
    let log = Arc::new(Mutex::new(Vec::new()));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(BarrierReadTool {
        log: Arc::clone(&log),
        batch1: Arc::new(Barrier::new(2)),
        batch2: Arc::new(Barrier::new(2)),
    }))?;
    reg.register(Arc::new(WriteBarrierTool {
        log: Arc::clone(&log),
    }))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![
            ("c1", "read_probe", json!({"label": "a", "batch": 1})),
            ("c2", "read_probe", json!({"label": "b", "batch": 1})),
            ("c3", "write_probe", json!({})),
            ("c4", "read_probe", json!({"label": "d", "batch": 2})),
            ("c5", "read_probe", json!({"label": "e", "batch": 2})),
        ])?,
        text_reply("all done"),
    ]));
    let store = Arc::new(InMemoryStore::default());
    let policy = PolicyEngine::new(PolicyConfig::allow_all());

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(provider, store, reg, policy),
    )
    .await?;

    handle.prompt("run batch").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        }
    )));

    let trace = log.lock().await.clone();
    let pos = |needle: &str| -> TestResult<usize> {
        trace
            .iter()
            .position(|x| x == needle)
            .ok_or_else(|| format!("missing trace '{needle}'").into())
    };
    let mut_pos = pos("mutating_c")?;
    assert!(pos("end:a")? < mut_pos && pos("end:b")? < mut_pos);
    assert!(mut_pos < pos("start:d")? && mut_pos < pos("start:e")?);

    handle.shutdown().await?;
    Ok(())
}

// =============================================================================
// 测试 2：人工审批（ApproveOnce / Deny 自纠错 / ApproveForSession）无死锁
// =============================================================================

#[tokio::test]
async fn human_in_the_loop_approval_allow_deny_and_session_scope() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(MutTool))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("a1", "mut_tool", json!({"step": 1}))])?,
        tool_call_events(vec![("a2", "mut_tool", json!({"step": 2}))])?,
        tool_call_events(vec![("a3", "mut_tool", json!({"step": 3}))])?,
        tool_call_events(vec![("a4", "mut_tool", json!({"step": 4}))])?,
        text_reply("finished"),
    ]));
    let store = Arc::new(InMemoryStore::default());

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            Arc::clone(&provider) as Arc<dyn ModelProvider>,
            store,
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;

    handle.prompt("modify files").await?;

    let mut approval_prompts = 0usize;
    let mut finished_errors = Vec::new();
    loop {
        match next_event(&mut rx).await? {
            AgentEvent::ApprovalRequested { call_id, .. } => {
                approval_prompts += 1;
                let decision = match approval_prompts {
                    1 => ApprovalDecision::ApproveOnce,
                    2 => ApprovalDecision::Deny {
                        reason: Some("unsafe path".to_owned()),
                    },
                    _ => ApprovalDecision::ApproveForSession,
                };
                handle.approve_tool(call_id, decision).await?;
            }
            AgentEvent::ToolFinished { is_error, .. } => finished_errors.push(is_error),
            AgentEvent::TurnCompleted { .. } => break,
            _ => {}
        }
    }

    assert_eq!(approval_prompts, 3);
    assert_eq!(finished_errors, vec![false, true, false, false]);

    let reqs = provider.recorded_requests().await;
    assert!(format!("{:?}", reqs[2].messages).contains("unsafe path"));

    handle.shutdown().await?;
    Ok(())
}

// =============================================================================
// 测试 3：PolicyMode 分级 Bypass 与不可绕过的 HardDeny + 审计留痕
// =============================================================================

fn extract_tool_outcomes(events: &[AgentEvent]) -> Vec<(String, bool)> {
    extract_tool_finished(events)
        .into_iter()
        .map(|(name, is_error, _)| (name, is_error))
        .collect()
}

#[tokio::test]
async fn policy_modes_bypass_and_unbypassable_hard_deny() -> TestResult {
    let mut reg = ToolRegistry::new();
    for (name, cap) in [
        ("shell_exec", CapabilityKind::ProcessExec),
        ("soft_denied", CapabilityKind::Network),
        ("write_file", CapabilityKind::FsWrite),
    ] {
        reg.register(Arc::new(EchoNamedTool {
            name: name.to_owned(),
            capability: cap,
        }))?;
    }

    let mut cfg = PolicyConfig::safe_defaults();
    cfg.rules.push(PolicyRule {
        id: "deny-soft".to_owned(),
        tool_pattern: Some("soft_denied".to_owned()),
        capability: None,
        action: PolicyAction::Deny,
        hard_deny: false,
        reason: Some("soft policy deny".to_owned()),
    });
    let mut policy = PolicyEngine::new(cfg);
    policy.prepend_policy(Arc::new(ProtectedPathPolicy::default_write_protection()));
    policy.prepend_policy(Arc::new(ShellPrefixPolicy::safe_dev_defaults()));

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![
            ("b1", "shell_exec", json!({"command": "echo hi"})),
            ("b2", "soft_denied", json!({})),
            ("b3", "write_file", json!({"path": ".env"})),
        ])?,
        text_reply("turn 1 done"),
        tool_call_events(vec![
            ("d1", "soft_denied", json!({})),
            ("d2", "write_file", json!({"path": ".env"})),
        ])?,
        text_reply("turn 2 done"),
    ]));
    let store = Arc::new(InMemoryStore::default());

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/workspace"),
        base_deps(
            provider,
            Arc::clone(&store) as Arc<dyn SessionStore>,
            reg,
            policy,
        ),
    )
    .await?;

    handle.set_policy_mode(PolicyMode::BypassApprovals).await?;
    handle.prompt("phase 1").await?;
    let evts1 = drain_until_turn_done(&mut rx).await?;
    assert_eq!(
        extract_tool_outcomes(&evts1),
        vec![
            ("shell_exec".to_owned(), false),
            ("soft_denied".to_owned(), true),
            ("write_file".to_owned(), true),
        ]
    );
    assert!(
        !evts1
            .iter()
            .any(|e| matches!(e, AgentEvent::ApprovalRequested { .. }))
    );

    handle
        .set_policy_mode(PolicyMode::DangerouslyBypassAll)
        .await?;
    handle.prompt("phase 2").await?;
    let evts2 = drain_until_turn_done(&mut rx).await?;
    assert_eq!(
        extract_tool_outcomes(&evts2),
        vec![
            ("soft_denied".to_owned(), false),
            ("write_file".to_owned(), true)
        ]
    );

    let mode_changes: Vec<PolicyMode> = store
        .entries(&handle.session_id())
        .await
        .into_iter()
        .filter_map(|e| match e.payload {
            EntryPayload::PolicyModeChanged { current, .. } => Some(current),
            _ => None,
        })
        .collect();
    assert_eq!(
        mode_changes,
        vec![
            PolicyMode::BypassApprovals,
            PolicyMode::DangerouslyBypassAll
        ]
    );

    handle.shutdown().await?;
    Ok(())
}

// =============================================================================
// 测试 4：Turn 中途取消（Cancel）与运行中插话纠偏（Steer）
// =============================================================================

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

#[tokio::test]
async fn hooks_modify_block_redact_and_output_truncation() -> TestResult {
    let spill_dir = tempdir()?;
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(VerboseTool))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![
            ("h1", "verbose_tool", json!({"mode": "block"})),
            ("h2", "verbose_tool", json!({"mode": "rewrite"})),
        ])?,
        text_reply("hook check complete"),
    ]));
    let store = Arc::new(InMemoryStore::default());

    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.truncation = TruncationConfig {
        max_inline_bytes: 220,
        spill_dir: Some(spill_dir.path().to_path_buf()),
    };
    let observed_after_inputs = Arc::new(Mutex::new(Vec::new()));
    let mut deps = base_deps(
        provider,
        Arc::clone(&store) as Arc<dyn SessionStore>,
        reg,
        PolicyEngine::safe_defaults(),
    );
    deps.hooks.push(Arc::new(GuardHook {
        observed_after_inputs: Arc::clone(&observed_after_inputs),
    }));

    let (handle, mut rx) = AgentRuntime::spawn_new(cfg, deps).await?;
    handle.prompt("test hooks").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    let finished = extract_tool_finished(&events);
    assert_eq!(finished.len(), 2);
    assert!(finished[0].1);
    assert!(finished[0].2.contains("blocked by guard"));

    assert!(!finished[1].1);
    assert!(finished[1].2.contains("mode=rewritten"));
    assert!(!finished[1].2.contains("SECRET_TOKEN_123"));
    assert!(finished[1].2.contains("[REDACTED]"));
    assert_eq!(
        observed_after_inputs.lock().await.as_slice(),
        &[json!({"mode": "rewritten"})]
    );

    let entries = store.entries(&handle.session_id()).await;
    let tool_results_json = entries
        .iter()
        .find_map(|e| match &e.payload {
            EntryPayload::ToolResults { results, .. } => Some(format!("{results:?}")),
            _ => None,
        })
        .ok_or("missing ToolResults entry")?;
    assert!(tool_results_json.contains("TruncatedNotice"));
    assert!(tool_results_json.contains("h2.txt"));
    assert!(!tool_results_json.contains("SECRET_TOKEN_123"));

    // 验证先脱敏后落盘：磁盘 spill 文件内不得残留未脱敏密钥
    let spilled_disk = tokio::fs::read_to_string(spill_dir.path().join("h2.txt")).await?;
    assert!(spilled_disk.contains("[REDACTED]"));
    assert!(!spilled_disk.contains("SECRET_TOKEN_123"));

    handle.shutdown().await?;
    Ok(())
}

// =============================================================================
// 测试 7：子代理权限收紧、工具白名单裁剪与父级级联取消
// =============================================================================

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
        truncation: TruncationConfig::default(),
        sandbox_enabled: false,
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
async fn resume_uses_current_model_and_policy_instead_of_historical_mode() -> TestResult {
    let store = Arc::new(InMemoryStore::default());
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("write", "mut_tool", json!({}))])?,
        text_reply("finished"),
    ]));
    let deps = |registry| {
        base_deps(
            provider.clone(),
            store.clone(),
            registry,
            PolicyEngine::safe_defaults(),
        )
    };
    let (first, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("old", "sys", "/tmp"),
        deps(ToolRegistry::new()),
    )
    .await?;
    first.set_policy_mode(PolicyMode::AutoEdit).await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::SessionReady { .. }
    ));
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::PolicyModeChanged { .. }
    ));
    first.shutdown().await?;

    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(MutTool))?;
    let (handle, mut rx) = AgentRuntime::resume(
        first.session_id(),
        RuntimeConfig::new("new", "sys", "/tmp"),
        deps(reg),
    )
    .await?;
    handle.prompt("write").await?;
    let mut asked = false;
    loop {
        match next_event(&mut rx).await? {
            AgentEvent::ApprovalRequested { call_id, .. } => {
                asked = true;
                handle
                    .approve_tool(call_id, ApprovalDecision::Deny { reason: None })
                    .await?;
            }
            AgentEvent::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    assert!(asked);
    let requests = provider.recorded_requests().await;
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|req| req.model == "new"));
    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn failed_mode_change_preserves_approval_and_failed_turn_remains_recoverable() -> TestResult {
    let store = Arc::new(InMemoryStore::default());
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("write", "mut_tool", json!({}))])?,
        text_reply("finished"),
    ]));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(MutTool))?;
    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(provider, store.clone(), reg, PolicyEngine::safe_defaults()),
    )
    .await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::SessionReady { .. }
    ));
    store.fail_next_append.store(true, Ordering::SeqCst);
    handle.set_policy_mode(PolicyMode::AutoEdit).await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::Error {
            code: medal_protocol::ErrorCode::Store,
            ..
        }
    ));
    assert_eq!(store.entries(&handle.session_id()).await.len(), 1);

    store.fail_next_append.store(true, Ordering::SeqCst);
    handle.prompt("failed append").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::Failed,
            ..
        })
    ));

    handle.prompt("verify standard mode").await?;
    loop {
        match next_event(&mut rx).await? {
            AgentEvent::ApprovalRequested { call_id, .. } => {
                handle
                    .approve_tool(call_id, ApprovalDecision::Deny { reason: None })
                    .await?;
                break;
            }
            AgentEvent::ToolStarted { .. } | AgentEvent::TurnCompleted { .. } => {
                return Err("unpersisted mode took effect".into());
            }
            _ => {}
        }
    }
    let events = drain_until_turn_done(&mut rx).await?;
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));
    handle.shutdown().await?;
    Ok(())
}

// =============================================================================
// 测试 8：审批后致命工具错误仍留痕、超时级联取消、PauseTurn / MaxSteps、多思考块与平滑压缩
// =============================================================================

struct FatalAfterApprovalTool;

#[async_trait]
impl Tool for FatalAfterApprovalTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "fatal_mut".to_owned(),
            description: "fails internally".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::FsWrite,
        }
    }

    async fn execute(&self, _ctx: ToolContext, _input: Value) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Internal {
            message: "disk hardware fault".to_owned(),
        })
    }
}

#[tokio::test]
async fn approval_record_and_tool_finished_preserved_on_fatal_tool_error() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(FatalAfterApprovalTool))?;

    let provider = Arc::new(ScriptedProvider::new(vec![tool_call_events(vec![(
        "f1",
        "fatal_mut",
        json!({}),
    )])?]));
    let store = Arc::new(InMemoryStore::default());

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            provider.clone(),
            Arc::clone(&store) as Arc<dyn SessionStore>,
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;

    handle.prompt("run fatal").await?;
    let mut saw_started = false;
    let mut saw_finished_err = false;
    let final_stop = loop {
        match next_event(&mut rx).await? {
            AgentEvent::ApprovalRequested { call_id, .. } => {
                handle
                    .approve_tool(call_id, ApprovalDecision::ApproveOnce)
                    .await?;
            }
            AgentEvent::ToolStarted { .. } => saw_started = true,
            AgentEvent::ToolFinished {
                is_error,
                output_preview,
                ..
            } => {
                assert!(!output_preview.contains("disk hardware fault"));
                saw_finished_err = is_error;
            }
            AgentEvent::TurnCompleted { stop_reason, .. } => break stop_reason,
            _ => {}
        }
    };

    assert!(saw_started);
    assert!(saw_finished_err);
    assert_eq!(final_stop, StopReason::Failed);

    let entries = store.entries(&handle.session_id()).await;
    assert!(entries.iter().any(|e| matches!(
        &e.payload,
        EntryPayload::ApprovalRecorded { tool_name, decision: ApprovalDecision::ApproveOnce, .. }
            if tool_name == "fatal_mut"
    )));
    assert!(entries.iter().any(|e| matches!(
        &e.payload,
        EntryPayload::ToolResults { results, .. } if !results.is_empty()
    )));

    handle.prompt("follow up").await?;
    drain_until_turn_done(&mut rx).await?;
    let reqs = provider.recorded_requests().await;
    let follow_up = format!("{:?}", reqs[1].messages);
    assert!(!follow_up.contains("disk hardware fault"));
    assert!(follow_up.contains("Verify side effects"));
    handle.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn tool_timeout_cancels_child_token_cleanly() -> TestResult {
    let saw_cancel = Arc::new(AtomicBool::new(false));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(BlockingTool {
        was_cancelled: Arc::clone(&saw_cancel),
    }))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("t1", "blocking_tool", json!({}))])?,
        text_reply("recovered after timeout"),
    ]));
    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.default_tool_timeout = Duration::from_millis(40);

    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            provider,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::new(PolicyConfig::allow_all()),
        ),
    )
    .await?;

    handle.prompt("timeout test").await?;
    let events = drain_until_turn_done(&mut rx).await?;

    assert!(saw_cancel.load(Ordering::SeqCst));
    let finished = extract_tool_finished(&events);
    assert_eq!(finished.len(), 1);
    assert!(finished[0].1);
    assert!(finished[0].2.contains("timed out"));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::TurnCompleted {
            stop_reason: StopReason::EndTurn,
            ..
        })
    ));

    handle.shutdown().await?;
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

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn runtime_controls_model_switch_thinking_rename_plan_and_snapshot() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(EchoNamedTool {
        name: "read_probe".to_owned(),
        capability: CapabilityKind::FsRead,
    }))?;
    reg.register(Arc::new(EchoNamedTool {
        name: "write_probe".to_owned(),
        capability: CapabilityKind::FsWrite,
    }))?;

    let initial_provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![
            ("c1", "write_probe", json!({})),
            ("c2", "read_probe", json!({})),
        ])?,
        text_reply("plan step finished"),
    ]));
    let next_provider = Arc::new(ScriptedProvider::new(vec![text_reply(
        "switched model reply",
    )]));
    let store = Arc::new(InMemoryStore::default());

    let deps = base_deps(
        initial_provider.clone(),
        store.clone(),
        reg,
        PolicyEngine::safe_defaults(),
    );
    let (handle, mut rx) =
        AgentRuntime::spawn_new(RuntimeConfig::new("claude-sonnet-5-6", "sys", "/ws"), deps)
            .await?;

    let _ready = next_event(&mut rx).await?;

    // 1. 切入 Plan 模式并重命名会话、更新思考强度
    handle.set_policy_mode(PolicyMode::Plan).await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::PolicyModeChanged {
            current: PolicyMode::Plan,
            ..
        }
    ));

    handle.rename_session("design cli architecture").await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::SessionRenamed { ref title } if title == "design cli architecture"
    ));

    handle
        .set_thinking(ThinkingConfig::adaptive(ReasoningEffort::XHigh))
        .await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::ThinkingChanged { .. }
    ));

    // 2. Plan 模式下写操作应被拦截（不弹 Approve），读操作自动放行
    handle.prompt("inspect and try write").await?;
    let events = drain_until_turn_done(&mut rx).await?;
    let finished = extract_tool_finished(&events);
    assert_eq!(finished.len(), 2);
    assert_eq!(finished[0].0, "write_probe");
    assert!(finished[0].1);
    assert_eq!(finished[1].0, "read_probe");
    assert!(!finished[1].1);

    // 3. 热切换模型并校验新 Provider 收到请求且携带最新 ThinkingConfig
    handle
        .switch_model(medal_core::ModelSwitchSpec {
            model_id: "gpt-6.3-astra".to_owned(),
            provider: next_provider.clone(),
            compactor: Arc::new(DeterministicCompactor),
            budget: ContextBudget {
                context_window: 1_050_000,
                reserve_output_tokens: 32_000,
                compaction_threshold_percent: 80,
                max_compaction_trigger_tokens: Some(240_000),
            },
            max_tokens: 16_384,
            thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            cache_ttl: medal_protocol::CacheTtl::Extended,
            registry: None,
        })
        .await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::ModelChanged {
            ref previous,
            ref current
        } if previous == "claude-sonnet-5-6" && current == "gpt-6.3-astra"
    ));

    handle.prompt("after switch").await?;
    let _ = drain_until_turn_done(&mut rx).await?;

    let switched_reqs = next_provider.recorded_requests().await;
    assert_eq!(switched_reqs.len(), 1);
    assert_eq!(switched_reqs[0].model, "gpt-6.3-astra");
    assert_eq!(
        switched_reqs[0].thinking.effort,
        Some(ReasoningEffort::High)
    );

    // 4. 快照查询应准确反映当前模型、标题、模式、上下文拆解与 2 个可回退轮次
    let snap = handle.snapshot().await?;
    assert_eq!(snap.model, "gpt-6.3-astra");
    assert_eq!(snap.title.as_deref(), Some("design cli architecture"));
    assert_eq!(snap.workspace_root.as_deref(), Some("/ws"));
    assert_eq!(snap.policy_mode, PolicyMode::Plan);
    assert_eq!(snap.rewind_points.len(), 2);
    assert_eq!(
        snap.context.system_prompt_tokens
            + snap.context.tools_tokens
            + snap.context.compaction_summary_tokens
            + snap.context.messages_tokens,
        snap.context.total_estimated_tokens
    );

    // 4.5 active_branch 应精确返回从 SessionCreated 到当前 HEAD 的正序节点，并在 fork 后隔离旧分支
    let branch_before_fork = handle.active_branch().await?;
    assert!(branch_before_fork.len() >= 4);
    assert!(matches!(
        branch_before_fork.first().map(|e| &e.payload),
        Some(EntryPayload::SessionCreated { .. })
    ));
    let target_fork_id = snap.rewind_points[0]
        .parent_entry_id
        .ok_or("missing fork target")?;
    handle.fork(target_fork_id).await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::SessionForked { .. }
    ));
    let branch_after_fork = handle.active_branch().await?;
    assert!(branch_after_fork.len() < branch_before_fork.len());
    assert_eq!(branch_after_fork.last().map(|e| e.id), Some(target_fork_id));

    // 5. ClearSessionApprovals 事件确认
    handle.clear_session_approvals().await?;
    assert!(matches!(
        next_event(&mut rx).await?,
        AgentEvent::SessionApprovalsCleared { cleared_count: 0 }
    ));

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
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(4);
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

struct MockTodoTool;

#[async_trait]
impl Tool for MockTodoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "todo_write".to_owned(),
            description: "update todo list".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::Pure,
        }
    }

    async fn execute(&self, _ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let items: Vec<medal_protocol::TodoItem> = serde_json::from_value(input["items"].clone())
            .map_err(|e| ToolError::InvalidInput {
            message: e.to_string(),
        })?;
        Ok(ToolOutput::text(format!("updated {} todos", items.len())).with_todo_update(items))
    }
}

#[tokio::test]
async fn todo_updates_persist_to_dag_and_rewind_across_fork() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(MockTodoTool))?;

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![(
            "t1",
            "todo_write",
            json!({"items": [{"id": "1", "content": "Phase A", "status": "in_progress"}]}),
        )])?,
        text_reply("turn 1 done"),
        tool_call_events(vec![(
            "t2",
            "todo_write",
            json!({"items": [
                {"id": "1", "content": "Phase A", "status": "completed"},
                {"id": "2", "content": "Phase B", "status": "pending"}
            ]}),
        )])?,
        text_reply("turn 2 done"),
    ]));

    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            provider,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    let _ = next_event(&mut rx).await?;

    handle.prompt("start").await?;
    let evts1 = drain_until_turn_done(&mut rx).await?;
    assert!(evts1.iter().any(|e| matches!(
        e,
        AgentEvent::TodoListUpdated { items } if items.len() == 1 && items[0].id == "1"
    )));
    let snap1 = handle.snapshot().await?;
    assert_eq!(snap1.todos.len(), 1);
    let turn1_head = snap1.head_entry_id.ok_or("missing head after turn 1")?;

    handle.prompt("continue").await?;
    let _ = drain_until_turn_done(&mut rx).await?;
    assert_eq!(handle.snapshot().await?.todos.len(), 2);

    handle.fork(turn1_head).await?;
    let _ = next_event(&mut rx).await?;
    let snap_rewound = handle.snapshot().await?;
    assert_eq!(snap_rewound.todos.len(), 1);
    assert_eq!(
        snap_rewound.todos[0].status,
        medal_protocol::TodoStatus::InProgress
    );

    handle.shutdown().await?;
    Ok(())
}

struct MockAskUserTool;

#[async_trait]
impl Tool for MockAskUserTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ask_user".to_owned(),
            description: "ask user".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::Pure,
        }
    }

    async fn execute(&self, ctx: ToolContext, input: Value) -> Result<ToolOutput, ToolError> {
        let Some(handle) = ctx.user_question else {
            return Ok(ToolOutput::error("ask_user unavailable in headless mode"));
        };
        let question = input["question"].as_str().unwrap_or("?").to_owned();
        let resp = handle
            .ask(
                medal_protocol::UserQuestionRequest {
                    question,
                    options: vec![medal_protocol::UserQuestionOption {
                        label: "Option A".to_owned(),
                        description: None,
                    }],
                    multi_select: false,
                    allow_freeform: true,
                },
                &ctx.cancel,
            )
            .await?;
        Ok(ToolOutput::text(format!(
            "selected={:?} freeform={:?}",
            resp.selected_options, resp.freeform_text
        )))
    }
}

#[tokio::test]
async fn ask_user_suspends_receives_reply_and_guards_headless_mode() -> TestResult {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(MockAskUserTool))?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("q1", "ask_user", json!({"question": "Pick one"}))])?,
        text_reply("used Option A"),
    ]));
    let mut cfg = RuntimeConfig::new("mock", "sys", "/tmp");
    cfg.allow_user_questions = true;
    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        base_deps(
            provider,
            Arc::new(InMemoryStore::default()),
            reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    let _ = next_event(&mut rx).await?;

    handle.prompt("help me decide").await?;
    let mut got_answer = false;
    loop {
        match next_event(&mut rx).await? {
            AgentEvent::UserQuestionRequested {
                call_id, request, ..
            } => {
                assert_eq!(request.question, "Pick one");
                handle
                    .answer_user_question(
                        call_id,
                        medal_protocol::UserQuestionResponse {
                            selected_options: vec!["Option A".to_owned()],
                            freeform_text: Some("fast path".to_owned()),
                            cancelled: false,
                        },
                    )
                    .await?;
            }
            AgentEvent::ToolFinished {
                tool_name,
                is_error,
                output_preview,
                ..
            } if tool_name == "ask_user" => {
                assert!(!is_error && output_preview.contains("Option A"));
                got_answer = true;
            }
            AgentEvent::TurnCompleted { stop_reason, .. } => {
                assert_eq!(stop_reason, StopReason::EndTurn);
                break;
            }
            _ => {}
        }
    }
    assert!(got_answer);
    handle.shutdown().await?;

    let mut headless_reg = ToolRegistry::new();
    headless_reg.register(Arc::new(MockAskUserTool))?;
    let headless_provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("q2", "ask_user", json!({"question": "Blocked?"}))])?,
        text_reply("proceeded with default"),
    ]));
    let (h2, mut rx2) = AgentRuntime::spawn_new(
        RuntimeConfig::new("mock", "sys", "/tmp"),
        base_deps(
            headless_provider,
            Arc::new(InMemoryStore::default()),
            headless_reg,
            PolicyEngine::safe_defaults(),
        ),
    )
    .await?;
    h2.prompt("run headless").await?;
    let evts2 = drain_until_turn_done(&mut rx2).await?;
    assert!(
        evts2
            .iter()
            .any(|e| matches!(e, AgentEvent::ToolFinished { is_error: true, output_preview, .. } if output_preview.contains("headless")))
    );
    h2.shutdown().await?;
    Ok(())
}
