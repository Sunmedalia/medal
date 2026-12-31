#![allow(dead_code, unused_imports)]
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

pub(crate) type TestResult<T = ()> = Result<T, Box<dyn Error>>;

// =============================================================================
// 通用测试桩与辅助工具定义
// =============================================================================

#[derive(Default)]
pub(crate) struct InMemoryStore {
    pub(crate) fail_next_append: AtomicBool,
    pub(crate) data: Mutex<BTreeMap<SessionId, Vec<SessionEntry>>>,
}

impl InMemoryStore {
    pub(crate) async fn entries(&self, session_id: &SessionId) -> Vec<SessionEntry> {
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

pub(crate) struct NoopSandbox;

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

pub(crate) enum ScriptedResponse {
    Events(Vec<Result<ModelStreamEvent, ProviderError>>),
    Fail(ProviderError),
}

pub(crate) struct ScriptedProvider {
    pub(crate) queue: Mutex<VecDeque<ScriptedResponse>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedProvider {
    pub(crate) fn new(steps: Vec<ScriptedResponse>) -> Self {
        Self {
            queue: Mutex::new(steps.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub(crate) async fn recorded_requests(&self) -> Vec<ModelRequest> {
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

pub(crate) fn tool_call_events(calls: Vec<(&str, &str, Value)>) -> TestResult<ScriptedResponse> {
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

pub(crate) fn text_reply(text: &str) -> ScriptedResponse {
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

pub(crate) async fn next_event(rx: &mut mpsc::Receiver<AgentEvent>) -> TestResult<AgentEvent> {
    let evt = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await?
        .ok_or("event channel closed unexpectedly")?;
    Ok(evt)
}

pub(crate) async fn drain_until_turn_done(
    rx: &mut mpsc::Receiver<AgentEvent>,
) -> TestResult<Vec<AgentEvent>> {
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

pub(crate) fn extract_tool_finished(events: &[AgentEvent]) -> Vec<(String, bool, String)> {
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

pub(crate) fn base_deps(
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

pub(crate) struct BarrierReadTool {
    pub(crate) log: Arc<Mutex<Vec<String>>>,
    pub(crate) batch1: Arc<Barrier>,
    pub(crate) batch2: Arc<Barrier>,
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

pub(crate) struct WriteBarrierTool {
    pub(crate) log: Arc<Mutex<Vec<String>>>,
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

pub(crate) struct MutTool;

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

pub(crate) struct EchoNamedTool {
    pub(crate) name: String,
    pub(crate) capability: CapabilityKind,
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

pub(crate) struct BlockingTool {
    pub(crate) was_cancelled: Arc<AtomicBool>,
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

pub(crate) struct GateTool {
    pub(crate) gate: Arc<Notify>,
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

pub(crate) struct GuardHook {
    pub(crate) observed_after_inputs: Arc<Mutex<Vec<Value>>>,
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
                sandbox_retry: output.sandbox_retry.clone(),
            }))
        } else {
            Ok(PostToolHookAction::Continue)
        }
    }
}

pub(crate) struct VerboseTool;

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

pub(crate) struct ProbeTool {
    pub(crate) name: String,
    pub(crate) concurrency: ConcurrencySafety,
    pub(crate) capability: CapabilityKind,
    pub(crate) block_on_cancel: bool,
    pub(crate) child_cancelled: Arc<AtomicBool>,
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

pub(crate) struct SpawnTool {
    pub(crate) spawner: SubagentSpawner,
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
                    max_steps: Some(4),
                    timeout: None,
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
