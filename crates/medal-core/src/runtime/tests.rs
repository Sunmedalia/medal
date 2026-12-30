use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use medal_protocol::{
    AgentEvent, CacheTtl, EntryPayload, PolicyMode, SessionEntry, SessionId, StopReason,
    ThinkingConfig, ToolCallId,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::context::ContextBudget;
use crate::error::ProviderError;
use crate::policy::PolicyEngine;
use crate::ports::{ExecutionSandbox, ModelProvider, ModelRequest, ModelStreamEvent, SessionStore};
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
            provider: Arc::new(FixedProvider("reloaded")),
            compactor: Arc::new(DeterministicCompactor),
            budget: ContextBudget {
                context_window: 500_000,
                ..ContextBudget::default()
            },
            max_tokens: 4096,
            thinking: ThinkingConfig::disabled(),
            cache_ttl: CacheTtl::Extended,
            max_turn_steps: 12,
            registry: None,
            sandbox: Some((Arc::new(StubSandbox), true)),
            policy: None,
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
    handle
        .reconfigure(RuntimeReconfigSpec {
            model_id: "model-b".to_owned(),
            provider: Arc::new(FixedProvider("b-reply")),
            compactor: Arc::new(DeterministicCompactor),
            budget: ContextBudget::default(),
            max_tokens: 8192,
            thinking: ThinkingConfig::disabled(),
            cache_ttl: CacheTtl::Standard,
            max_turn_steps: 20,
            registry: None,
            sandbox: None,
            policy: None,
        })
        .await
        .unwrap();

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

struct CapturePromptProvider {
    captured: Arc<Mutex<Vec<String>>>,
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
        self.captured.lock().await.push(request.system_prompt);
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
    assert!(prompts[0].starts_with("reloaded-sys\n\nappended-once"));
    assert_eq!(prompts[0].matches("appended-once").count(), 1);
    assert!(prompts[0].contains("read-only Plan mode"));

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
    assert_eq!(prompts[1], "reloaded-sys\n\nappended-once");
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
