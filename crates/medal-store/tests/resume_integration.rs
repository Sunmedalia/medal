//! 跨进程/跨生命周期端到端恢复与分叉测试（`AgentRuntime` + `JsonlSessionStore`）。
//!
//! 放在 `medal-store` 集成测试中，以严格保持 Workspace Crate 依赖图的无环有向性
//!（`medal-core` 不反向依赖 `medal-store`）。

use std::collections::VecDeque;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::stream;
use medal_core::{
    AgentRuntime, BoxStream, CommandOutput, CommandSpec, DeterministicCompactor, ExecutionSandbox,
    HeuristicTokenEstimator, ModelProvider, ModelRequest, ModelStreamEvent, PathAccess,
    PolicyEngine, ProviderCapabilities, ProviderError, RuntimeConfig, RuntimeDeps, SandboxError,
    SessionState, SessionStore, ToolRegistry,
};
use medal_protocol::{AgentEvent, EntryPayload, StopReason, TokenUsage};
use medal_store::JsonlSessionStore;
use tempfile::tempdir;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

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

struct MockChatProvider {
    replies: Mutex<VecDeque<String>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl MockChatProvider {
    fn new(replies: Vec<&str>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().map(str::to_owned).collect()),
            requests: Mutex::new(Vec::new()),
        }
    }

    async fn recorded(&self) -> Vec<ModelRequest> {
        self.requests.lock().await.clone()
    }
}

#[async_trait]
impl ModelProvider for MockChatProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::default()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        self.requests.lock().await.push(request);
        let text = self
            .replies
            .lock()
            .await
            .pop_front()
            .unwrap_or_else(|| "default reply".to_owned());

        Ok(Box::pin(stream::iter(vec![
            Ok(ModelStreamEvent::TextDelta(text)),
            Ok(ModelStreamEvent::Usage(TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
            })),
            Ok(ModelStreamEvent::Done {
                stop_reason: StopReason::EndTurn,
            }),
        ])))
    }
}

async fn next_event(rx: &mut mpsc::Receiver<AgentEvent>) -> TestResult<AgentEvent> {
    let evt = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await?
        .ok_or("event channel closed unexpectedly")?;
    Ok(evt)
}

async fn wait_turn_done(rx: &mut mpsc::Receiver<AgentEvent>) -> TestResult {
    loop {
        if matches!(next_event(rx).await?, AgentEvent::TurnCompleted { .. }) {
            break;
        }
    }
    Ok(())
}

