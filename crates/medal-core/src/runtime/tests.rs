use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use medal_protocol::{
    AgentEvent, CacheTtl, ContentBlock, EntryPayload, Message, PolicyMode, SessionEntry, SessionId,
    StopReason, ThinkingConfig, TokenUsage, ToolCallId, ToolSpec, TurnId,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::compaction_plan::{find_safe_overflow_cut, find_safe_proactive_cut};
use super::*;
use crate::context::ContextBudget;
use crate::error::ProviderError;
use crate::policy::PolicyEngine;
use crate::ports::{
    CompactionRequest, CompactionStrategy, ExecutionSandbox, ModelProvider, ModelRequest,
    ModelStreamEvent, SessionStore,
};
use crate::tool::ToolRegistry;
use std::path::Path;

use async_trait::async_trait;
use futures::stream;
use medal_protocol::SessionMeta;

use crate::compaction::DeterministicCompactor;
use crate::context::HeuristicTokenEstimator;
use crate::error::{SandboxError, StoreError};
use crate::ports::{CommandOutput, CommandSpec, PathAccess, ProviderCapabilities};

struct MemStore(Mutex<BTreeMap<SessionId, Vec<SessionEntry>>>);

#[async_trait]
impl SessionStore for MemStore {
    async fn append(&self, session_id: &SessionId, entry: &SessionEntry) -> Result<(), StoreError> {
        self.0
            .lock()
            .await
            .entry(*session_id)
            .or_default()
            .push(entry.clone());
        Ok(())
    }

    async fn load_entries(&self, session_id: &SessionId) -> Result<Vec<SessionEntry>, StoreError> {
        self.0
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

struct StubSandbox;

#[async_trait]
impl ExecutionSandbox for StubSandbox {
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

struct FixedProvider(&'static str);

#[async_trait]
impl ModelProvider for FixedProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    async fn stream(
        &self,
        _request: ModelRequest,
    ) -> Result<
        crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
        ProviderError,
    > {
        Ok(Box::pin(stream::iter(vec![
            Ok(ModelStreamEvent::TextDelta(self.0.to_owned())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ])))
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn reconfigure_swaps_same_model_without_model_changed_and_records_when_model_changes() {
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let deps = RuntimeDeps {
        provider: Arc::new(FixedProvider("initial")),
        store: Arc::clone(&store) as Arc<dyn SessionStore>,
        sandbox: Arc::new(StubSandbox),
        registry: Arc::new(ToolRegistry::new()),
        policy: PolicyEngine::safe_defaults(),
        hooks: Vec::new(),
        compactor: Arc::new(DeterministicCompactor),
        estimator: Arc::new(HeuristicTokenEstimator),
    };
    let cfg = RuntimeConfig::new("model-a", "sys", ".");
    let (handle, mut events) = AgentRuntime::spawn_new(cfg, deps).await.unwrap();
    let sid = handle.session_id();
    assert!(matches!(
        events.recv().await,
        Some(AgentEvent::SessionReady { .. })
    ));

    // 1. 同模型热重载不应向日志追加 ModelChanged
    handle
        .reconfigure(RuntimeReconfigSpec {
            model_id: "model-a".to_owned(),
            provider_id: None,
            provider: Arc::new(FixedProvider("reloaded")),
            compactor: Arc::new(DeterministicCompactor),
            budget: ContextBudget {
                context_window: 500_000,
                ..ContextBudget::default()
            },
            max_tokens: 4096,
            thinking: ThinkingConfig::disabled(),
            cache_ttl: CacheTtl::Extended,
            max_turn_steps: Some(12),
            max_turn_duration: None,
            max_provider_retries: None,
            max_token_continuations: None,
            max_todo_closure_nudges: None,
            doom_loop_warn_threshold: None,
            doom_loop_break_threshold: None,
            no_progress_warn_threshold: None,
            no_progress_break_threshold: None,
            max_consecutive_error_steps: None,
            synthesize_on_max_steps: None,
            restore_mode_on_fork: None,
            restore_bypass_modes_on_fork: None,
            read_only_locked: None,
            lock_model_on_fork: None,
            lock_thinking_on_fork: None,
            record_audit_entries: true,
            registry: None,
            sandbox: Some((Arc::new(StubSandbox), true)),
            policy: None,
            reviewer: None,
        })
        .await
        .unwrap();

    let entries_after_same = store.load_entries(&sid).await.unwrap();
    assert_eq!(entries_after_same.len(), 1);
    assert!(matches!(
        entries_after_same[0].payload,
        EntryPayload::SessionCreated { .. }
    ));
    let snap = handle.snapshot().await.unwrap();
    assert_eq!(snap.budget.context_window, 500_000);

    // 验证新 Provider 已被使用
    handle.prompt("hi").await.unwrap();
    let mut got_text = String::new();
    while let Some(evt) = events.recv().await {
        match evt {
            AgentEvent::ModelTextDelta { delta, .. } => got_text.push_str(&delta),
            AgentEvent::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    assert_eq!(got_text, "reloaded");

    // 2. 切换不同模型时写入 ModelChanged 并发射事件
    handle.reconfigure(model_b_spec()).await.unwrap();

    assert!(matches!(
        events.recv().await,
        Some(AgentEvent::ModelChanged { ref previous, ref current })
            if previous == "model-a" && current == "model-b"
    ));
    let entries_after_diff = store.load_entries(&sid).await.unwrap();
    assert!(
        entries_after_diff
            .iter()
            .any(|e| matches!(e.payload, EntryPayload::ModelChanged { .. }))
    );
    let _ = handle.shutdown().await;
}

type CapturedRequests = Arc<Mutex<Vec<(String, Vec<Message>)>>>;

struct CapturePromptProvider {
    captured: CapturedRequests,
    reply: &'static str,
}

#[async_trait]
impl ModelProvider for CapturePromptProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<crate::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError>
    {
        self.captured
            .lock()
            .await
            .push((request.system_prompt, request.messages));
        Ok(Box::pin(futures::stream::iter(vec![
            Ok(ModelStreamEvent::TextDelta(self.reply.to_owned())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ])))
    }
}

struct SlowTool {
    sleep: Duration,
    override_timeout: Option<Duration>,
}

#[async_trait]
impl crate::ports::Tool for SlowTool {
    fn spec(&self) -> medal_protocol::ToolSpec {
        medal_protocol::ToolSpec {
            name: "slow_tool".to_owned(),
            description: "test slow tool".to_owned(),
            input_schema: serde_json::json!({"type": "object"}),
            concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
            capability: medal_protocol::CapabilityKind::FsRead,
        }
    }

    async fn execute(
        &self,
        _ctx: crate::ports::ToolContext,
        _input: serde_json::Value,
    ) -> Result<crate::ports::ToolOutput, crate::error::ToolError> {
        tokio::time::sleep(self.sleep).await;
        Ok(crate::ports::ToolOutput::text("completed"))
    }

    fn max_timeout(&self) -> Option<Duration> {
        self.override_timeout
    }
}

struct SingleToolCallProvider {
    called: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl ModelProvider for SingleToolCallProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    async fn stream(
        &self,
        _request: ModelRequest,
    ) -> Result<crate::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError>
    {
        if self.called.swap(true, std::sync::atomic::Ordering::SeqCst) {
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta("done".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])))
        } else {
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(ModelStreamEvent::ToolCallStart {
                    id: ToolCallId::new("call_slow").unwrap(),
                    name: "slow_tool".to_owned(),
                }),
                Ok(ModelStreamEvent::ToolCallArgsDelta {
                    id: ToolCallId::new("call_slow").unwrap(),
                    delta: "{}".to_owned(),
                }),
                Ok(ModelStreamEvent::ToolCallEnd {
                    id: ToolCallId::new("call_slow").unwrap(),
                }),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::ToolUse,
                }),
            ])))
        }
    }
}

#[tokio::test]
async fn update_system_prompt_applies_live_and_plan_mode_appends_guidance() {
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let deps = RuntimeDeps {
        provider: Arc::new(CapturePromptProvider {
            captured: Arc::clone(&captured),
            reply: "ok",
        }),
        store: Arc::clone(&store) as Arc<dyn SessionStore>,
        sandbox: Arc::new(StubSandbox),
        registry: Arc::new(ToolRegistry::new()),
        policy: PolicyEngine::safe_defaults(),
        hooks: Vec::new(),
        compactor: Arc::new(DeterministicCompactor),
        estimator: Arc::new(HeuristicTokenEstimator),
    };
    let mut cfg = RuntimeConfig::new("model-a", "initial-sys", ".");
    // 模拟 ResumePrompt::Append 场景，验证 update_system_prompt 不会重复保留旧 suffix
    cfg.projection.system_prompt_suffix = Some("appended-once".to_owned());
    let (handle, mut events) = AgentRuntime::spawn_new(cfg, deps).await.unwrap();
    let _ = events.recv().await;

    handle
        .update_system_prompt("reloaded-sys\n\nappended-once".to_owned())
        .await
        .unwrap();
    handle.set_policy_mode(PolicyMode::Plan).await.unwrap();
    let _ = events.recv().await; // PolicyModeChanged

    handle.prompt("plan this").await.unwrap();
    while let Some(evt) = events.recv().await {
        if matches!(evt, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }

    let prompts = captured.lock().await;
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].0, "reloaded-sys\n\nappended-once");
    assert_eq!(prompts[0].0.matches("appended-once").count(), 1);
    // Plan 模式通过尾部用户消息 <system_reminder> 注入指令，保持 system_prompt 字节稳定不击穿缓存
    assert!(!prompts[0].0.contains("read-only Plan mode"));
    let plan_msg_dump = format!("{:?}", prompts[0].1.last());
    assert!(plan_msg_dump.contains("<system_reminder>"));
    assert!(plan_msg_dump.contains("read-only Plan mode"));

    drop(prompts);
    handle.set_policy_mode(PolicyMode::Standard).await.unwrap();
    let _ = events.recv().await;
    handle.prompt("now act").await.unwrap();
    while let Some(evt) = events.recv().await {
        if matches!(evt, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }
    let prompts = captured.lock().await;
    assert_eq!(prompts[1].0, "reloaded-sys\n\nappended-once");
    let std_msg_dump = format!("{:?}", prompts[1].1.last());
    assert!(!std_msg_dump.contains("<system_reminder>"));
    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn tool_max_timeout_overrides_default_pipeline_timeout() {
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(SlowTool {
        sleep: Duration::from_millis(120),
        override_timeout: Some(Duration::from_secs(2)),
    }))
    .unwrap();
    let deps = RuntimeDeps {
        provider: Arc::new(SingleToolCallProvider {
            called: std::sync::atomic::AtomicBool::new(false),
        }),
        store,
        sandbox: Arc::new(StubSandbox),
        registry: Arc::new(reg),
        policy: PolicyEngine::safe_defaults(),
        hooks: Vec::new(),
        compactor: Arc::new(DeterministicCompactor),
        estimator: Arc::new(HeuristicTokenEstimator),
    };
    let mut cfg = RuntimeConfig::new("model-a", "sys", ".");
    // 默认超时设为极短 40ms，验证工具声明的 2s 上限可避免被管线提前杀死
    cfg.default_tool_timeout = Duration::from_millis(40);
    let (handle, mut events) = AgentRuntime::spawn_new(cfg, deps).await.unwrap();
    let _ = events.recv().await;

    handle.prompt("run slow").await.unwrap();
    let mut tool_ok = false;
    while let Some(evt) = events.recv().await {
        match evt {
            AgentEvent::ToolFinished {
                is_error,
                output_preview,
                ..
            } => {
                assert!(!is_error, "expected success, got: {output_preview}");
                assert!(output_preview.contains("completed"));
                tool_ok = true;
            }
            AgentEvent::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    assert!(tool_ok);
    let _ = handle.shutdown().await;
}

struct FailingCompactor;

#[async_trait]
impl CompactionStrategy for FailingCompactor {
    async fn compact(
        &self,
        _request: CompactionRequest,
        _cancel: CancellationToken,
    ) -> Result<crate::ports::CompactionResult, CoreError> {
        Err(CoreError::Provider(ProviderError::Transient {
            status: Some(503),
            message: "compactor upstream temporarily unavailable".to_owned(),
        }))
    }
}

#[tokio::test]
async fn proactive_compaction_transient_error_degrades_gracefully_and_continues_turn() {
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let deps = RuntimeDeps {
        provider: Arc::new(FixedProvider("still healthy")),
        store,
        sandbox: Arc::new(StubSandbox),
        registry: Arc::new(ToolRegistry::new()),
        policy: PolicyEngine::safe_defaults(),
        hooks: Vec::new(),
        compactor: Arc::new(FailingCompactor),
        estimator: Arc::new(HeuristicTokenEstimator),
    };
    let mut cfg = RuntimeConfig::new("model-a", "sys", ".");
    cfg.budget = ContextBudget {
        context_window: 240,
        reserve_output_tokens: 40,
        compaction_threshold_percent: 50, // trigger at 100 tokens
        max_compaction_trigger_tokens: None,
    };
    let (handle, mut events) = AgentRuntime::spawn_new(cfg, deps).await.unwrap();
    let _ = events.recv().await;

    // Turn 1: 积累历史使 Turn 2 触发主动压缩
    handle.prompt("hello ".repeat(80)).await.unwrap();
    while let Some(evt) = events.recv().await {
        if matches!(evt, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }

    // Turn 2: 主动压缩失败不应中止 Turn，应发出可恢复警告并继续完成回复
    handle.prompt("second turn").await.unwrap();
    let mut saw_warning = false;
    let mut got_text = String::new();
    let mut final_stop = None;
    while let Some(evt) = events.recv().await {
        match evt {
            AgentEvent::Error {
                turn_id: None,
                recoverable: true,
                message,
                ..
            } if message.contains("proactive compaction failed") => {
                saw_warning = true;
            }
            AgentEvent::ModelTextDelta { delta, .. } => got_text.push_str(&delta),
            AgentEvent::TurnCompleted { stop_reason, .. } => {
                final_stop = Some(stop_reason);
                break;
            }
            _ => {}
        }
    }
    assert!(saw_warning);
    assert_eq!(got_text, "still healthy");
    assert_eq!(final_stop, Some(StopReason::EndTurn));
    let _ = handle.shutdown().await;
}

struct OverflowThenCaptureProvider {
    step: std::sync::atomic::AtomicUsize,
    captured: Mutex<Vec<ModelRequest>>,
}

#[async_trait]
impl ModelProvider for OverflowThenCaptureProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<crate::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError>
    {
        self.captured.lock().await.push(request);
        let n = self.step.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match n {
            0 => Ok(Box::pin(stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta("turn 1 ok".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]))),
            1 => Err(ProviderError::ContextOverflow {
                prompt_tokens: Some(250_000),
                limit: Some(200_000),
                message: "too long".to_owned(),
            }),
            _ => Ok(Box::pin(stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta("turn 2 recovered".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]))),
        }
    }
}

