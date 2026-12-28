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
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::stream;
use medal_core::{
    AgentRuntime, BoxStream, CommandOutput, CommandSpec, ContextBudget, CoreError,
    DeterministicCompactor, ExecutionSandbox, HeuristicTokenEstimator, Hook, ModelProvider,
    ModelRequest, ModelStreamEvent, PathAccess, PolicyAction, PolicyConfig, PolicyEngine,
    PolicyRule, PostToolHookAction, ProtectedPathPolicy, ProviderCapabilities, ProviderError,
    RuntimeConfig, RuntimeDeps, SandboxError, SessionStore, ShellPrefixPolicy, StoreError,
    SubagentSpawner, SubagentSpec, Tool, ToolContext, ToolError, ToolHookAction, ToolHookContext,
    ToolOutput, ToolRegistry, TruncationConfig,
};
use medal_protocol::{
    AgentEvent, ApprovalDecision, CapabilityKind, ConcurrencySafety, ContentBlock, EntryPayload,
    PolicyMode, SessionEntry, SessionId, SessionMeta, StopReason, TokenUsage, ToolCallId,
    ToolOutputBlock, ToolSpec,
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

struct GuardHook;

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
        _ctx: &ToolHookContext,
        output: &ToolOutput,
    ) -> Result<PostToolHookAction, CoreError> {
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
                    allowed_tools: Some(BTreeSet::from([
                        "read_only_probe".to_owned(),
                        "write_probe".to_owned(),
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

        Ok(ToolOutput::text(res.final_text))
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
    let mut deps = base_deps(
        provider,
        Arc::clone(&store) as Arc<dyn SessionStore>,
        reg,
        PolicyEngine::safe_defaults(),
    );
    deps.hooks.push(Arc::new(GuardHook));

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
        default_tool_timeout: Duration::from_secs(5),
        truncation: TruncationConfig::default(),
        sandbox_enabled: false,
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
        child_cancelled: dummy_flag,
    }))?;

    let shared_provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_events(vec![("p1", "spawn_subagent", json!({"prompt": "inspect"}))])?,
        tool_call_events(vec![
            ("ch1", "read_only_probe", json!({})),
            ("ch2", "write_probe", json!({})),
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