#[tokio::test]
async fn jsonl_store_persists_resumes_and_forks_branches_across_runtimes() -> TestResult {
    let dir = tempdir()?;
    let store = Arc::new(JsonlSessionStore::new(dir.path()));

    let make_deps = |provider: Arc<dyn ModelProvider>| RuntimeDeps {
        provider,
        store: Arc::clone(&store) as Arc<dyn SessionStore>,
        sandbox: Arc::new(NoopSandbox),
        registry: Arc::new(ToolRegistry::new()),
        policy: PolicyEngine::safe_defaults(),
        hooks: Vec::new(),
        compactor: Arc::new(DeterministicCompactor),
        estimator: Arc::new(HeuristicTokenEstimator),
    };

    // 1. 首次运行：完成 Turn 1 后优雅关闭
    let provider1 = Arc::new(MockChatProvider::new(vec!["reply A1"]));
    let (handle1, mut rx1) = AgentRuntime::spawn_new(
        RuntimeConfig::new("claude-sonnet-4", "system", dir.path()),
        make_deps(provider1),
    )
    .await?;
    let session_id = handle1.session_id();

    let first_ready = next_event(&mut rx1).await?;
    assert!(matches!(first_ready, AgentEvent::SessionReady { .. }));

    handle1.prompt("hello branch A").await?;
    wait_turn_done(&mut rx1).await?;
    handle1.shutdown().await?;
    drop(rx1);

    let entries_after_t1 = store.load_entries(&session_id).await?;
    assert_eq!(entries_after_t1.len(), 3);
    let branch_point_id = entries_after_t1[2].id;

    // 2. 从磁盘恢复会话，先沿分支 A 追加一轮，再 Fork 回 branch_point_id 开启分支 B
    let provider2 = Arc::new(MockChatProvider::new(vec!["reply A2", "reply B1"]));
    let (handle2, mut rx2) = AgentRuntime::resume(
        session_id,
        RuntimeConfig::new("claude-sonnet-4", "system", dir.path()),
        make_deps(Arc::clone(&provider2) as Arc<dyn ModelProvider>),
    )
    .await?;

    let resumed_ready = next_event(&mut rx2).await?;
    assert!(matches!(
        resumed_ready,
        AgentEvent::SessionReady {
            session_id: sid,
            head_entry_id: Some(head),
        } if sid == session_id && head == branch_point_id
    ));

    handle2.prompt("follow up A").await?;
    wait_turn_done(&mut rx2).await?;

    handle2.fork(branch_point_id).await?;
    let fork_evt = next_event(&mut rx2).await?;
    assert!(matches!(
        fork_evt,
        AgentEvent::SessionForked {
            from_entry_id,
            new_head_id
        } if from_entry_id == branch_point_id && new_head_id == branch_point_id
    ));

    handle2.prompt("explore branch B").await?;
    wait_turn_done(&mut rx2).await?;
    handle2.shutdown().await?;

    // 3. 验证分支 B 请求不包含分支 A 的 follow up A
    let reqs2 = provider2.recorded().await;
    assert_eq!(reqs2.len(), 2);
    let branch_b_msgs = format!("{:?}", reqs2[1].messages);
    assert!(branch_b_msgs.contains("hello branch A"));
    assert!(branch_b_msgs.contains("explore branch B"));
    assert!(!branch_b_msgs.contains("follow up A"));

    // 4. 校验磁盘日志同时完整保留分支 A、分支 B 与持久化 BranchSwitched 节点，且重构后的 active_branch 指向分支 B
    let all_disk_entries = store.load_entries(&session_id).await?;
    assert_eq!(all_disk_entries.len(), 8);
    let rebuilt = SessionState::from_entries(session_id, all_disk_entries)?;
    let active_branch_dump = format!("{:?}", rebuilt.active_branch()?);
    assert!(active_branch_dump.contains("explore branch B"));
    assert!(!active_branch_dump.contains("follow up A"));

    let metas = store.list_sessions().await?;
    assert_eq!(metas.len(), 1);
    assert_eq!(metas[0].title.as_deref(), Some("hello branch A"));
    assert_eq!(metas[0].entry_count, 8);

    assert!(
        rebuilt
            .all_entries()
            .iter()
            .any(|e| matches!(e.payload, EntryPayload::AssistantMessage { .. }))
    );

    Ok(())
}

#[tokio::test]
async fn fork_persists_head_across_restart_without_new_turn() -> TestResult {
    let dir = tempdir()?;
    let store = Arc::new(JsonlSessionStore::new(dir.path()));

    let make_deps = |provider: Arc<dyn ModelProvider>| RuntimeDeps {
        provider,
        store: Arc::clone(&store) as Arc<dyn SessionStore>,
        sandbox: Arc::new(NoopSandbox),
        registry: Arc::new(ToolRegistry::new()),
        policy: PolicyEngine::safe_defaults(),
        hooks: Vec::new(),
        compactor: Arc::new(DeterministicCompactor),
        estimator: Arc::new(HeuristicTokenEstimator),
    };

    // 1. 跑完两轮，拿到 Turn 1 末尾作为分叉点
    let (handle1, mut rx1) = AgentRuntime::spawn_new(
        RuntimeConfig::new("claude-sonnet-4", "system", dir.path()),
        make_deps(Arc::new(MockChatProvider::new(vec!["reply 1", "reply 2"]))),
    )
    .await?;
    let session_id = handle1.session_id();
    let _ = next_event(&mut rx1).await?;

    handle1.prompt("turn 1").await?;
    wait_turn_done(&mut rx1).await?;
    let entries_t1 = store.load_entries(&session_id).await?;
    let branch_point_id = entries_t1.last().ok_or("missing turn 1 entry")?.id;

    handle1.prompt("turn 2").await?;
    wait_turn_done(&mut rx1).await?;

    // 2. 仅执行 fork 后不发任何新消息直接关机
    handle1.fork(branch_point_id).await?;
    let _ = next_event(&mut rx1).await?;
    handle1.shutdown().await?;

    // 3. 跨重启恢复后，活跃分支应精准停留在分叉点
    let (handle2, mut rx2) = AgentRuntime::resume(
        session_id,
        RuntimeConfig::new("claude-sonnet-4", "system", dir.path()),
        make_deps(Arc::new(MockChatProvider::new(vec![]))),
    )
    .await?;
    let ready2 = next_event(&mut rx2).await?;
    assert!(matches!(
        ready2,
        AgentEvent::SessionReady {
            head_entry_id: Some(head),
            ..
        } if head == branch_point_id
    ));
    let active2 = handle2.active_branch().await?;
    assert_eq!(active2.last().map(|e| e.id), Some(branch_point_id));
    handle2.shutdown().await?;

    Ok(())
}