#[tokio::test]
async fn overflow_compaction_preserves_triggering_newest_user_message() {
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let provider = Arc::new(OverflowThenCaptureProvider {
        step: std::sync::atomic::AtomicUsize::new(0),
        captured: Mutex::new(Vec::new()),
    });
    let deps = RuntimeDeps {
        provider: Arc::clone(&provider) as Arc<dyn ModelProvider>,
        store,
        sandbox: Arc::new(StubSandbox),
        registry: Arc::new(ToolRegistry::new()),
        policy: PolicyEngine::safe_defaults(),
        hooks: Vec::new(),
        compactor: Arc::new(DeterministicCompactor),
        estimator: Arc::new(HeuristicTokenEstimator),
    };
    let (handle, mut events) =
        AgentRuntime::spawn_new(RuntimeConfig::new("model-a", "sys", "."), deps)
            .await
            .unwrap();
    let _ = events.recv().await;

    handle.prompt("old turn context").await.unwrap();
    while let Some(evt) = events.recv().await {
        if matches!(evt, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }

    handle
        .prompt("UNIQUE_TRIGGERING_USER_REQUEST_42")
        .await
        .unwrap();
    while let Some(evt) = events.recv().await {
        if matches!(evt, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }

    let captured = provider.captured.lock().await;
    assert_eq!(captured.len(), 3);
    let retry_msgs = &captured[2].messages;
    assert!(retry_msgs.len() >= 2);
    assert!(format!("{:?}", retry_msgs[0]).contains("Conversation Summary"));
    assert_eq!(
        retry_msgs.last(),
        Some(&Message::user_text("UNIQUE_TRIGGERING_USER_REQUEST_42"))
    );
    let _ = handle.shutdown().await;
}

#[test]
fn find_safe_proactive_cut_does_not_deadlock_on_orphan_tool_use() {
    let root = SessionEntry::new(
        None,
        10,
        EntryPayload::SessionCreated {
            model: "m".to_owned(),
            provider: None,
            system_prompt: "s".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let u1 = SessionEntry::new(
        Some(root.id),
        20,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("turn 1")],
        },
    );
    // 模拟中断遗留的无 ToolResults 孤儿 ToolUse
    let orphan_tool_use = SessionEntry::new(
        Some(u1.id),
        30,
        EntryPayload::AssistantMessage {
            turn_id: TurnId::new(),
            content: vec![ContentBlock::ToolUse {
                id: ToolCallId::new("orphan_call").unwrap(),
                name: "read_file".to_owned(),
                input: json!({}),
            }],
            usage: TokenUsage::default(),
            stop_reason: StopReason::ToolUse,
        },
    );
    let u2 = SessionEntry::new(
        Some(orphan_tool_use.id),
        40,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("turn 2")],
        },
    );
    let tail = vec![&u1, &orphan_tool_use, &u2];
    assert_eq!(find_safe_proactive_cut(&tail, u2.id), Some(2));
}

struct ScriptedStreamProvider {
    responses: Mutex<VecDeque<Vec<Result<ModelStreamEvent, ProviderError>>>>,
}

#[async_trait]
impl ModelProvider for ScriptedStreamProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    async fn stream(
        &self,
        _request: ModelRequest,
    ) -> Result<crate::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError>
    {
        let items = self.responses.lock().await.pop_front().unwrap();
        Ok(Box::pin(stream::iter(items)))
    }
}

#[tokio::test]
async fn consume_model_stream_handles_max_tokens_partial_tool_call_gracefully() {
    let store1 = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let p1 = Arc::new(ScriptedStreamProvider {
        responses: Mutex::new(VecDeque::from([vec![
            Ok(ModelStreamEvent::TextDelta("partial answer ".to_owned())),
            Ok(ModelStreamEvent::ToolCallStart {
                id: ToolCallId::new("cut_call").unwrap(),
                name: "slow_tool".to_owned(),
            }),
            Ok(ModelStreamEvent::ToolCallArgsDelta {
                id: ToolCallId::new("cut_call").unwrap(),
                delta: "{\"path\":\"trunc".to_owned(),
            }),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::MaxTokens,
            }),
        ]])),
    });
    let mut reg1 = ToolRegistry::new();
    reg1.register(Arc::new(SlowTool {
        sleep: Duration::from_millis(1),
        override_timeout: None,
    }))
    .unwrap();
    let mut cfg1 = RuntimeConfig::new("m", "s", ".");
    cfg1.max_token_continuations = 0;
    let (handle1, mut rx1) = AgentRuntime::spawn_new(
        cfg1,
        RuntimeDeps {
            provider: p1,
            store: store1,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(reg1),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let _ = rx1.recv().await;
    handle1.prompt("trigger max_tokens").await.unwrap();
    let mut stop1 = None;
    let mut saw_tool_started = false;
    while let Some(evt) = rx1.recv().await {
        match evt {
            AgentEvent::ToolStarted { .. } => saw_tool_started = true,
            AgentEvent::TurnCompleted { stop_reason, .. } => {
                stop1 = Some(stop_reason);
                break;
            }
            _ => {}
        }
    }
    assert_eq!(stop1, Some(StopReason::MaxTokens));
    assert!(!saw_tool_started);
    let _ = handle1.shutdown().await;
}

#[tokio::test]
async fn consume_model_stream_normalizes_end_turn_with_complete_tool_calls() {
    let store2 = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let p2 = Arc::new(ScriptedStreamProvider {
        responses: Mutex::new(VecDeque::from([
            vec![
                Ok(ModelStreamEvent::ToolCallStart {
                    id: ToolCallId::new("ok_call").unwrap(),
                    name: "slow_tool".to_owned(),
                }),
                Ok(ModelStreamEvent::ToolCallArgsDelta {
                    id: ToolCallId::new("ok_call").unwrap(),
                    delta: "{}".to_owned(),
                }),
                Ok(ModelStreamEvent::ToolCallEnd {
                    id: ToolCallId::new("ok_call").unwrap(),
                }),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ],
            vec![
                Ok(ModelStreamEvent::TextDelta("tool finished ok".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ],
        ])),
    });
    let mut reg2 = ToolRegistry::new();
    reg2.register(Arc::new(SlowTool {
        sleep: Duration::from_millis(1),
        override_timeout: None,
    }))
    .unwrap();
    let (handle2, mut rx2) = AgentRuntime::spawn_new(
        RuntimeConfig::new("m", "s", "."),
        RuntimeDeps {
            provider: p2,
            store: store2,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(reg2),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let _ = rx2.recv().await;
    handle2.prompt("gateway stop with tool").await.unwrap();
    let mut executed = false;
    let mut stop2 = None;
    while let Some(evt) = rx2.recv().await {
        match evt {
            AgentEvent::ToolFinished {
                is_error: false,
                output_preview,
                ..
            } if output_preview.contains("completed") => {
                executed = true;
            }
            AgentEvent::TurnCompleted { stop_reason, .. } => {
                stop2 = Some(stop_reason);
                break;
            }
            _ => {}
        }
    }
    assert!(executed);
    assert_eq!(stop2, Some(StopReason::EndTurn));
    let _ = handle2.shutdown().await;
}

#[test]
fn find_safe_overflow_cut_preserves_latest_tool_results_step() {
    let t = TurnId::new();
    let u1 = SessionEntry::new(
        None,
        10,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("investigate")],
        },
    );
    let a1 = SessionEntry::new(
        Some(u1.id),
        20,
        EntryPayload::AssistantMessage {
            turn_id: t,
            content: vec![ContentBlock::ToolUse {
                id: ToolCallId::new("c1").unwrap(),
                name: "read".to_owned(),
                input: json!({}),
            }],
            usage: TokenUsage::default(),
            stop_reason: StopReason::ToolUse,
        },
    );
    let tr1 = SessionEntry::new(
        Some(a1.id),
        30,
        EntryPayload::ToolResults {
            turn_id: t,
            results: vec![ContentBlock::tool_result_text(
                ToolCallId::new("c1").unwrap(),
                "step1",
                false,
            )],
            delegated_usage: TokenUsage::default(),
        },
    );
    let a2 = SessionEntry::new(
        Some(tr1.id),
        40,
        EntryPayload::AssistantMessage {
            turn_id: t,
            content: vec![ContentBlock::ToolUse {
                id: ToolCallId::new("c2").unwrap(),
                name: "read".to_owned(),
                input: json!({}),
            }],
            usage: TokenUsage::default(),
            stop_reason: StopReason::ToolUse,
        },
    );
    let tr2 = SessionEntry::new(
        Some(a2.id),
        50,
        EntryPayload::ToolResults {
            turn_id: t,
            results: vec![ContentBlock::tool_result_text(
                ToolCallId::new("c2").unwrap(),
                "latest_result",
                false,
            )],
            delegated_usage: TokenUsage::default(),
        },
    );
    let tail = vec![&u1, &a1, &tr1, &a2, &tr2];
    // 应保留最新的 (a2, tr2) 对，只压缩 [u1, a1, tr1]
    assert_eq!(find_safe_overflow_cut(&tail, u1.id), Some(3));
}

struct GateTool {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl crate::ports::Tool for GateTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "slow_tool".to_owned(),
            description: "gate".to_owned(),
            input_schema: json!({"type": "object"}),
            concurrency: medal_protocol::ConcurrencySafety::ReadOnlyParallel,
            capability: medal_protocol::CapabilityKind::FsRead,
        }
    }

    async fn execute(
        &self,
        _ctx: crate::ports::ToolContext,
        _input: Value,
    ) -> Result<crate::ports::ToolOutput, crate::error::ToolError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(crate::ports::ToolOutput::text("ok"))
    }
}

