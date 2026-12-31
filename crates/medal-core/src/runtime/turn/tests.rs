use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use medal_protocol::{
    CapabilityKind, ConcurrencySafety, SessionEntry, SessionId, ThinkingConfig, ToolCall,
    ToolCallId, ToolSpec, TurnId,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock, mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::compaction::DeterministicCompactor;
use crate::context::HeuristicTokenEstimator;
use crate::error::{CoreError, ProviderError, SandboxError, StoreError, ToolError};
use crate::pipeline::{ApprovalBroker, MalformedInputMap, ToolPipeline};
use crate::policy::PolicyEngine;
use crate::ports::{
    BoxStream, CommandOutput, CommandSpec, ExecutionSandbox, ModelProvider, ModelRequest,
    ModelStreamEvent, PathAccess, ProviderCapabilities, SessionStore, Tool, ToolContext,
    ToolOutput, UserQuestionBroker,
};
use crate::state::SessionState;
use crate::tool::ToolRegistry;

use super::super::config::RuntimeConfig;
use super::super::journal::SessionJournal;
use super::TurnRunner;

struct NoopStore;
#[async_trait]
impl SessionStore for NoopStore {
    async fn append(&self, _: &SessionId, _: &SessionEntry) -> Result<(), StoreError> {
        Ok(())
    }
    async fn load_entries(&self, id: &SessionId) -> Result<Vec<SessionEntry>, StoreError> {
        Err(StoreError::SessionNotFound(*id))
    }
    async fn list_sessions(&self) -> Result<Vec<medal_protocol::SessionMeta>, StoreError> {
        Ok(Vec::new())
    }
}

struct NoopSandbox;
#[async_trait]
impl ExecutionSandbox for NoopSandbox {
    fn validate_path(
        &self,
        path: &std::path::Path,
        _: PathAccess,
    ) -> Result<PathBuf, SandboxError> {
        Ok(path.to_path_buf())
    }
    async fn exec(
        &self,
        _: CommandSpec,
        _: CancellationToken,
    ) -> Result<CommandOutput, SandboxError> {
        Ok(CommandOutput {
            exit_code: Some(0),
            stdout: String::new(),
            stderr: String::new(),
            timed_out: false,
        })
    }
}

struct DummyProvider;
#[async_trait]
impl ModelProvider for DummyProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }
    async fn stream(
        &self,
        _: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        Ok(Box::pin(futures::stream::empty()))
    }
}

struct MutCounterTool(Arc<AtomicUsize>);
#[async_trait]
impl Tool for MutCounterTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mut_counter".to_owned(),
            description: "counts executions".to_owned(),
            input_schema: json!({}),
            concurrency: ConcurrencySafety::MutatingSerial,
            capability: CapabilityKind::FsWrite,
        }
    }
    async fn execute(&self, _: ToolContext, _: Value) -> Result<ToolOutput, ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::text("ran"))
    }
}

#[tokio::test]
async fn execute_batches_bounded_short_circuits_synchronously_on_zero_duration() {
    let executed = Arc::new(AtomicUsize::new(0));
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(MutCounterTool(Arc::clone(&executed))))
        .unwrap();
    let (event_tx, _event_rx) = mpsc::channel(16);
    let (rev_tx, _rev_rx) = watch::channel(0_u64);
    let sid = SessionId::new();
    let runner = TurnRunner {
        config: RuntimeConfig::default(),
        provider: Arc::new(DummyProvider),
        compactor: Arc::new(DeterministicCompactor),
        estimator: Arc::new(HeuristicTokenEstimator),
        journal: SessionJournal::new(
            SessionState::new(sid),
            Arc::new(NoopStore),
            crate::ports::SessionWriteLock::noop(sid),
        ),
        pipeline: ToolPipeline {
            user_intent: String::new(),
            recent_tools: Vec::new(),
            session_id: sid,
            workspace_root: PathBuf::from("/tmp"),
            is_subagent: false,
            allow_user_questions: false,
            sandbox_enabled: true,
            read_only_locked: false,
            default_tool_timeout: Duration::from_secs(5),
            truncation: crate::truncation::TruncationConfig::default(),
            max_batch_inline_bytes: 96 * 1024,
            registry: Arc::new(reg),
            sandbox: Arc::new(NoopSandbox),
            policy: Arc::new(RwLock::new(
                PolicyEngine::safe_defaults()
                    .with_mode(medal_protocol::PolicyMode::BypassApprovals),
            )),
            policy_revision: Arc::new(rev_tx),
            hooks: Arc::new(Vec::new()),
            approvals: ApprovalBroker::new(),
            questions: UserQuestionBroker::new(),
            event_tx: event_tx.clone(),
        },
        thinking: Arc::new(RwLock::new(ThinkingConfig::default())),
        usage_anchor_after: Arc::new(RwLock::new(None)),
        hooks: Arc::new(Vec::new()),
        steer_queue: Arc::new(Mutex::new(VecDeque::new())),
        event_tx,
        cancel: CancellationToken::new(),
    };

    let tool_cancel = CancellationToken::new();
    let calls = vec![ToolCall {
        id: ToolCallId::new("c_zero").unwrap(),
        name: "mut_counter".to_owned(),
        input: json!({}),
    }];
    let (outcomes, failure, timed_out) = runner
        .execute_batches_bounded(
            TurnId::new(),
            calls,
            &MalformedInputMap::new(),
            &tool_cancel,
            Some(Duration::ZERO),
        )
        .await;

    assert!(timed_out);
    assert!(tool_cancel.is_cancelled());
    assert!(matches!(failure, Some(CoreError::Cancelled)));
    assert_eq!(outcomes.len(), 1);
    assert_eq!(
        executed.load(Ordering::SeqCst),
        0,
        "Duration::ZERO must cancel synchronously before any tool executes"
    );
}