#[tokio::test]
async fn runtime_resumes_after_trailing_nul_crash_and_lists_despite_corrupted_sibling() -> TestResult
{
    let dir = tempdir()?;
    let store = Arc::new(JsonlSessionStore::new(dir.path()));

    let make_deps = |provider: Arc<dyn ModelProvider>| RuntimeDeps {
        provider,
        store: Arc::clone(&store) as Arc<dyn SessionStore>,
        sandbox: Arc::new(NoopSandbox),
        registry: Arc::new(ToolRegistry::new()),
        policy: PolicyEngine::safe_defaults(),
        hooks: Vec::new(),
        compactor: Arc::new(DeterministicCompactor),
        estimator: Arc::new(HeuristicTokenEstimator),
    };

    // 1. 完成首轮对话并落盘
    let (handle1, mut rx1) = AgentRuntime::spawn_new(
        RuntimeConfig::new("claude-sonnet-4", "system", dir.path()),
        make_deps(Arc::new(MockChatProvider::new(vec!["reply before crash"]))),
    )
    .await?;
    let session_id = handle1.session_id();
    let _ = next_event(&mut rx1).await?;
    handle1.prompt("before power loss").await?;
    wait_turn_done(&mut rx1).await?;
    handle1.shutdown().await?;

    // 2. 模拟掉电：在主会话末尾追加部分 JSON + 零字节块，并在同目录放入损坏的兄弟会话文件
    let session_path = dir.path().join(format!("{session_id}.jsonl"));
    let mut crashed_bytes = tokio::fs::read(&session_path).await?;
    crashed_bytes.extend_from_slice(br#"{"schema_version":1,"id":"partial"#);
    crashed_bytes.extend_from_slice(&[0u8; 2048]);
    tokio::fs::write(&session_path, crashed_bytes).await?;

    let broken_sibling = medal_protocol::SessionId::new();
    tokio::fs::write(
        dir.path().join(format!("{broken_sibling}.jsonl")),
        b"corrupted-sibling-line\n",
    )
    .await?;

    // 3. list_sessions 跳过损坏兄弟文件并正常返回可恢复会话
    let listed = store.list_sessions().await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, session_id);
    assert!(dir.path().join("index.json").exists());

    // 4. 恢复会话并继续对话：尾部 NUL 块自动截断，后续严格校验读取完全通过
    let (handle2, mut rx2) = AgentRuntime::resume(
        session_id,
        RuntimeConfig::new("claude-sonnet-4", "system", dir.path()),
        make_deps(Arc::new(MockChatProvider::new(vec!["reply after crash"]))),
    )
    .await?;
    let _ = next_event(&mut rx2).await?;
    handle2.prompt("after power loss").await?;
    wait_turn_done(&mut rx2).await?;
    handle2.shutdown().await?;

    let strict_store = JsonlSessionStore::new(dir.path()).with_recover_truncated_tail(false);
    let entries = strict_store.load_entries(&session_id).await?;
    assert_eq!(entries.len(), 5);

    Ok(())
}