#[tokio::test]
async fn mid_turn_config_commands_do_not_interleave_tool_use_and_results() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());

    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(GateTool {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    }))
    .unwrap();
    let (handle, mut events) = AgentRuntime::spawn_new(
        RuntimeConfig::new("m", "s", "."),
        RuntimeDeps {
            provider: Arc::new(SingleToolCallProvider {
                called: std::sync::atomic::AtomicBool::new(false),
            }),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(reg),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let sid = handle.session_id();
    let _ = events.recv().await;

    handle.prompt("start").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .unwrap();

    let (tx, mut written) = tokio::sync::oneshot::channel();
    let write = RuntimeWrite::new(move || {
        tx.send(()).unwrap();
        Ok(|| Ok(()))
    });
    assert!(
        handle
            .apply_setting_with_write(LiveSetting::PolicyMode(PolicyMode::Plan), Some(write))
            .await
            .is_err()
    );
    assert_eq!(
        written.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
    handle.set_policy_mode(PolicyMode::AutoEdit).await.unwrap();
    handle
        .set_thinking(ThinkingConfig::adaptive(
            medal_protocol::ReasoningEffort::High,
        ))
        .await
        .unwrap();
    assert_eq!(
        handle.rename_confirmed("deferred title").await.unwrap(),
        None
    );

    release.notify_one();
    let mut saw_renamed = false;
    while let Some(evt) = events.recv().await {
        match evt {
            AgentEvent::SessionRenamed { title } if title == "deferred title" => {
                saw_renamed = true;
            }
            AgentEvent::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    assert!(saw_renamed);

    // 验证 AssistantMessage(ToolUse) 紧邻 ToolResults，配置变更节点统一落在 Turn 尾部
    let entries = store.load_entries(&sid).await.unwrap();
    let asst_tool_pos = entries
        .iter()
        .position(|e| matches!(e.payload, EntryPayload::AssistantMessage { .. }))
        .unwrap();
    assert!(matches!(
        entries[asst_tool_pos + 1].payload,
        EntryPayload::ToolResults { .. }
    ));
    assert!(
        entries
            .iter()
            .any(|e| matches!(e.payload, EntryPayload::PolicyModeChanged { .. }))
    );
    assert!(
        entries
            .iter()
            .any(|e| matches!(e.payload, EntryPayload::ThinkingChanged { .. }))
    );
    assert!(
        entries
            .iter()
            .any(|e| matches!(e.payload, EntryPayload::SessionRenamed { .. }))
    );
    let _ = handle.shutdown().await;
}

#[tokio::test]
async fn max_tokens_truncated_tool_call_with_active_thinking_emits_notice_and_text_block() {
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let provider = Arc::new(ScriptedStreamProvider {
        responses: Mutex::new(VecDeque::from([vec![
            Ok(ModelStreamEvent::ThinkingDelta(
                "reasoning before tool".to_owned(),
            )),
            Ok(ModelStreamEvent::ThinkingSignature("sig_123".to_owned())),
            Ok(ModelStreamEvent::ToolCallStart {
                id: ToolCallId::new("cut_call").unwrap(),
                name: "slow_tool".to_owned(),
            }),
            Ok(ModelStreamEvent::ToolCallArgsDelta {
                id: ToolCallId::new("cut_call").unwrap(),
                delta: "{\"path\":\"trunc".to_owned(),
            }),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::MaxTokens,
            }),
        ]])),
    });
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(SlowTool {
        sleep: Duration::from_millis(1),
        override_timeout: None,
    }))
    .unwrap();
    let mut cfg_mt = RuntimeConfig::new("m", "s", ".");
    cfg_mt.max_token_continuations = 0;
    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg_mt,
        RuntimeDeps {
            provider,
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(reg),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let sid = handle.session_id();
    let _ = rx.recv().await;

    handle
        .prompt("trigger max_tokens with thinking")
        .await
        .unwrap();
    let mut streamed_text = String::new();
    let mut stop = None;
    while let Some(evt) = rx.recv().await {
        match evt {
            AgentEvent::ModelTextDelta { delta, .. } => streamed_text.push_str(&delta),
            AgentEvent::TurnCompleted { stop_reason, .. } => {
                stop = Some(stop_reason);
                break;
            }
            _ => {}
        }
    }

    assert_eq!(stop, Some(StopReason::MaxTokens));
    assert!(streamed_text.contains("Response truncated at max_tokens"));

    let entries = store.load_entries(&sid).await.unwrap();
    let asst = entries
        .iter()
        .find_map(|e| match &e.payload {
            EntryPayload::AssistantMessage { content, .. } => Some(content),
            _ => None,
        })
        .unwrap();
    assert!(
        asst.iter()
            .any(|b| matches!(b, ContentBlock::Thinking { .. }))
    );
    assert!(asst.iter().any(|b| matches!(
        b,
        ContentBlock::Text { text } if text.contains("Response truncated at max_tokens")
    )));
    let _ = handle.shutdown().await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn fork_preserves_usage_anchor_invalidation_when_system_prompt_override_is_active() {
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let provider = Arc::new(ScriptedStreamProvider {
        responses: Mutex::new(VecDeque::from([
            vec![
                Ok(ModelStreamEvent::TextDelta("turn 1".to_owned())),
                Ok(ModelStreamEvent::Usage(TokenUsage {
                    input_tokens: 1_500,
                    output_tokens: 20,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                })),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ],
            vec![
                Ok(ModelStreamEvent::TextDelta("turn 2".to_owned())),
                Ok(ModelStreamEvent::Usage(TokenUsage {
                    input_tokens: 1_800,
                    output_tokens: 25,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                })),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ],
            vec![
                Ok(ModelStreamEvent::TextDelta("forked turn".to_owned())),
                Ok(ModelStreamEvent::Usage(TokenUsage {
                    input_tokens: 2_100,
                    output_tokens: 30,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                })),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ],
        ])),
    });
    let (handle, mut events) = AgentRuntime::spawn_new(
        RuntimeConfig::new("m", "original-sys", "."),
        RuntimeDeps {
            provider,
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let _ = events.recv().await;

    handle.prompt("first turn").await.unwrap();
    while let Some(evt) = events.recv().await {
        if matches!(evt, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }
    let after_turn1 = handle.snapshot().await.unwrap();
    let fork_target = after_turn1.head_entry_id.unwrap();
    assert_eq!(
        after_turn1.context.estimate_source,
        crate::context::TokenEstimateSource::AnchoredUsage
    );

    // 更新系统提示词后跑第二轮，再回退分叉到第一轮（第一轮的 usage 是在旧系统提示词下测得的）
    handle
        .update_system_prompt("updated-much-longer-system-prompt".to_owned())
        .await
        .unwrap();
    handle.prompt("second turn").await.unwrap();
    while let Some(evt) = events.recv().await {
        if matches!(evt, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }

    handle.fork(fork_target).await.unwrap();
    while let Some(evt) = events.recv().await {
        if matches!(evt, AgentEvent::SessionForked { .. }) {
            break;
        }
    }
    let after_fork = handle.snapshot().await.unwrap();
    assert_eq!(
        after_fork.context.estimate_source,
        crate::context::TokenEstimateSource::Heuristic
    );

    // 在分叉分支上完成一轮新推理后，恢复 AnchoredUsage
    handle.prompt("on forked branch").await.unwrap();
    while let Some(evt) = events.recv().await {
        if matches!(evt, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }
    let after_fork_turn = handle.snapshot().await.unwrap();
    assert_eq!(
        after_fork_turn.context.estimate_source,
        crate::context::TokenEstimateSource::AnchoredUsage
    );
    let _ = handle.shutdown().await;
}

struct CaptureModelProvider {
    models: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl ModelProvider for CaptureModelProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<crate::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError>
    {
        self.models.lock().await.push(request.model);
        Ok(Box::pin(futures::stream::iter(vec![
            Ok(ModelStreamEvent::TextDelta("ok".to_owned())),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ])))
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn fork_respects_security_and_lock_policies_and_updates_projection_model_override() {
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let root_thinking = ThinkingConfig::adaptive(medal_protocol::ReasoningEffort::High);
    let mut cfg = RuntimeConfig::new("claude-sonnet-5-6", "sys", ".").with_provider("anthropic");
    cfg.projection.thinking = root_thinking.clone();

    let (h0, mut rx0) = AgentRuntime::spawn_new(
        cfg,
        RuntimeDeps {
            provider: Arc::new(FixedProvider("ok")),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults().with_mode(PolicyMode::BypassApprovals),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let sid = h0.session_id();
    let _ = rx0.recv().await;
    let root_id = store.load_entries(&sid).await.unwrap()[0].id;

    // 切到 Plan + 新模型 + 关闭思考，形成历史分叉点
    h0.set_policy_mode(PolicyMode::Plan).await.unwrap();
    let _ = rx0.recv().await;
    h0.switch_model(ModelSwitchSpec {
        model_id: "gpt-6.3-astra".to_owned(),
        provider_id: Some("openai".to_owned()),
        provider: Arc::new(FixedProvider("ok")),
        compactor: Arc::new(DeterministicCompactor),
        budget: ContextBudget::default(),
        max_tokens: 4096,
        thinking: ThinkingConfig::disabled(),
        cache_ttl: CacheTtl::Standard,
        registry: None,
    })
    .await
    .unwrap();
    let _ = rx0.recv().await;
    let _ = h0.shutdown().await;

    // 场景 1：恢复时开启 read_only_locked + lock_model_on_fork + use_saved_thinking=false ->
    // fork 回 root 绝不能提权到 BypassApprovals、绝不能覆写锁定的模型或思考配置
    let locked_thinking = ThinkingConfig::adaptive(medal_protocol::ReasoningEffort::Low);
    let mut locked_cfg =
        RuntimeConfig::new("locked-model", "sys", ".").with_provider("locked-prov");
    locked_cfg.projection.thinking = locked_thinking.clone();
    locked_cfg.use_saved_thinking = false;
    locked_cfg.read_only_locked = true;
    locked_cfg.lock_model_on_fork = true;
    locked_cfg.lock_thinking_on_fork = true;

    let (h1, mut rx1) = AgentRuntime::resume(
        sid,
        locked_cfg,
        RuntimeDeps {
            provider: Arc::new(FixedProvider("ok")),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults().with_mode(PolicyMode::Plan),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let _ = rx1.recv().await;
    h1.fork(root_id).await.unwrap();
    while let Some(evt) = rx1.recv().await {
        if matches!(evt, AgentEvent::SessionForked { .. }) {
            break;
        }
    }
    let snap1 = h1.snapshot().await.unwrap();
    assert_eq!(snap1.policy_mode, PolicyMode::Plan);
    assert_eq!(snap1.model, "locked-model");
    assert_eq!(snap1.provider.as_deref(), Some("locked-prov"));
    assert_eq!(snap1.thinking, locked_thinking);
    let _ = h1.shutdown().await;

    // 场景 2：未锁模型，但 sandbox_enabled=false -> fork 回 BypassApprovals 必须跳过提权，
    // 且模型回退时同步更新 projection.model_override，后续真实模型请求发往回退后的模型
    let sent_models = Arc::new(Mutex::new(Vec::new()));
    let mut nosb_cfg = RuntimeConfig::new("gpt-6.3-astra", "sys", ".").with_provider("openai");
    nosb_cfg.sandbox_enabled = false;
    nosb_cfg.restore_mode_on_fork = true;
    nosb_cfg.restore_bypass_modes_on_fork = true;

    // 先构造独立的新会话用于场景 2，避免场景 1 的 BranchSwitched 影响初始头指针
    let store2 = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let (h2_init, mut rx2_init) = AgentRuntime::spawn_new(
        RuntimeConfig::new("claude-sonnet-5-6", "sys", ".").with_provider("anthropic"),
        RuntimeDeps {
            provider: Arc::new(FixedProvider("ok")),
            store: Arc::clone(&store2) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults().with_mode(PolicyMode::BypassApprovals),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let sid2 = h2_init.session_id();
    let _ = rx2_init.recv().await;
    let root2 = store2.load_entries(&sid2).await.unwrap()[0].id;
    h2_init.set_policy_mode(PolicyMode::Standard).await.unwrap();
    let _ = rx2_init.recv().await;
    h2_init
        .switch_model(ModelSwitchSpec {
            model_id: "gpt-6.3-astra".to_owned(),
            provider_id: Some("openai".to_owned()),
            provider: Arc::new(FixedProvider("ok")),
            compactor: Arc::new(DeterministicCompactor),
            budget: ContextBudget::default(),
            max_tokens: 4096,
            thinking: ThinkingConfig::disabled(),
            cache_ttl: CacheTtl::Standard,
            registry: None,
        })
        .await
        .unwrap();
    let _ = rx2_init.recv().await;
    let _ = h2_init.shutdown().await;

    let (h2, mut rx2) = AgentRuntime::resume(
        sid2,
        nosb_cfg,
        RuntimeDeps {
            provider: Arc::new(CaptureModelProvider {
                models: Arc::clone(&sent_models),
            }),
            store: Arc::clone(&store2) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults().with_mode(PolicyMode::Standard),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let _ = rx2.recv().await;
    h2.fork(root2).await.unwrap();
    while let Some(evt) = rx2.recv().await {
        if matches!(evt, AgentEvent::SessionForked { .. }) {
            break;
        }
    }
    let snap2 = h2.snapshot().await.unwrap();
    assert_eq!(snap2.policy_mode, PolicyMode::Standard);
    assert_eq!(snap2.model, "claude-sonnet-5-6");
    h2.prompt("check projected model").await.unwrap();
    while let Some(evt) = rx2.recv().await {
        if matches!(evt, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }
    assert_eq!(
        sent_models.lock().await.as_slice(),
        &["claude-sonnet-5-6".to_owned()]
    );
    let _ = h2.shutdown().await;
}

#[tokio::test]
async fn reconfigure_record_audit_entries_false_suppresses_spurious_model_changed_and_clears_stale_provider()
 {
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let (handle, mut events) = AgentRuntime::spawn_new(
        RuntimeConfig::new("claude-sonnet-5-6", "sys", ".").with_provider("anthropic"),
        RuntimeDeps {
            provider: Arc::new(FixedProvider("ok")),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let sid = handle.session_id();
    let _ = events.recv().await;

    // 1. record_audit_entries = false 且同步切换不同模型并省略 provider_id ->
    //    不写 ModelChanged 节点，且清理旧的 "anthropic" provider 防止残留污染
    handle
        .reconfigure(RuntimeReconfigSpec {
            model_id: "gpt-6.3-astra".to_owned(),
            provider_id: None,
            provider: Arc::new(FixedProvider("ok2")),
            compactor: Arc::new(DeterministicCompactor),
            budget: ContextBudget::default(),
            max_tokens: 4096,
            thinking: ThinkingConfig::disabled(),
            cache_ttl: CacheTtl::Standard,
            max_turn_steps: None,
            max_turn_duration: Some(Some(Duration::from_secs(30))),
            max_provider_retries: Some(2),
            max_token_continuations: Some(1),
            max_todo_closure_nudges: Some(1),
            doom_loop_warn_threshold: Some(4),
            doom_loop_break_threshold: Some(6),
            no_progress_warn_threshold: Some(5),
            no_progress_break_threshold: Some(9),
            max_consecutive_error_steps: Some(7),
            synthesize_on_max_steps: Some(false),
            restore_mode_on_fork: Some(false),
            restore_bypass_modes_on_fork: Some(false),
            read_only_locked: Some(true),
            lock_model_on_fork: Some(true),
            lock_thinking_on_fork: Some(true),
            record_audit_entries: false,
            registry: None,
            sandbox: None,
            policy: None,
            reviewer: None,
        })
        .await
        .unwrap();

    let entries = store.load_entries(&sid).await.unwrap();
    assert_eq!(
        entries.len(),
        1,
        "record_audit_entries=false must not append ModelChanged"
    );
    let snap = handle.snapshot().await.unwrap();
    assert_eq!(snap.model, "gpt-6.3-astra");
    assert_eq!(snap.provider, None);
    let _ = handle.shutdown().await;
}

fn model_b_spec() -> RuntimeReconfigSpec {
    RuntimeReconfigSpec {
        model_id: "model-b".to_owned(),
        provider_id: Some("openai".to_owned()),
        provider: Arc::new(FixedProvider("b-reply")),
        compactor: Arc::new(DeterministicCompactor),
        budget: ContextBudget::default(),
        max_tokens: 8192,
        thinking: ThinkingConfig::disabled(),
        cache_ttl: CacheTtl::Standard,
        max_turn_steps: Some(20),
        max_turn_duration: None,
        max_provider_retries: None,
        max_token_continuations: None,
        max_todo_closure_nudges: None,
        doom_loop_warn_threshold: None,
        doom_loop_break_threshold: None,
        no_progress_warn_threshold: None,
        no_progress_break_threshold: None,
        max_consecutive_error_steps: None,
        synthesize_on_max_steps: None,
        restore_mode_on_fork: None,
        restore_bypass_modes_on_fork: None,
        read_only_locked: None,
        lock_model_on_fork: None,
        lock_thinking_on_fork: None,
        record_audit_entries: true,
        registry: None,
        sandbox: None,
        policy: None,
        reviewer: None,
    }
}

#[tokio::test]
async fn reconfiguration_is_atomic_and_does_not_wait_for_event_capacity() {
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let mut cfg = RuntimeConfig::new("model-a", "sys", ".");
    cfg.event_channel_capacity = 16;
    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        RuntimeDeps {
            provider: Arc::new(FixedProvider("initial")),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults().with_mode(PolicyMode::Standard),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let sid = handle.session_id();
    // Leave only one slot for a two-event change. Snapshot acts as a command barrier.
    for n in 0..14 {
        handle.rename_session(format!("session-{n}")).await.unwrap();
    }
    let before = handle.snapshot().await.unwrap();
    assert_eq!(rx.capacity(), 1);
    let change = || RuntimeReconfigSpec {
        policy: Some(PolicyEngine::safe_defaults().with_mode(PolicyMode::Plan)),
        ..model_b_spec()
    };
    let (tx, mut written) = tokio::sync::oneshot::channel();
    let write = RuntimeWrite::new(move || {
        tx.send(()).unwrap();
        Ok(|| Ok(()))
    });
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        handle.apply_runtime_update_with_write(
            change(),
            ReconfigureEvents::Stream,
            None,
            Some(write),
        ),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    assert_eq!(
        written.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
    let after = handle.snapshot().await.unwrap();
    assert_eq!(before.head_entry_id, after.head_entry_id);
    assert_eq!(before.model, after.model);
    assert_eq!(before.policy_mode, after.policy_mode);
    let count = store.load_entries(&sid).await.unwrap().len();
    let events = tokio::time::timeout(
        Duration::from_secs(2),
        handle.reconfigure_with_events(change()),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(matches!(
        events.as_slice(),
        [
            AgentEvent::ModelChanged { .. },
            AgentEvent::PolicyModeChanged { .. }
        ]
    ));
    assert_eq!(rx.capacity(), 1);
    assert!(matches!(rx.try_recv(), Ok(AgentEvent::SessionReady { .. })));
    let entries = store.load_entries(&sid).await.unwrap();
    assert_eq!(entries.len(), count + 1);
    assert!(matches!(
        entries.last().unwrap().payload,
        EntryPayload::ModelAndPolicyChanged { .. }
    ));
    let meta = medal_protocol::derive_active_branch_meta(&entries);
    let live = handle.snapshot().await.unwrap();
    assert_eq!(meta.model, Some(live.model));
    assert_eq!(meta.provider, live.provider);
    assert_eq!(meta.policy_mode, Some(PolicyMode::Plan));
    let replay = SessionState::from_entries(sid, entries).unwrap();
    assert_eq!(replay.policy_mode(), Some(live.policy_mode));
    assert_eq!(replay.model(), Some("model-b"));
    handle.shutdown().await.unwrap();
}

async fn control_session(
    compactor: Arc<dyn CompactionStrategy>,
) -> (SessionHandle, tokio::sync::mpsc::Receiver<AgentEvent>) {
    control_session_with_estimator(compactor, Arc::new(HeuristicTokenEstimator)).await
}

async fn control_session_with_estimator(
    compactor: Arc<dyn CompactionStrategy>,
    estimator: Arc<dyn crate::TokenEstimator>,
) -> (SessionHandle, tokio::sync::mpsc::Receiver<AgentEvent>) {
    let mut cfg = RuntimeConfig::new("model-a", "sys", ".");
    cfg.event_channel_capacity = 16;
    AgentRuntime::spawn_new(
        cfg,
        RuntimeDeps {
            provider: Arc::new(FixedProvider("response")),
            store: Arc::new(MemStore(Mutex::new(BTreeMap::new()))),
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor,
            estimator,
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn confirmed_commands_preserve_full_event_queue_and_reject_after_shutdown() {
    let (handle, mut rx) = control_session(Arc::new(DeterministicCompactor)).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        let target = handle.active_branch().await.unwrap()[0].id;
        for n in 0..15 {
            handle.rename_session(format!("old-{n}")).await.unwrap();
        }
        handle.snapshot().await.unwrap();
        assert_eq!(rx.capacity(), 0);
        assert!(handle.rename_confirmed(" ").await.is_err());
        assert_eq!(handle.rename_confirmed(" new ").await.unwrap().as_deref(), Some("new"));
        assert_eq!(handle.clear_approvals_confirmed().await.unwrap(), 0);
        let head = handle.fork_confirmed(target).await.unwrap();
        assert_eq!(handle.snapshot().await.unwrap().head_entry_id, Some(head));
        assert!(handle.compact_confirmed(None).await.is_err());
        assert!(matches!(rx.recv().await, Some(AgentEvent::SessionReady {..})));
        for n in 0..15 {
            assert!(matches!(rx.recv().await, Some(AgentEvent::SessionRenamed {title}) if title == format!("old-{n}")));
        }
        assert!(rx.is_empty());
        handle.shutdown().await.unwrap();
        assert!(handle.clear_approvals_confirmed().await.is_err());
    }).await.unwrap();
}

struct BlockingCompactor(Arc<tokio::sync::Notify>);

#[async_trait]
impl CompactionStrategy for BlockingCompactor {
    async fn compact(
        &self,
        _: CompactionRequest,
        cancel: CancellationToken,
    ) -> Result<crate::ports::CompactionResult, CoreError> {
        self.0.notify_one();
        cancel.cancelled().await;
        Err(CoreError::Cancelled)
    }
}

#[tokio::test]
async fn confirmed_compaction_routes_cancellation_and_shutdown_to_the_waiter() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let (handle, mut rx) = control_session(Arc::new(BlockingCompactor(entered.clone()))).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        handle.prompt("start").await.unwrap();
        while !matches!(rx.recv().await.unwrap(), AgentEvent::TurnCompleted { .. }) {}
        for shutdown in [false, true] {
            let caller = handle.clone();
            let pending = tokio::spawn(async move { caller.compact_confirmed(None).await });
            entered.notified().await;
            assert!(handle.compact_confirmed(None).await.is_err());
            if shutdown {
                handle.shutdown().await.unwrap();
                assert!(pending.await.unwrap().is_err());
            } else {
                handle.cancel().await.unwrap();
                assert!(matches!(pending.await.unwrap(), Err(CoreError::Cancelled)));
            }
            assert!(rx.is_empty());
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn confirmed_compaction_returns_the_committed_checkpoint_only_to_its_caller() {
    let (handle, mut rx) = control_session(Arc::new(DeterministicCompactor)).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        handle.prompt("start").await.unwrap();
        while !matches!(rx.recv().await.unwrap(), AgentEvent::TurnCompleted { .. }) {}
        let AgentEvent::ContextCompacted { checkpoint_id, .. } =
            handle.compact_confirmed(None).await.unwrap()
        else {
            panic!("expected a checkpoint");
        };
        assert_eq!(
            handle.snapshot().await.unwrap().head_entry_id,
            Some(checkpoint_id)
        );
        assert!(rx.is_empty());
        handle.shutdown().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reconfigure_without_audit_entries_emits_no_policy_event_under_full_queue() {
    let (handle, mut rx) = control_session(Arc::new(DeterministicCompactor)).await;
    for n in 0..15 {
        handle.rename_session(format!("queued-{n}")).await.unwrap();
    }
    handle.snapshot().await.unwrap();
    assert_eq!(rx.capacity(), 0);

    let spec = RuntimeReconfigSpec {
        record_audit_entries: false,
        policy: Some(PolicyEngine::safe_defaults().with_mode(PolicyMode::Plan)),
        ..model_b_spec()
    };
    tokio::time::timeout(Duration::from_secs(2), handle.reconfigure(spec))
        .await
        .unwrap()
        .unwrap();

    let snap = handle.snapshot().await.unwrap();
    assert_eq!(snap.model, "model-b");
    assert_eq!(snap.policy_mode, PolicyMode::Plan);
    assert_eq!(rx.capacity(), 0);
    assert!(matches!(
        rx.recv().await,
        Some(AgentEvent::SessionReady { .. })
    ));
    for n in 0..15 {
        assert!(matches!(
            rx.recv().await,
            Some(AgentEvent::SessionRenamed { title }) if title == format!("queued-{n}")
        ));
    }
    assert!(rx.is_empty());
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn start_compact_confirmed_enqueues_before_cancel_and_preserves_commit_on_shutdown() {
    struct NotifyOnCheckpointStore {
        inner: MemStore,
        checkpoint_appended: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl SessionStore for NotifyOnCheckpointStore {
        async fn append(
            &self,
            session_id: &SessionId,
            entry: &SessionEntry,
        ) -> Result<(), StoreError> {
            self.inner.append(session_id, entry).await?;
            if matches!(entry.payload, EntryPayload::CompactionCheckpoint { .. }) {
                self.checkpoint_appended.notify_one();
            }
            Ok(())
        }

        async fn load_entries(
            &self,
            session_id: &SessionId,
        ) -> Result<Vec<SessionEntry>, StoreError> {
            self.inner.load_entries(session_id).await
        }

        async fn list_sessions(&self) -> Result<Vec<SessionMeta>, StoreError> {
            self.inner.list_sessions().await
        }
    }

    // 1. start_compact_confirmed enqueues Compact before an immediate cancel() can overtake it.
    let entered = Arc::new(tokio::sync::Notify::new());
    let (handle, mut rx) = control_session(Arc::new(BlockingCompactor(entered.clone()))).await;
    tokio::time::timeout(Duration::from_secs(3), async {
        handle.prompt("start").await.unwrap();
        while !matches!(rx.recv().await.unwrap(), AgentEvent::TurnCompleted { .. }) {}

        let pending = handle.start_compact_confirmed(None).await.unwrap();
        handle.cancel().await.unwrap();
        assert!(matches!(pending.wait().await, Err(CoreError::Cancelled)));
        handle.shutdown().await.unwrap();
    })
    .await
    .unwrap();

    // 2. Once compaction has persisted its checkpoint, shutdown still delivers the committed event.
    let checkpoint_appended = Arc::new(tokio::sync::Notify::new());
    let store = Arc::new(NotifyOnCheckpointStore {
        inner: MemStore(Mutex::new(BTreeMap::new())),
        checkpoint_appended: Arc::clone(&checkpoint_appended),
    });
    let mut cfg = RuntimeConfig::new("model-a", "sys", ".");
    cfg.event_channel_capacity = 16;
    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        RuntimeDeps {
            provider: Arc::new(FixedProvider("response")),
            store,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();

    tokio::time::timeout(Duration::from_secs(3), async {
        handle.prompt("start").await.unwrap();
        while !matches!(rx.recv().await.unwrap(), AgentEvent::TurnCompleted { .. }) {}

        let pending = handle.start_compact_confirmed(None).await.unwrap();
        checkpoint_appended.notified().await;
        handle.shutdown().await.unwrap();
        let event = pending.wait().await.unwrap();
        assert!(matches!(event, AgentEvent::ContextCompacted { .. }));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn switch_model_and_reconfigure_succeed_when_event_receiver_is_dropped() {
    let (handle, rx) = control_session(Arc::new(DeterministicCompactor)).await;
    drop(rx);

    handle
        .switch_model(ModelSwitchSpec {
            model_id: "model-b".to_owned(),
            provider_id: Some("prov-b".to_owned()),
            provider: Arc::new(FixedProvider("b")),
            compactor: Arc::new(DeterministicCompactor),
            budget: ContextBudget::default(),
            max_tokens: 4096,
            thinking: ThinkingConfig::disabled(),
            cache_ttl: CacheTtl::Standard,
            registry: None,
        })
        .await
        .unwrap();

    let mut spec = model_b_spec();
    spec.model_id = "model-c".to_owned();
    spec.policy = Some(PolicyEngine::safe_defaults().with_mode(PolicyMode::Plan));
    handle.reconfigure(spec).await.unwrap();

    let snap = handle.snapshot().await.unwrap();
    assert_eq!(snap.model, "model-c");
    assert_eq!(snap.policy_mode, PolicyMode::Plan);
    handle.shutdown().await.unwrap();

    // Verify ModelAndPolicyChanged omits `provider: None` and deserializes without `provider`.
    let payload = EntryPayload::ModelAndPolicyChanged {
        previous: "model-a".to_owned(),
        current: "model-b".to_owned(),
        provider: None,
        previous_mode: PolicyMode::Standard,
        current_mode: PolicyMode::Plan,
    };
    let json = serde_json::to_string(&payload).unwrap();
    assert!(!json.contains("provider"));
    let roundtrip: EntryPayload = serde_json::from_str(&json).unwrap();
    assert_eq!(roundtrip, payload);
}

#[tokio::test]
async fn deferred_policy_mode_toggle_back_skips_noop_audit_entry() {
    struct GatedProvider {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl ModelProvider for GatedProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::default()
        }

        async fn stream(
            &self,
            _request: ModelRequest,
        ) -> Result<
            crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
            ProviderError,
        > {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(Box::pin(stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta("done".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])))
        }
    }

    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("model-a", "sys", "."),
        RuntimeDeps {
            provider: Arc::new(GatedProvider {
                entered: Arc::clone(&entered),
                release: Arc::clone(&release),
            }),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults().with_mode(PolicyMode::Standard),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let sid = handle.session_id();

    handle.prompt("hello").await.unwrap();
    entered.notified().await;
    handle
        .apply_setting(LiveSetting::PolicyMode(PolicyMode::Plan))
        .await
        .unwrap();
    handle
        .apply_setting(LiveSetting::PolicyMode(PolicyMode::Standard))
        .await
        .unwrap();
    release.notify_one();
    while !matches!(rx.recv().await.unwrap(), AgentEvent::TurnCompleted { .. }) {}

    let entries = store.load_entries(&sid).await.unwrap();
    assert!(
        !entries
            .iter()
            .any(|e| matches!(e.payload, EntryPayload::PolicyModeChanged { .. })),
        "toggling policy mode back to original mid-turn must not append a no-op audit entry"
    );
    handle.shutdown().await.unwrap();
}

async fn assert_status_matches_snapshot(handle: &SessionHandle) -> SessionStatus {
    let status = handle.status().await.unwrap();
    assert_eq!(handle.status().await.unwrap(), status);
    let full = handle.snapshot().await.unwrap();
    let branch = handle.branch_state().await.unwrap();
    assert_eq!(branch.session_id, full.session_id);
    assert_eq!(branch.head_entry_id, full.head_entry_id);
    assert_eq!(branch.model, full.model);
    assert_eq!(branch.provider, full.provider);
    assert_eq!(branch.policy_mode, full.policy_mode);
    assert_eq!(branch.thinking, full.thinking);
    assert_eq!(branch.todos, full.todos);
    assert_eq!(handle.policy_mode().await.unwrap(), full.policy_mode);
    assert_eq!(status.context, full.context);
    assert_eq!(status.title, full.title);
    assert_eq!(status.head_entry_id, full.head_entry_id);
    assert_eq!(status.model, full.model);
    assert_eq!(status.provider, full.provider);
    assert_eq!(status.policy_mode, full.policy_mode);
    assert_eq!(status.thinking, full.thinking);
    assert_eq!(status.budget, full.budget);
    assert_eq!(status.cumulative_usage, full.cumulative_usage);
    assert_eq!(status.todos, full.todos);
    assert_eq!(handle.rewind_points().await.unwrap(), full.rewind_points);
    let tools = handle.tool_policy().await.unwrap();
    assert_eq!(tools.tools, full.tools);
    assert_eq!(tools.session_approved_tools, full.session_approved_tools);
    status
}

#[tokio::test]
async fn status_matches_full_projection_across_history_and_runtime_changes() {
    let (handle, mut rx) = control_session(Arc::new(DeterministicCompactor)).await;
    let root = assert_status_matches_snapshot(&handle)
        .await
        .head_entry_id
        .unwrap();
    handle.prompt("start").await.unwrap();
    while !matches!(rx.recv().await.unwrap(), AgentEvent::TurnCompleted { .. }) {}
    let before = assert_status_matches_snapshot(&handle).await;
    handle.compact_confirmed(None).await.unwrap();
    let compacted = assert_status_matches_snapshot(&handle).await;
    assert!(compacted.context.checkpoint_id.is_some());
    handle
        .fork_confirmed(before.head_entry_id.unwrap())
        .await
        .unwrap();
    assert!(
        assert_status_matches_snapshot(&handle)
            .await
            .context
            .checkpoint_id
            .is_none()
    );
    handle.fork_confirmed(root).await.unwrap();
    let first = assert_status_matches_snapshot(&handle).await;
    handle.fork_confirmed(root).await.unwrap();
    assert_eq!(
        assert_status_matches_snapshot(&handle)
            .await
            .context
            .total_dag_entries,
        first.context.total_dag_entries + 1
    );
    handle.rename_confirmed("renamed").await.unwrap();
    handle
        .update_system_prompt("longer system prompt for status invalidation".into())
        .await
        .unwrap();
    let changed = assert_status_matches_snapshot(&handle).await;
    handle.update_system_prompt("sys".into()).await.unwrap();
    assert_ne!(
        changed.context.system_prompt_tokens,
        assert_status_matches_snapshot(&handle)
            .await
            .context
            .system_prompt_tokens
    );
    handle
        .reconfigure_with_events(model_b_spec())
        .await
        .unwrap();
    let baseline = assert_status_matches_snapshot(&handle).await;
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(SlowTool {
            sleep: Duration::ZERO,
            override_timeout: None,
        }))
        .unwrap();
    handle
        .reconfigure_with_events(RuntimeReconfigSpec {
            registry: Some(Arc::new(registry)),
            ..model_b_spec()
        })
        .await
        .unwrap();
    let with_tool = assert_status_matches_snapshot(&handle).await;
    assert_eq!(baseline.head_entry_id, with_tool.head_entry_id);
    assert!(with_tool.context.tools_tokens > baseline.context.tools_tokens);
    handle
        .apply_setting(LiveSetting::PolicyMode(PolicyMode::Plan))
        .await
        .unwrap();
    assert_status_matches_snapshot(&handle).await;
    handle.shutdown().await.unwrap();
}

struct BurstProvider;

#[async_trait]
impl ModelProvider for BurstProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    async fn stream(
        &self,
        _: ModelRequest,
    ) -> Result<
        crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
        ProviderError,
    > {
        Ok(Box::pin(stream::repeat(Ok(ModelStreamEvent::TextDelta(
            "x".into(),
        )))))
    }
}

#[tokio::test]
async fn full_stream_queue_allows_cancel_dispatch_before_ordered_completion() {
    let mut cfg = RuntimeConfig::new("m", "sys", ".");
    cfg.event_channel_capacity = 16;
    let (handle, mut events) = AgentRuntime::spawn_new(
        cfg,
        RuntimeDeps {
            provider: Arc::new(BurstProvider),
            store: Arc::new(MemStore(Mutex::new(BTreeMap::new()))),
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        handle.prompt("start").await.unwrap();
        while events.capacity() != 0 {
            tokio::task::yield_now().await;
        }
        let start = std::time::Instant::now();
        handle.cancel().await.unwrap();
        // 同一命令队列的屏障，公共事件仍未被消费。
        handle.status().await.unwrap();
        let barrier = start.elapsed();
        assert_eq!(events.len(), 16);
        let mut started = None;
        let mut fragments = 0;
        loop {
            match events.recv().await.unwrap() {
                AgentEvent::TurnStarted { turn_id } => started = Some(turn_id),
                AgentEvent::ModelTextDelta { turn_id, .. } => {
                    assert_eq!(Some(turn_id), started);
                    fragments += 1;
                }
                AgentEvent::TurnCompleted {
                    turn_id,
                    stop_reason,
                    ..
                } => {
                    assert_eq!(Some(turn_id), started);
                    assert_eq!(stop_reason, StopReason::Cancelled);
                    break;
                }
                _ => {}
            }
        }
        assert!(fragments > 0);
        eprintln!(
            "queue=16 cancel_barrier={barrier:?} completion={:?}",
            start.elapsed()
        );
        handle.shutdown().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ordinary_step_projects_history_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountRequests(AtomicUsize);
    impl crate::TokenEstimator for CountRequests {
        fn estimate_request(&self, request: &ModelRequest) -> u64 {
            if !request.messages.is_empty() {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
            HeuristicTokenEstimator.estimate_request(request)
        }
        fn estimate_text(&self, text: &str) -> u64 {
            HeuristicTokenEstimator.estimate_text(text)
        }
    }
    let counter = Arc::new(CountRequests(AtomicUsize::new(0)));
    let (handle, mut rx) =
        control_session_with_estimator(Arc::new(DeterministicCompactor), counter.clone()).await;
    handle.prompt("test").await.unwrap();
    let completed = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(event) = rx.recv().await {
            if matches!(event, AgentEvent::TurnCompleted { .. }) {
                return true;
            }
        }
        false
    })
    .await
    .unwrap();
    assert!(completed);
    assert_eq!(counter.0.load(Ordering::Relaxed), 1);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn repeated_status_skips_projection_only_for_stable_estimators() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountingEstimator {
        stable: bool,
        calls: AtomicUsize,
    }
    impl crate::TokenEstimator for CountingEstimator {
        fn cacheable(&self) -> bool {
            self.stable
        }
        fn estimate_request(&self, req: &ModelRequest) -> u64 {
            self.calls.fetch_add(1, Ordering::Relaxed);
            HeuristicTokenEstimator.estimate_request(req)
        }
        fn estimate_text(&self, text: &str) -> u64 {
            HeuristicTokenEstimator.estimate_text(text)
        }
    }
    for stable in [true, false] {
        let estimator = Arc::new(CountingEstimator {
            stable,
            calls: AtomicUsize::new(0),
        });
        let (handle, _rx) =
            control_session_with_estimator(Arc::new(DeterministicCompactor), estimator.clone())
                .await;
        let initial = estimator.calls.load(Ordering::Relaxed);
        let branch = handle.branch_state().await.unwrap();
        assert_eq!(handle.policy_mode().await.unwrap(), branch.policy_mode);
        assert_eq!(estimator.calls.load(Ordering::Relaxed), initial);
        handle.status().await.unwrap();
        let before = estimator.calls.load(Ordering::Relaxed);
        assert!(before > 0);
        handle.rewind_points().await.unwrap();
        handle.tool_policy().await.unwrap();
        assert_eq!(estimator.calls.load(Ordering::Relaxed), before);
        handle.status().await.unwrap();
        assert_eq!(estimator.calls.load(Ordering::Relaxed) == before, stable);
        handle.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn deferred_session_persistence_waits_for_first_user_message() {
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let mut cfg = RuntimeConfig::new("claude-sonnet-5-6", "sys", ".");
    cfg.defer_session_persistence = true;

    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        RuntimeDeps {
            provider: Arc::new(FixedProvider("hello back")),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let sid = handle.session_id();
    let _ = rx.recv().await; // SessionReady

    // 仅打开新会话与修改模式，不应在存储层创建任何会话记录
    handle.set_policy_mode(PolicyMode::AutoEdit).await.unwrap();
    let _ = rx.recv().await;
    assert!(store.0.lock().await.is_empty());

    // 发送首条用户消息后，应一次性按序刷盘 SessionCreated -> PolicyModeChanged -> UserMessage
    handle.prompt("first user question").await.unwrap();
    while let Some(evt) = rx.recv().await {
        if matches!(evt, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }

    let entries = store.load_entries(&sid).await.unwrap();
    assert!(matches!(
        entries[0].payload,
        EntryPayload::SessionCreated { .. }
    ));
    assert!(matches!(
        entries[1].payload,
        EntryPayload::PolicyModeChanged {
            current: PolicyMode::AutoEdit,
            ..
        }
    ));
    assert!(matches!(
        entries[2].payload,
        EntryPayload::UserMessage { .. }
    ));

    handle.shutdown().await.unwrap();
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn auto_title_generates_session_title_and_respects_manual_rename() {
    struct TitleAwareProvider;

    #[async_trait]
    impl ModelProvider for TitleAwareProvider {
        fn capabilities(&self) -> ProviderCapabilities {
            ProviderCapabilities::default()
        }

        async fn stream(
            &self,
            request: ModelRequest,
        ) -> Result<
            crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
            ProviderError,
        > {
            let reply = if request
                .system_prompt
                .contains("Generate a concise, descriptive title")
            {
                "Title: \"优化沙箱与 YOLO 模式。\"".to_owned()
            } else {
                "done".to_owned()
            };
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(ModelStreamEvent::TextDelta(reply)),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ])))
        }
    }

    // 1. 开启 auto_title：首条消息后异步生成并持久化清洗后的 AI 标题
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let mut cfg = RuntimeConfig::new("claude-sonnet-5-6", "sys", ".");
    cfg.auto_title = true;
    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        RuntimeDeps {
            provider: Arc::new(TitleAwareProvider),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let sid = handle.session_id();
    let _ = rx.recv().await; // SessionReady

    handle.prompt("帮我优化沙箱权限和 yolo 模式").await.unwrap();
    let mut saw_title = None;
    let mut turn_done = false;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while !(turn_done && saw_title.is_some()) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        if let Ok(Some(evt)) = tokio::time::timeout(remaining, rx.recv()).await {
            match evt {
                AgentEvent::SessionRenamed { title } => saw_title = Some(title),
                AgentEvent::TurnCompleted { .. } => turn_done = true,
                _ => {}
            }
        }
    }
    assert_eq!(saw_title.as_deref(), Some("优化沙箱与 YOLO 模式"));
    let entries = store.load_entries(&sid).await.unwrap();
    let meta = medal_protocol::build_session_meta(sid, &entries).unwrap();
    assert_eq!(meta.title.as_deref(), Some("优化沙箱与 YOLO 模式"));
    handle.shutdown().await.unwrap();

    // 2. 用户已手动 /rename 时，AI 自动标题绝不能覆盖手动标题
    let store2 = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let mut cfg2 = RuntimeConfig::new("claude-sonnet-5-6", "sys", ".");
    cfg2.auto_title = true;
    let (h2, mut rx2) = AgentRuntime::spawn_new(
        cfg2,
        RuntimeDeps {
            provider: Arc::new(TitleAwareProvider),
            store: Arc::clone(&store2) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let _ = rx2.recv().await;
    h2.rename_confirmed("Manual Custom Title").await.unwrap();
    h2.prompt("帮我优化沙箱权限和 yolo 模式").await.unwrap();
    while let Some(evt) = rx2.recv().await {
        if matches!(evt, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(
        h2.status().await.unwrap().title.as_deref(),
        Some("Manual Custom Title")
    );
    h2.shutdown().await.unwrap();
}

#[tokio::test]
async fn handoff_rejects_another_session_and_a_second_visit_to_the_same_head() {
    let (handle, _events) = control_session(Arc::new(DeterministicCompactor)).await;
    let id = handle.session_id();
    let entries = handle.active_branch().await.unwrap();
    let root = entries[0].id;
    let initial = SessionState::from_entries(id, entries).unwrap().revision();
    let other = crate::SessionRevision {
        session_id: SessionId::new(),
        ..initial
    };
    assert!(handle.handoff_if_current(other).await.is_err());

    handle.rename_confirmed("changed").await.unwrap();
    handle.fork_confirmed(root).await.unwrap();
    assert_eq!(
        handle.branch_state().await.unwrap().head_entry_id,
        Some(root)
    );
    assert!(handle.handoff_if_current(initial).await.is_err());
    let status = handle.status().await.unwrap();
    let current = crate::SessionRevision {
        entries: status.context.total_dag_entries,
        ..initial
    };
    let prepared = handle.handoff_if_current(current).await.unwrap();
    assert_eq!(prepared.state().revision(), current);
    assert!(handle.status().await.is_err());
}

#[tokio::test]
async fn runtime_update_preserves_launch_locks_and_commits_prompt_with_model() {
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(CapturePromptProvider {
        captured: Arc::clone(&captured),
        reply: "ok",
    });
    let mut cfg = RuntimeConfig::new("model-a", "original", ".");
    cfg.read_only_locked = true;
    cfg.sandbox_locked_on = true;
    cfg.projection.system_prompt_suffix = Some("saved suffix".into());
    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        RuntimeDeps {
            provider: provider.clone(),
            store: store.clone(),
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults().with_mode(PolicyMode::Plan),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let id = handle.session_id();
    let before = handle.branch_state().await.unwrap();
    let count = store.load_entries(&id).await.unwrap().len();
    for invalid in [
        RuntimeReconfigSpec {
            read_only_locked: Some(false),
            ..model_b_spec()
        },
        RuntimeReconfigSpec {
            policy: Some(PolicyEngine::safe_defaults().with_mode(PolicyMode::Standard)),
            ..model_b_spec()
        },
        RuntimeReconfigSpec {
            policy: Some(PolicyEngine::safe_defaults().with_mode(PolicyMode::Yolo)),
            ..model_b_spec()
        },
        RuntimeReconfigSpec {
            sandbox: Some((Arc::new(StubSandbox), false)),
            ..model_b_spec()
        },
        RuntimeReconfigSpec {
            sandbox: Some((Arc::new(StubSandbox), true)),
            ..model_b_spec()
        },
    ] {
        assert!(
            handle
                .apply_runtime_update(invalid, ReconfigureEvents::Inline, Some("rejected".into()))
                .await
                .is_err()
        );
        assert_eq!(handle.branch_state().await.unwrap(), before);
        assert_eq!(store.load_entries(&id).await.unwrap().len(), count);
    }
    for prompt in ["first", "second"] {
        handle.prompt(prompt).await.unwrap();
        while let Some(event) = rx.recv().await {
            if matches!(event, AgentEvent::TurnCompleted { .. }) {
                break;
            }
        }
        if prompt == "first" {
            let spec = RuntimeReconfigSpec {
                provider: provider.clone(),
                ..model_b_spec()
            };
            let events = handle
                .apply_runtime_update(spec, ReconfigureEvents::Inline, Some("replacement".into()))
                .await
                .unwrap();
            assert!(matches!(
                events.as_slice(),
                [AgentEvent::ModelChanged { .. }]
            ));
        }
    }
    let prompts = captured.lock().await;
    assert_eq!(prompts.len(), 2);
    assert!(prompts[0].0.contains("original"));
    assert!(prompts[0].0.contains("saved suffix"));
    assert_eq!(prompts[1].0, "replacement");
    assert_eq!(handle.branch_state().await.unwrap().model, "model-b");
    handle.shutdown().await.unwrap();
}

struct FailAppendStore {
    inner: MemStore,
    fail_next: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl SessionStore for FailAppendStore {
    async fn append(&self, session_id: &SessionId, entry: &SessionEntry) -> Result<(), StoreError> {
        if self
            .fail_next
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            return Err(StoreError::Io {
                message: "simulated journal write failure".to_owned(),
            });
        }
        self.inner.append(session_id, entry).await
    }

    async fn load_entries(&self, session_id: &SessionId) -> Result<Vec<SessionEntry>, StoreError> {
        self.inner.load_entries(session_id).await
    }

    async fn list_sessions(&self) -> Result<Vec<SessionMeta>, StoreError> {
        self.inner.list_sessions().await
    }
}

async fn assert_failed_update_not_activated(
    handle: &SessionHandle,
    candidate: RuntimeReconfigSpec,
    delivery: ReconfigureEvents,
) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let revision = handle.runtime_state().revision;
    let activated = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&activated);
    let guard = RuntimeGuard::new(revision).on_commit(move || flag.store(true, Ordering::SeqCst));
    let err = handle
        .apply_runtime_update_checked(
            candidate,
            delivery,
            Some("rejected prompt".into()),
            None,
            Some(guard),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, CoreError::Store(_)),
        "unexpected error: {err}"
    );
    assert!(!activated.load(Ordering::SeqCst));
    assert_eq!(handle.runtime_state().revision, revision);
}

#[tokio::test]
async fn runtime_update_preserves_state_and_prompt_when_journal_append_fails() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let store = Arc::new(FailAppendStore {
        inner: MemStore(Mutex::new(BTreeMap::new())),
        fail_next: AtomicBool::new(false),
    });
    let original_prompts = Arc::new(Mutex::new(Vec::new()));
    let replacement_prompts = Arc::new(Mutex::new(Vec::new()));
    let original_provider = Arc::new(CapturePromptProvider {
        captured: Arc::clone(&original_prompts),
        reply: "from-original",
    });
    let replacement_provider = Arc::new(CapturePromptProvider {
        captured: Arc::clone(&replacement_prompts),
        reply: "from-replacement",
    });
    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("model-a", "original prompt", "."),
        RuntimeDeps {
            provider: original_provider,
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults().with_mode(PolicyMode::Standard),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        rx.recv().await,
        Some(AgentEvent::SessionReady { .. })
    ));

    let id = handle.session_id();
    let before = handle.branch_state().await.unwrap();
    let entry_count = store.load_entries(&id).await.unwrap().len();

    let candidate = || RuntimeReconfigSpec {
        provider: Arc::clone(&replacement_provider) as Arc<dyn ModelProvider>,
        policy: Some(PolicyEngine::safe_defaults().with_mode(PolicyMode::Plan)),
        ..model_b_spec()
    };

    for delivery in [ReconfigureEvents::Stream, ReconfigureEvents::Inline] {
        store.fail_next.store(true, Ordering::SeqCst);
        assert_failed_update_not_activated(&handle, candidate(), delivery).await;
        assert_eq!(handle.branch_state().await.unwrap(), before);
        assert_eq!(store.load_entries(&id).await.unwrap().len(), entry_count);
        assert!(rx.try_recv().is_err());
    }

    handle.prompt("after failed update").await.unwrap();
    while let Some(event) = rx.recv().await {
        if matches!(event, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }
    assert_eq!(original_prompts.lock().await.len(), 1);
    assert_eq!(original_prompts.lock().await[0].0, "original prompt");
    assert!(replacement_prompts.lock().await.is_empty());

    let inline = handle
        .apply_runtime_update(
            candidate(),
            ReconfigureEvents::Stream,
            Some("committed prompt".into()),
        )
        .await
        .unwrap();
    assert_eq!(inline.len(), 0);
    assert!(matches!(
        rx.recv().await,
        Some(AgentEvent::ModelChanged {
            previous,
            current,
        }) if previous == "model-a" && current == "model-b"
    ));
    assert!(matches!(
        rx.recv().await,
        Some(AgentEvent::PolicyModeChanged {
            previous: PolicyMode::Standard,
            current: PolicyMode::Plan,
        })
    ));

    handle.prompt("after committed update").await.unwrap();
    while let Some(event) = rx.recv().await {
        if matches!(event, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }
    assert_eq!(replacement_prompts.lock().await.len(), 1);
    assert_eq!(replacement_prompts.lock().await[0].0, "committed prompt");
    let after = handle.branch_state().await.unwrap();
    assert_eq!(after.model, "model-b");
    assert_eq!(after.policy_mode, PolicyMode::Plan);
    handle.shutdown().await.unwrap();
}

struct OsStubSandbox;

#[async_trait]
impl ExecutionSandbox for OsStubSandbox {
    fn is_os_sandboxed(&self) -> bool {
        true
    }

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

struct StaticReviewer(&'static str);

#[async_trait]
impl crate::approval::ApprovalProvider for StaticReviewer {
    fn name(&self) -> &str {
        self.0
    }

    async fn review(
        &self,
        request: &crate::approval::ApprovalRequest<'_>,
    ) -> Result<(crate::approval::ReviewResponse, TokenUsage), crate::approval::ReviewError> {
        Ok((
            crate::approval::ReviewResponse {
                version: 1,
                approval_id: request.approval_id,
                decision: crate::approval::ReviewDecision::ApproveOnce,
                reason: "ok".into(),
                suggestion: None,
            },
            TokenUsage::default(),
        ))
    }
}

struct AlwaysToolCallProvider;

#[async_trait]
impl ModelProvider for AlwaysToolCallProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    async fn stream(
        &self,
        _request: ModelRequest,
    ) -> Result<
        crate::ports::BoxStream<'static, Result<ModelStreamEvent, ProviderError>>,
        ProviderError,
    > {
        let call_id = ToolCallId::new("call-loop").unwrap();
        Ok(Box::pin(stream::iter(vec![
            Ok(ModelStreamEvent::ToolCallStart {
                id: call_id.clone(),
                name: "unknown_tool".to_owned(),
            }),
            Ok(ModelStreamEvent::ToolCallArgsDelta {
                id: call_id.clone(),
                delta: "{}".to_owned(),
            }),
            Ok(ModelStreamEvent::ToolCallEnd { id: call_id }),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::ToolUse,
            }),
        ])))
    }
}

#[tokio::test]
async fn switch_model_preserves_limits_and_state_on_journal_failure() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let store = Arc::new(FailAppendStore {
        inner: MemStore(Mutex::new(BTreeMap::new())),
        fail_next: AtomicBool::new(false),
    });
    let mut cfg = RuntimeConfig::new("model-a", "sys", ".").with_provider("anthropic");
    cfg.max_turn_steps = Some(1);
    cfg.synthesize_on_max_steps = false;
    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        RuntimeDeps {
            provider: Arc::new(FixedProvider("orig")),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults(),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        rx.recv().await,
        Some(AgentEvent::SessionReady { .. })
    ));

    let before = handle.branch_state().await.unwrap();
    store.fail_next.store(true, Ordering::SeqCst);
    let err = handle
        .switch_model(ModelSwitchSpec {
            model_id: "model-b".to_owned(),
            provider_id: Some("openai".to_owned()),
            provider: Arc::new(AlwaysToolCallProvider),
            compactor: Arc::new(DeterministicCompactor),
            budget: ContextBudget::default(),
            max_tokens: 4096,
            thinking: ThinkingConfig::disabled(),
            cache_ttl: CacheTtl::Standard,
            registry: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Store(_)));
    assert_eq!(handle.branch_state().await.unwrap(), before);
    assert!(rx.try_recv().is_err());

    handle
        .switch_model(ModelSwitchSpec {
            model_id: "model-b".to_owned(),
            provider_id: Some("openai".to_owned()),
            provider: Arc::new(AlwaysToolCallProvider),
            compactor: Arc::new(DeterministicCompactor),
            budget: ContextBudget::default(),
            max_tokens: 4096,
            thinking: ThinkingConfig::disabled(),
            cache_ttl: CacheTtl::Standard,
            registry: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        rx.recv().await,
        Some(AgentEvent::ModelChanged {
            previous,
            current,
        }) if previous == "model-a" && current == "model-b"
    ));

    // max_turn_steps = Some(1) must survive ModelSwitchSpec (LimitsPatch is None).
    handle.prompt("loop").await.unwrap();
    let mut stop = None;
    while let Some(event) = rx.recv().await {
        if let AgentEvent::TurnCompleted { stop_reason, .. } = event {
            stop = Some(stop_reason);
            break;
        }
    }
    assert_eq!(stop, Some(StopReason::MaxSteps));
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn apply_setting_preserves_live_state_when_journal_append_fails() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let store = Arc::new(FailAppendStore {
        inner: MemStore(Mutex::new(BTreeMap::new())),
        fail_next: AtomicBool::new(false),
    });
    let mut cfg = RuntimeConfig::new("model-a", "sys", ".");
    cfg.projection.thinking = ThinkingConfig::adaptive(medal_protocol::ReasoningEffort::Medium);
    let (handle, mut rx) = AgentRuntime::spawn_new(
        cfg,
        RuntimeDeps {
            provider: Arc::new(FixedProvider("ok")),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults().with_mode(PolicyMode::Standard),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let _ = rx.recv().await;
    let id = handle.session_id();
    let before = handle.branch_state().await.unwrap();
    let entry_count = store.load_entries(&id).await.unwrap().len();

    store.fail_next.store(true, Ordering::SeqCst);
    let err = handle
        .apply_setting(LiveSetting::PolicyMode(PolicyMode::Plan))
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Store(_)));
    assert_eq!(handle.branch_state().await.unwrap(), before);
    assert_eq!(store.load_entries(&id).await.unwrap().len(), entry_count);

    store.fail_next.store(true, Ordering::SeqCst);
    let err = handle
        .apply_setting(LiveSetting::Thinking(ThinkingConfig::disabled()))
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Store(_)));
    assert_eq!(handle.branch_state().await.unwrap(), before);
    assert_eq!(store.load_entries(&id).await.unwrap().len(), entry_count);

    handle
        .apply_setting(LiveSetting::PolicyMode(PolicyMode::Plan))
        .await
        .unwrap();
    handle
        .apply_setting(LiveSetting::Thinking(ThinkingConfig::disabled()))
        .await
        .unwrap();
    let after = handle.branch_state().await.unwrap();
    assert_eq!(after.policy_mode, PolicyMode::Plan);
    assert!(!after.thinking.is_enabled());
    assert_eq!(
        store.load_entries(&id).await.unwrap().len(),
        entry_count + 2
    );
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconfigure_preserves_session_approvals_on_failure_and_clears_on_reviewer_change() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let store = Arc::new(FailAppendStore {
        inner: MemStore(Mutex::new(BTreeMap::new())),
        fail_next: AtomicBool::new(false),
    });
    let mut policy = PolicyEngine::safe_defaults().with_mode(PolicyMode::Standard);
    policy.approve_for_session("write_file");
    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("model-a", "sys", "."),
        RuntimeDeps {
            provider: Arc::new(FixedProvider("ok")),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(OsStubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy,
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let _ = rx.recv().await;
    let router = crate::approval::ApprovalRouter {
        provider: Arc::new(StaticReviewer("test-reviewer")),
        timeout: Duration::from_secs(5),
        human_fallback: Vec::new(),
    };

    // Journal failure must NOT clear session approvals even when a reviewer change was staged.
    store.fail_next.store(true, Ordering::SeqCst);
    let err = handle
        .apply_runtime_update(
            RuntimeReconfigSpec {
                policy: Some(PolicyEngine::safe_defaults().with_mode(PolicyMode::AutoEdit)),
                reviewer: Some(Some(router.clone())),
                ..model_b_spec()
            },
            ReconfigureEvents::Inline,
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::Store(_)));
    let tp = handle.tool_policy().await.unwrap();
    assert_eq!(tp.policy_mode, PolicyMode::Standard);
    assert!(tp.session_approved_tools.contains("write_file"));

    // Policy change without a reviewer change carries session approvals forward.
    handle
        .apply_runtime_update(
            RuntimeReconfigSpec {
                policy: Some(PolicyEngine::safe_defaults().with_mode(PolicyMode::AutoEdit)),
                ..model_b_spec()
            },
            ReconfigureEvents::Inline,
            None,
        )
        .await
        .unwrap();
    let tp = handle.tool_policy().await.unwrap();
    assert_eq!(tp.policy_mode, PolicyMode::AutoEdit);
    assert!(tp.session_approved_tools.contains("write_file"));

    // Installing a new reviewer clears session approvals after commit.
    handle
        .apply_runtime_update(
            RuntimeReconfigSpec {
                policy: Some(PolicyEngine::safe_defaults().with_mode(PolicyMode::AutoEdit)),
                reviewer: Some(Some(router)),
                ..model_b_spec()
            },
            ReconfigureEvents::Inline,
            None,
        )
        .await
        .unwrap();
    let tp = handle.tool_policy().await.unwrap();
    assert_eq!(tp.session_approved_tools.len(), 0);
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconfigure_provider_only_change_and_branch_restore_follow_audit_contract() {
    let store = Arc::new(MemStore(Mutex::new(BTreeMap::new())));
    let captured = Arc::new(Mutex::new(Vec::new()));
    let provider = Arc::new(CapturePromptProvider {
        captured: Arc::clone(&captured),
        reply: "ok",
    });
    let (handle, mut rx) = AgentRuntime::spawn_new(
        RuntimeConfig::new("shared-model", "initial", ".").with_provider("openai"),
        RuntimeDeps {
            provider: provider.clone(),
            store: Arc::clone(&store) as Arc<dyn SessionStore>,
            sandbox: Arc::new(StubSandbox),
            registry: Arc::new(ToolRegistry::new()),
            policy: PolicyEngine::safe_defaults().with_mode(PolicyMode::Standard),
            hooks: Vec::new(),
            compactor: Arc::new(DeterministicCompactor),
            estimator: Arc::new(HeuristicTokenEstimator),
        },
    )
    .await
    .unwrap();
    let _ = rx.recv().await;
    let id = handle.session_id();

    // 1. Hot reload: same model ID, different provider + policy mode -> combined journal entry,
    //    only PolicyModeChanged emitted (no duplicate ModelChanged event).
    handle
        .apply_runtime_update(
            RuntimeReconfigSpec {
                model_id: "shared-model".to_owned(),
                provider_id: Some("openrouter".to_owned()),
                provider: provider.clone(),
                policy: Some(PolicyEngine::safe_defaults().with_mode(PolicyMode::AutoEdit)),
                ..model_b_spec()
            },
            ReconfigureEvents::Stream,
            None,
        )
        .await
        .unwrap();
    assert!(matches!(
        rx.recv().await,
        Some(AgentEvent::PolicyModeChanged {
            previous: PolicyMode::Standard,
            current: PolicyMode::AutoEdit,
        })
    ));
    assert!(rx.try_recv().is_err());
    let entries = store.load_entries(&id).await.unwrap();
    assert!(matches!(
        entries.last().map(|e| &e.payload),
        Some(EntryPayload::ModelAndPolicyChanged {
            previous,
            current,
            provider: Some(p),
            previous_mode: PolicyMode::Standard,
            current_mode: PolicyMode::AutoEdit,
        }) if previous == "shared-model" && current == "shared-model" && p == "openrouter"
    ));

    // 2. Branch restore: record_audit_entries=false updates model, clears stale provider,
    //    switches policy and prompt with zero audit entries and zero events.
    let count_before_restore = entries.len();
    handle
        .apply_runtime_update(
            RuntimeReconfigSpec {
                model_id: "restored-model".to_owned(),
                provider_id: None,
                provider,
                policy: Some(PolicyEngine::safe_defaults().with_mode(PolicyMode::Plan)),
                record_audit_entries: false,
                ..model_b_spec()
            },
            ReconfigureEvents::Stream,
            Some("restored prompt".into()),
        )
        .await
        .unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(
        store.load_entries(&id).await.unwrap().len(),
        count_before_restore
    );
    let state = handle.branch_state().await.unwrap();
    assert_eq!(state.model, "restored-model");
    assert_eq!(state.provider, None);
    assert_eq!(state.policy_mode, PolicyMode::Plan);

    handle.prompt("check prompt").await.unwrap();
    while let Some(event) = rx.recv().await {
        if matches!(event, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }
    assert_eq!(captured.lock().await[0].0, "restored prompt");
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancellation_skips_queued_writes_but_finishes_admitted_commit_in_order() {
    let (handle, mut events) = control_session(Arc::new(DeterministicCompactor)).await;
    assert!(matches!(
        events.recv().await,
        Some(AgentEvent::SessionReady { .. })
    ));
    let initial = handle.runtime_state();
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, resume) = std::sync::mpsc::channel();
    let write = RuntimeWrite::new(move || {
        entered.send(()).unwrap();
        resume.recv_timeout(Duration::from_secs(5)).unwrap();
        Ok(|| Ok(()))
    });
    let spec = RuntimeReconfigSpec {
        policy: Some(PolicyEngine::safe_defaults().with_mode(PolicyMode::Plan)),
        ..model_b_spec()
    };
    let mut admitted = Box::pin(handle.apply_runtime_update_with_write(
        spec,
        ReconfigureEvents::Stream,
        None,
        Some(write),
    ));
    assert!(futures::poll!(&mut admitted).is_pending());
    tokio::time::timeout(Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();
    drop(admitted);
    let (sent, mut called) = tokio::sync::oneshot::channel();
    let queued = RuntimeWrite::new(move || {
        sent.send(()).unwrap();
        Ok(|| Ok(()))
    });
    let mut abandoned = Box::pin(
        handle
            .apply_setting_with_write(LiveSetting::PolicyMode(PolicyMode::Standard), Some(queued)),
    );
    assert!(futures::poll!(&mut abandoned).is_pending());
    drop(abandoned);
    assert!(events.is_empty());
    release.send(()).unwrap();
    let snapshot = handle.snapshot().await.unwrap();
    let live = handle.runtime_state();
    assert_eq!(live.revision.generation, initial.revision.generation + 1);
    assert_eq!(live.adapters, live.revision);
    assert_eq!(snapshot.model, "model-b");
    assert_eq!(snapshot.policy_mode, PolicyMode::Plan);
    assert_eq!(
        called.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
    assert!(matches!(
        events.try_recv(),
        Ok(AgentEvent::ModelChanged { .. })
    ));
    assert!(matches!(
        events.try_recv(),
        Ok(AgentEvent::PolicyModeChanged {
            current: PolicyMode::Plan,
            ..
        })
    ));
    assert!(events.is_empty());
    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn prompt_only_commit_invalidates_queued_candidate_before_any_side_effects() {
    let (handle, mut events) = control_session(Arc::new(DeterministicCompactor)).await;
    assert!(matches!(
        events.recv().await,
        Some(AgentEvent::SessionReady { .. })
    ));
    let original = handle.runtime_state().revision;
    let branch = handle.branch_state().await.unwrap();
    let mut first =
        Box::pin(handle.update_system_prompt_checked("new prompt".into(), Some(original)));
    assert!(futures::poll!(&mut first).is_pending());

    let (wrote, mut written) = tokio::sync::oneshot::channel();
    let (activated, mut active) = tokio::sync::oneshot::channel();
    let persistence = RuntimeWrite::new(move || {
        wrote.send(()).unwrap();
        Ok(|| Ok(()))
    });
    let guard = RuntimeGuard::new(original).on_commit(move || activated.send(()).unwrap());
    let err = handle
        .apply_runtime_update_checked(
            model_b_spec(),
            ReconfigureEvents::Stream,
            None,
            Some(persistence),
            Some(guard),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("stale runtime revision"));
    assert_eq!(handle.branch_state().await.unwrap(), branch);
    assert!(events.is_empty());
    for signal in [&mut written, &mut active] {
        assert_eq!(
            signal.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        );
    }
    let prompt = handle.runtime_state();
    assert_eq!(prompt.revision.generation, original.generation + 1);
    assert_eq!(prompt.adapters, prompt.revision);
    handle
        .apply_setting(LiveSetting::PolicyMode(PolicyMode::Plan))
        .await
        .unwrap();
    let live = handle.runtime_state();
    assert_eq!(live.revision.generation, prompt.revision.generation + 1);
    assert_eq!(live.adapters, prompt.revision);
    assert_eq!(first.await.unwrap().revision, prompt.revision);
    handle.shutdown().await.unwrap();
}