struct CountingStore {
    inner: Arc<JsonlSessionStore>,
    loads: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl SessionStore for CountingStore {
    async fn acquire_write_lock(
        &self,
        session_id: &medal_protocol::SessionId,
    ) -> Result<medal_core::SessionWriteLock, medal_core::StoreError> {
        self.inner.acquire_write_lock(session_id).await
    }

    async fn append_locked(
        &self,
        lock: &medal_core::SessionWriteLock,
        entry: &medal_protocol::SessionEntry,
    ) -> Result<(), medal_core::StoreError> {
        self.inner.append_locked(lock, entry).await
    }

    async fn append(
        &self,
        session_id: &medal_protocol::SessionId,
        entry: &medal_protocol::SessionEntry,
    ) -> Result<(), medal_core::StoreError> {
        self.inner.append(session_id, entry).await
    }

    async fn load_entries(
        &self,
        session_id: &medal_protocol::SessionId,
    ) -> Result<Vec<medal_protocol::SessionEntry>, medal_core::StoreError> {
        self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.load_entries(session_id).await
    }

    async fn list_sessions(
        &self,
    ) -> Result<Vec<medal_protocol::SessionMeta>, medal_core::StoreError> {
        self.inner.list_sessions().await
    }

    async fn delete_session(
        &self,
        session_id: &medal_protocol::SessionId,
    ) -> Result<(), medal_core::StoreError> {
        self.inner.delete_session(session_id).await
    }
}

#[tokio::test]
async fn active_runtime_holds_session_write_lock_until_shutdown_and_resume_prepared_loads_once()
-> TestResult {
    use medal_core::{CoreError, StoreError};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempdir()?;
    let inner = Arc::new(JsonlSessionStore::new(dir.path()));
    let counting = Arc::new(CountingStore {
        inner: Arc::clone(&inner),
        loads: AtomicUsize::new(0),
    });
    let external = JsonlSessionStore::new(dir.path());

    let make_deps = |provider: Arc<dyn ModelProvider>| RuntimeDeps {
        provider,
        store: Arc::clone(&counting) as Arc<dyn SessionStore>,
        sandbox: Arc::new(NoopSandbox),
        registry: Arc::new(ToolRegistry::new()),
        policy: PolicyEngine::safe_defaults(),
        hooks: Vec::new(),
        compactor: Arc::new(DeterministicCompactor),
        estimator: Arc::new(HeuristicTokenEstimator),
    };

    // 1. 活跃运行时持有独占写锁：外部第二实例无法 resume/delete/append，但可以 load/list
    let (handle1, mut rx1) = AgentRuntime::spawn_new(
        RuntimeConfig::new("claude-sonnet-4", "system", dir.path()),
        make_deps(Arc::new(MockChatProvider::new(vec!["reply 1"]))),
    )
    .await?;
    let sid = handle1.session_id();
    let _ = next_event(&mut rx1).await?;

    let second_resume = AgentRuntime::resume(
        sid,
        RuntimeConfig::new("claude-sonnet-4", "system", dir.path()),
        make_deps(Arc::new(MockChatProvider::new(vec![]))),
    )
    .await;
    assert!(matches!(
        second_resume,
        Err(CoreError::Store(StoreError::SessionBusy { session_id })) if session_id == sid
    ));
    assert!(matches!(
        external.delete_session(&sid).await,
        Err(StoreError::SessionBusy { session_id }) if session_id == sid
    ));
    assert_eq!(external.load_entries(&sid).await?.len(), 1);
    assert_eq!(external.list_sessions().await?.len(), 1);

    handle1.prompt("turn 1").await?;
    wait_turn_done(&mut rx1).await?;
    handle1.shutdown().await?;

    // 2. 停机后立刻通过 prepare_resume + resume_prepared 恢复，全程仅读取磁盘 1 次
    counting.loads.store(0, Ordering::SeqCst);
    let prepared = AgentRuntime::prepare_resume(sid, counting.as_ref()).await?;
    assert_eq!(prepared.state().len(), 3);
    assert_eq!(counting.loads.load(Ordering::SeqCst), 1);

    let (handle2, mut rx2) = AgentRuntime::resume_prepared(
        prepared,
        RuntimeConfig::new("claude-sonnet-4", "system", dir.path()),
        make_deps(Arc::new(MockChatProvider::new(vec!["reply 2"]))),
    )
    .await?;
    let _ = next_event(&mut rx2).await?;
    assert_eq!(
        counting.loads.load(Ordering::SeqCst),
        1,
        "resume_prepared must not re-read JSONL from disk"
    );

    handle2.prompt("turn 2").await?;
    wait_turn_done(&mut rx2).await?;
    handle2.shutdown().await?;

    external.delete_session(&sid).await?;
    assert_eq!(
        external.list_sessions().await?,
        [] as [medal_protocol::SessionMeta; 0]
    );
    Ok(())
}
