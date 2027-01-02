use std::collections::VecDeque;
use std::error::Error;
use std::sync::Arc;

use async_trait::async_trait;
use futures::stream;
use medal_core::{
    BoxStream, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities, ProviderError,
    SessionStore,
};
use medal_protocol::{
    AgentEvent, ApprovalDecision, PolicyMode, StopReason, TokenUsage, ToolCallId,
};
use medal_provider::ModelCatalog;
use medal_store::JsonlSessionStore;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::Mutex;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct ScriptedProvider {
    queue: Mutex<VecDeque<Vec<Result<ModelStreamEvent, ProviderError>>>>,
    prompts: Mutex<Vec<String>>,
}

impl ScriptedProvider {
    fn new(steps: Vec<Vec<Result<ModelStreamEvent, ProviderError>>>) -> Self {
        Self {
            queue: Mutex::new(steps.into()),
            prompts: Mutex::new(Vec::new()),
        }
    }

    async fn prompts(&self) -> Vec<String> {
        self.prompts.lock().await.clone()
    }
}

#[async_trait]
impl ModelProvider for ScriptedProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::claude_5_6()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        self.prompts.lock().await.push(request.system_prompt);
        let events = self.queue.lock().await.pop_front().unwrap_or_else(|| {
            vec![
                Ok(ModelStreamEvent::TextDelta("done".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]
        });
        Ok(Box::pin(stream::iter(events)))
    }
}

fn single_tool_step(
    id: &str,
    name: &str,
    args: &Value,
) -> TestResult<Vec<Result<ModelStreamEvent, ProviderError>>> {
    let call_id = ToolCallId::new(id)?;
    Ok(vec![
        Ok(ModelStreamEvent::ToolCallStart {
            id: call_id.clone(),
            name: name.to_owned(),
        }),
        Ok(ModelStreamEvent::ToolCallArgsDelta {
            id: call_id.clone(),
            delta: args.to_string(),
        }),
        Ok(ModelStreamEvent::ToolCallEnd { id: call_id }),
        Ok(ModelStreamEvent::Usage(TokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        })),
        Ok(ModelStreamEvent::Done {
            stop_reason: StopReason::ToolUse,
        }),
    ])
}

fn text_step(text: &str) -> Vec<Result<ModelStreamEvent, ProviderError>> {
    vec![
        Ok(ModelStreamEvent::TextDelta(text.to_owned())),
        Ok(ModelStreamEvent::Usage(TokenUsage {
            input_tokens: 50,
            output_tokens: 15,
            cache_read_tokens: 80,
            cache_write_tokens: 0,
        })),
        Ok(ModelStreamEvent::Done {
            stop_reason: StopReason::EndTurn,
        }),
    ]
}
use medal_bootstrap::{
    LaunchOptions,
    client::{Client, Launch},
    config::resolve_config,
};

fn launch(
    ws: &std::path::Path,
    dir: &std::path::Path,
    provider: Arc<dyn ModelProvider>,
) -> TestResult<Launch> {
    let options = LaunchOptions {
        no_sandbox: true,
        mode: Some(PolicyMode::Standard),
        model: Some("claude-sonnet-5-6".into()),
        session_dir: Some(dir.into()),
        no_skills: true,
        no_memory: true,
        ..LaunchOptions::new(ws)
    };
    let mut launch = Launch::new(resolve_config(
        &options,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )?);
    launch.provider = Some(provider);
    launch.options.interactive = true;
    Ok(launch)
}

async fn turn(
    client: &mut Client,
    decision: Option<ApprovalDecision>,
) -> TestResult<(String, StopReason)> {
    client.prompt("task").await?;
    let mut output = String::new();
    while let Some(event) =
        tokio::time::timeout(std::time::Duration::from_secs(10), client.events().recv()).await?
    {
        match event {
            AgentEvent::ModelTextDelta { delta, .. } => output.push_str(&delta),
            AgentEvent::ApprovalRequested { call_id, .. } => {
                assert!(client.handle().idle_branch().await.is_err());
                if let Some(d) = decision.clone() {
                    client.approve(call_id, d).await?;
                } else {
                    client.cancel().await?;
                }
            }
            AgentEvent::UserQuestionRequested { call_id, .. } => {
                client
                    .answer_question(
                        call_id,
                        medal_protocol::UserQuestionResponse {
                            selected_options: vec!["yes".into()],
                            freeform_text: None,
                            cancelled: false,
                        },
                    )
                    .await?;
            }
            AgentEvent::TurnCompleted { stop_reason, .. } => return Ok((output, stop_reason)),
            AgentEvent::Error { message, .. } => return Err(message.into()),
            _ => {}
        }
    }
    Err("stream ended".into())
}

#[tokio::test]
async fn independent_client_preserves_history_and_checks_restore_before_rewind() -> TestResult {
    let ws = tempdir()?;
    let dir = tempdir()?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        single_tool_step("a", "write_file", &json!({"path":"a.txt","content":"ok"}))?,
        text_step("done"),
        single_tool_step("b", "write_file", &json!({"path":"b.txt","content":"bad"}))?,
        text_step("denied"),
        single_tool_step(
            "c",
            "ask_user",
            &json!({"question":"Continue?","options":[{"label":"yes"},{"label":"no"}]}),
        )?,
        text_step("answered"),
        single_tool_step("d", "write_file", &json!({"path":"d.txt","content":"bad"}))?,
    ]));
    let start = || launch(ws.path(), dir.path(), provider.clone());
    let mut client = Client::new_session(start()?).await?;
    let id = client.handle().session_id();
    assert_eq!(
        turn(&mut client, Some(ApprovalDecision::ApproveOnce)).await?,
        ("done".into(), StopReason::EndTurn)
    );
    let path = ws.path().join("a.txt");
    assert_eq!(std::fs::read_to_string(&path)?, "ok");
    assert_eq!(client.changes(1).await?.rows.len(), 1);
    assert!(client.preview_restore(1, 1).await?.diff.is_some());
    let mut invalid = start()?;
    invalid.config.session_dir = ws.path().join("other");
    let previous = client.handle().clone();
    let before = client.status().await?.head_entry_id;
    assert!(client.switch_session(invalid, Some(id)).await.is_err());
    assert_eq!(client.generation(), 0);
    assert_eq!(previous.status().await?.head_entry_id, before);
    client.switch_session(start()?, Some(id)).await?;
    assert_eq!(client.generation(), 1);
    assert_eq!(client.handle().session_id(), id);
    assert_eq!(client.status().await?.head_entry_id, before);
    assert!(previous.status().await.is_err());
    let old = previous.runtime_state().revision;
    let current = client.runtime_state().revision;
    assert_eq!(old.generation, current.generation);
    assert!(
        client
            .handle()
            .update_system_prompt_checked("stale".into(), Some(old))
            .await
            .is_err()
    );
    assert_eq!(client.runtime_state().revision, current);
    assert_eq!(client.changes(1).await?.rows.len(), 1);
    assert!(client.handle().handoff(None, 0).await.is_err());
    let status = client.status().await?;
    let prepared = client
        .handle()
        .handoff(status.head_entry_id, status.context.total_dag_entries)
        .await?;
    let store = JsonlSessionStore::new(dir.path());
    assert!(matches!(
        store.acquire_write_lock(&id).await,
        Err(medal_core::StoreError::SessionBusy { .. })
    ));
    drop(prepared);
    client.shutdown().await;
    let mut client = Client::resume(start()?, id).await?;
    assert_eq!(
        turn(&mut client, Some(ApprovalDecision::Deny { reason: None }))
            .await?
            .0,
        "denied"
    );
    assert!(!ws.path().join("b.txt").exists());
    assert_eq!(turn(&mut client, None).await?.0, "answered");
    assert_eq!(turn(&mut client, None).await?.1, StopReason::Cancelled);
    assert!(!ws.path().join("d.txt").exists());
    client.set_policy_mode(PolicyMode::Plan).await?;
    assert!(client.restore(1, None).await.is_err());
    client.set_policy_mode(PolicyMode::Standard).await?;
    let point = client.handle().rewind_points().await?.remove(0);
    let head = client.status().await?.head_entry_id;
    std::fs::write(&path, "external")?;
    assert!(client.rewind(&point, true).await.is_err());
    assert_eq!(client.status().await?.head_entry_id, head);
    assert_eq!(std::fs::read_to_string(&path)?, "external");
    std::fs::write(&path, "ok")?;
    client.rewind(&point, true).await?;
    assert!(!path.exists());
    assert_eq!(
        client.handle().rewind_points().await?,
        Vec::<medal_core::RewindPoint>::new()
    );
    client.switch_session(start()?, None).await?;
    assert_eq!(client.generation(), 1);
    assert_ne!(client.handle().session_id(), id);
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn settings_are_confirmed_and_invalid_switch_preserves_active_model() -> TestResult {
    let ws = tempdir()?;
    let dir = tempdir()?;
    let mut options = launch(
        ws.path(),
        dir.path(),
        Arc::new(ScriptedProvider::new(vec![])),
    )?;
    let mut auth = medal_bootstrap::auth::AuthStore::new();
    auth.insert(
        "openai",
        medal_bootstrap::auth::StoredCredential::ApiKey {
            key: "offline-test-key".into(),
            base_url: None,
            protocol: None,
        },
    );
    options.options.auth_store = Some(auth);
    let mut client = Client::new_session(options).await?;
    let original = client.status().await?.model;
    client
        .set_thinking(medal_core::ThinkingConfig::disabled())
        .await?;
    assert!(!client.snapshot().await?.thinking.is_enabled());
    for mode in [PolicyMode::Yolo, PolicyMode::Yolo, PolicyMode::Standard] {
        client.set_policy_mode(mode).await?;
        let status = client.status().await?;
        assert_eq!(status.policy_mode, mode);
        assert!(!status.thinking.is_enabled());
    }
    assert!(client.switch_model("").await.is_err());
    assert_eq!(client.status().await?.model, original);
    client.switch_model("gpt-6.3-astra").await?;
    assert_eq!(client.status().await?.model, "gpt-6.3-astra");
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn launch_conflicts_sandbox_lock_and_yolo_resume_boundaries_hold() -> TestResult {
    let ws = tempdir()?;
    let dir = tempdir()?;
    let catalog = ModelCatalog::builtin();

    // 1. Conflicting LaunchOptions must be rejected without clap.
    let mut bad_sandbox = LaunchOptions::new(ws.path());
    bad_sandbox.sandbox = Some(medal_bootstrap::SandboxMode::ReadOnly);
    bad_sandbox.no_sandbox = true;
    assert!(resolve_config(&bad_sandbox, None, None, &catalog, false, |_| None).is_err());

    let mut bad_cfg = LaunchOptions::new(ws.path());
    bad_cfg.config = Some(ws.path().join("explicit.toml"));
    bad_cfg.trust_project_config = true;
    assert!(resolve_config(&bad_cfg, None, None, &catalog, false, |_| None).is_err());

    // 2. Sandbox-locked Client rejects PolicyMode::Yolo both via Client and direct actor handle.
    let mut locked_opts = LaunchOptions::new(ws.path());
    locked_opts.session_dir = Some(dir.path().to_path_buf());
    locked_opts.sandbox = Some(medal_bootstrap::SandboxMode::WorkspaceWrite);
    locked_opts.no_memory = true;
    locked_opts.no_skills = true;
    let locked_cfg = resolve_config(&locked_opts, None, None, &catalog, false, |_| None)?;
    if medal_bootstrap::wiring::build_sandbox_with_spill(&locked_cfg, None).is_ok() {
        let mut launch_locked = Launch::new(locked_cfg);
        launch_locked.provider = Some(Arc::new(ScriptedProvider::new(vec![])));
        let mut client = Client::new_session(launch_locked).await?;
        assert!(client.set_policy_mode(PolicyMode::Yolo).await.is_err());
        assert!(
            client
                .handle()
                .apply_setting(medal_core::LiveSetting::PolicyMode(PolicyMode::Yolo))
                .await
                .is_err()
        );
        assert_eq!(client.status().await?.policy_mode, PolicyMode::Standard);
        client.shutdown().await;
    }

    // 3. Resuming a Standard session under a default-YOLO global config restores sandbox_enabled.
    let mut std_launch = launch(
        ws.path(),
        dir.path(),
        Arc::new(ScriptedProvider::new(vec![text_step("hello")])),
    )?;
    std_launch.options.catalog = Some(catalog.clone());
    let mut std_client = Client::new_session(std_launch).await?;
    let sid = std_client.handle().session_id();
    assert_eq!(turn(&mut std_client, None).await?.0, "hello");
    std_client.shutdown().await;

    let yolo_global = medal_bootstrap::config::FileConfig {
        policy_mode: Some("yolo".into()),
        ..Default::default()
    };
    let mut yolo_opts = LaunchOptions::new(ws.path());
    yolo_opts.session_dir = Some(dir.path().to_path_buf());
    yolo_opts.no_memory = true;
    yolo_opts.no_skills = true;
    let yolo_cfg = resolve_config(
        &yolo_opts,
        Some(yolo_global.clone()),
        None,
        &catalog,
        false,
        |_| None,
    )?;
    assert_eq!(yolo_cfg.policy_mode, PolicyMode::Yolo);
    assert!(!yolo_cfg.sandbox_enabled);
    let mut mut_catalog = catalog.clone();
    let (resumed_cfg, _prepared, _warnings) =
        medal_bootstrap::resume::apply_startup_resume_settings(
            &yolo_cfg,
            None,
            Some(&yolo_global),
            None,
            &mut mut_catalog,
            &medal_bootstrap::auth::AuthStore::default(),
            sid,
            None,
            true,
        )
        .await?;
    assert_eq!(resumed_cfg.policy_mode, PolicyMode::Standard);
    assert!(
        resumed_cfg.sandbox_enabled,
        "leaving default-YOLO on resume must restore OS sandbox"
    );
    Ok(())
}

/// Fail after the actual replacement, before the app can publish any per-call metadata.
struct InterruptedFiles(medal_sandbox::WorkspacePathGuard);

impl medal_app::workspace::WorkspaceFiles for InterruptedFiles {
    fn canonical_root(&self) -> &std::path::Path {
        self.0.canonical_root()
    }
    fn current(
        &self,
        path: &std::path::Path,
    ) -> Result<Option<String>, medal_app::error::AppError> {
        Ok(Some(medal_store::sha256_hex(&std::fs::read(
            self.canonical_root().join(path),
        )?)))
    }
    fn restore_checked(
        &self,
        path: &std::path::Path,
        expected: &[u8],
        before: Option<&[u8]>,
    ) -> Result<(), medal_app::error::AppError> {
        self.0
            .restore_checked(path, expected, before)
            .map_err(|e| medal_app::error::AppError::Config(e.to_string()))?;
        Err(medal_app::error::AppError::Config(
            "injected interruption".into(),
        ))
    }
    fn diff(&self, summary: String, _: &str, _: &str, _: &str) -> String {
        summary
    }
}

#[tokio::test]
async fn interrupted_rewind_reopens_without_writes_and_requires_matching_confirmation() -> TestResult
{
    use medal_app::workspace::{Operation, inspect};
    use medal_store::snapshots::WorkspaceSnapshots;
    let ws = tempdir()?;
    let dir = tempdir()?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        single_tool_step("one", "write_file", &json!({"path":"a","content":"one"}))?,
        single_tool_step("two", "write_file", &json!({"path":"b","content":"two"}))?,
        text_step("finished"),
    ]));
    let start = || launch(ws.path(), dir.path(), provider.clone());
    let mut client = Client::new_session(start()?).await?;
    turn(&mut client, Some(ApprovalDecision::ApproveOnce)).await?;
    let sid = client.handle().session_id();
    let point = client.handle().rewind_points().await?.remove(0);
    let head = client.status().await?.head_entry_id;
    let files = InterruptedFiles(medal_sandbox::WorkspacePathGuard::new(ws.path())?);
    let store = WorkspaceSnapshots::new(Some(dir.path().to_owned()));
    let policy = medal_bootstrap::wiring::build_policy_engine(&start()?.config);
    let op = Operation::Rewind {
        user: point.user_entry_id,
        parent: point.parent_entry_id.ok_or("missing parent")?,
    };
    let err = inspect(
        client.handle(),
        Arc::new(store),
        files,
        policy,
        false,
        1,
        op,
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("injected interruption"), "{err}");
    assert_eq!(client.status().await?.head_entry_id, head);
    client.shutdown().await;

    let mut client = Client::resume(start()?, sid).await?;
    assert!(
        client
            .host()
            .warnings
            .iter()
            .any(|s| s.contains("/rewind 1 both --confirm"))
    );
    let a = ws.path().join("a");
    let b = ws.path().join("b");
    assert!(!a.exists());
    assert_eq!(std::fs::read_to_string(&b)?, "two");
    let pending = client.changes(1).await?.pending.ok_or("missing progress")?;
    assert_eq!(pending.total, 2);
    assert_eq!(pending.head, head.ok_or("missing head")?);
    assert!(client.restore(1, None).await.is_err());
    assert!(client.restore(1, Some(2)).await.is_err());
    std::fs::write(&b, "external")?;
    assert!(client.rewind(&point, true).await.is_err());
    assert_eq!(std::fs::read_to_string(&b)?, "external");
    assert_eq!(client.status().await?.head_entry_id, head);
    std::fs::write(&b, "two")?;
    assert_eq!(
        Some(client.rewind(&point, true).await?),
        point.parent_entry_id
    );
    assert!(!a.exists() && !b.exists());
    assert!(client.changes(1).await?.pending.is_none());
    assert!(client.rewind(&point, true).await.is_err());
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn cancelling_client_still_serializes_blocking_workspace_writes() -> TestResult {
    use tokio::time::{Duration, timeout};
    let ws = tempdir()?;
    let dir = tempdir()?;
    let client = Client::new_session(launch(
        ws.path(),
        dir.path(),
        Arc::new(ScriptedProvider::new(vec![])),
    )?)
    .await?;
    let handle = client.handle().clone();
    let (started, wait) = tokio::sync::oneshot::channel();
    let (release, finish) = std::sync::mpsc::channel();
    let task = tokio::spawn(async move {
        handle
            .update_workspace::<(), medal_core::CoreError>(
                None,
                move |_, _| {
                    let _ = started.send(());
                    let _ = finish.recv_timeout(Duration::from_secs(5));
                    Ok(())
                },
                || {},
            )
            .await
    });
    timeout(Duration::from_secs(5), wait).await??;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let mut status = Box::pin(client.status());
    assert!(
        timeout(Duration::from_millis(30), &mut status)
            .await
            .is_err()
    );
    release.send(())?;
    timeout(Duration::from_secs(5), status).await??;
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn busy_switch_keeps_current_writer_until_the_destination_is_ready() -> TestResult {
    let ws = tempdir()?;
    let dir = tempdir()?;
    let start = || {
        launch(
            ws.path(),
            dir.path(),
            Arc::new(ScriptedProvider::new(vec![])),
        )
    };
    let mut current = Client::new_session(start()?).await?;
    let mut other = Client::new_session(start()?).await?;
    turn(&mut current, None).await?;
    turn(&mut other, None).await?;
    let old = current.handle().clone();
    let target = other.handle().session_id();
    let store = JsonlSessionStore::new(dir.path());
    assert!(
        current
            .switch_session(start()?, Some(target))
            .await
            .is_err()
    );
    assert_eq!(current.generation(), 0);
    assert_eq!(current.handle().session_id(), old.session_id());
    old.status().await?;
    assert!(matches!(
        store.acquire_write_lock(&old.session_id()).await,
        Err(medal_core::StoreError::SessionBusy { .. })
    ));
    other.shutdown().await;
    current.switch_session(start()?, Some(target)).await?;
    assert_eq!(current.generation(), 1);
    assert_eq!(current.handle().session_id(), target);
    assert!(old.status().await.is_err());
    drop(store.acquire_write_lock(&old.session_id()).await?);
    assert!(matches!(
        store.acquire_write_lock(&target).await,
        Err(medal_core::StoreError::SessionBusy { .. })
    ));
    current.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn committed_checkpoint_does_not_resurface_after_new_turns() -> TestResult {
    use medal_core::snapshots::{RestoreProgress, SnapshotStore};
    use medal_store::snapshots::WorkspaceSnapshots;
    let ws = tempdir()?;
    let dir = tempdir()?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        single_tool_step("t1", "write_file", &json!({"path":"a","content":"one"}))?,
        text_step("done1"),
        single_tool_step("t2", "write_file", &json!({"path":"b","content":"two"}))?,
        text_step("done2"),
    ]));
    let start = || launch(ws.path(), dir.path(), provider.clone());
    let mut client = Client::new_session(start()?).await?;
    turn(&mut client, Some(ApprovalDecision::ApproveOnce)).await?;
    let sid = client.handle().session_id();
    let old_head = client
        .status()
        .await?
        .head_entry_id
        .ok_or("missing old head")?;
    let point = client.handle().rewind_points().await?.remove(0);
    let target = client.rewind(&point, true).await?;
    // Simulate a crash right after the fork committed, before restore-v1.json was deleted.
    let snapshots = WorkspaceSnapshots::new(Some(dir.path().to_owned()));
    snapshots.save_restore(
        sid,
        Some(&RestoreProgress {
            head: old_head,
            from: 1,
            index: None,
            target: Some(target),
            plan: [7; 32],
            next: 1,
            total: 1,
        }),
    )?;
    client.shutdown().await;

    let mut client = Client::resume(start()?, sid).await?;
    assert!(
        client.host().warnings.is_empty(),
        "{:?}",
        client.host().warnings
    );
    assert!(client.changes(1).await?.pending.is_none());
    // Advance the session past the fork target with a new turn.
    turn(&mut client, Some(ApprovalDecision::ApproveOnce)).await?;
    client.shutdown().await;

    let mut client = Client::resume(start()?, sid).await?;
    assert!(
        client.host().warnings.is_empty(),
        "{:?}",
        client.host().warnings
    );
    assert!(client.changes(1).await?.pending.is_none());
    let next_point = client.handle().rewind_points().await?.remove(0);
    client.rewind(&next_point, true).await?;
    assert!(!ws.path().join("b").exists());
    assert!(snapshots.pending_restore(sid)?.is_none());
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn cancelling_client_during_rewind_commit_still_runs_after_fork_cleanup() -> TestResult {
    use tokio::time::{Duration, timeout};
    let ws = tempdir()?;
    let dir = tempdir()?;
    let provider = Arc::new(ScriptedProvider::new(vec![text_step("hello")]));
    let mut client = Client::new_session(launch(ws.path(), dir.path(), provider)?).await?;
    turn(&mut client, None).await?;
    let parent = client
        .handle()
        .rewind_points()
        .await?
        .remove(0)
        .parent_entry_id
        .ok_or("missing parent")?;
    let handle = client.handle().clone();
    let (cleanup_started, wait_cleanup) = tokio::sync::oneshot::channel();
    let (release_cleanup, finish_cleanup) = std::sync::mpsc::channel();
    let cleaned = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cleaned_flag = cleaned.clone();
    let task = tokio::spawn(async move {
        handle
            .update_workspace::<(), medal_core::CoreError>(
                Some(parent),
                move |_, _| Ok(()),
                move || {
                    let _ = cleanup_started.send(());
                    let _ = finish_cleanup.recv_timeout(Duration::from_secs(5));
                    cleaned_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                },
            )
            .await
    });
    timeout(Duration::from_secs(5), wait_cleanup).await??;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    let mut status = Box::pin(client.status());
    assert!(
        timeout(Duration::from_millis(30), &mut status)
            .await
            .is_err()
    );
    release_cleanup.send(())?;
    let snap = timeout(Duration::from_secs(5), status).await??;
    assert_eq!(snap.head_entry_id, Some(parent));
    assert!(cleaned.load(std::sync::atomic::Ordering::SeqCst));
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn forget_restore_works_in_plan_mode_and_is_blocked_in_read_only_mode() -> TestResult {
    use medal_core::snapshots::{RestoreProgress, SnapshotStore};
    use medal_store::snapshots::WorkspaceSnapshots;
    let ws = tempdir()?;
    let dir = tempdir()?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        single_tool_step("t1", "write_file", &json!({"path":"a","content":"one"}))?,
        text_step("done"),
    ]));
    let start = || launch(ws.path(), dir.path(), provider.clone());
    let mut client = Client::new_session(start()?).await?;
    turn(&mut client, Some(ApprovalDecision::ApproveOnce)).await?;
    let sid = client.handle().session_id();
    let head = client.status().await?.head_entry_id.ok_or("missing head")?;
    let snapshots = WorkspaceSnapshots::new(Some(dir.path().to_owned()));
    let checkpoint = RestoreProgress {
        head,
        from: 1,
        index: None,
        target: None,
        plan: [1; 32],
        next: 0,
        total: 1,
    };
    snapshots.save_restore(sid, Some(&checkpoint))?;

    // Plan mode blocks file restore, but allows forgetting only the checkpoint.
    client.set_policy_mode(PolicyMode::Plan).await?;
    assert!(client.restore(1, None).await.is_err());
    client.forget_restore().await?;
    assert!(snapshots.pending_restore(sid)?.is_none());
    client.shutdown().await;

    // Read-only mode blocks forgetting the checkpoint as well.
    snapshots.save_restore(sid, Some(&checkpoint))?;
    let mut ro = start()?;
    ro.config.read_only = true;
    ro.config.policy_mode = PolicyMode::Plan;
    let mut client = Client::resume(ro, sid).await?;
    let err = client.forget_restore().await.unwrap_err();
    assert!(err.to_string().contains("read-only"), "{err}");
    assert_eq!(snapshots.pending_restore(sid)?, Some(checkpoint));
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn branch_sync_restores_live_settings_without_extra_history() -> TestResult {
    for restore_effort in [true, false] {
        let ws = tempdir()?;
        let dir = tempdir()?;
        let provider = Arc::new(ScriptedProvider::new(vec![
            text_step("before"),
            text_step("after"),
        ]));
        let mut options = launch(ws.path(), dir.path(), provider)?;
        options.config.resume.restore_effort = restore_effort;
        options.config.resume.restore_mode = true;
        options.config.thinking =
            medal_core::ThinkingConfig::adaptive(medal_protocol::ReasoningEffort::Medium);
        let mut client = Client::new_session(options).await?;
        let initial = client.branch_state().await?;
        assert_eq!(turn(&mut client, None).await?.0, "before");
        let point = client.handle().rewind_points().await?.remove(0);
        client.set_policy_mode(PolicyMode::Plan).await?;
        client
            .set_thinking(medal_core::ThinkingConfig::disabled())
            .await?;
        let store = JsonlSessionStore::new(dir.path());
        let before = store.load_entries(&initial.session_id).await?.len();
        client.rewind(&point, false).await?;
        let state = client.branch_state().await?;
        assert_eq!(state.head_entry_id, point.parent_entry_id);
        assert_eq!(state.policy_mode, initial.policy_mode);
        if restore_effort {
            assert_eq!(state.thinking, initial.thinking);
        } else {
            assert!(!state.thinking.is_enabled());
        }
        assert_eq!(state.model, initial.model);
        assert_eq!(
            store.load_entries(&initial.session_id).await?.len(),
            before + 1
        );
        assert_eq!(turn(&mut client, None).await?.0, "after");
        client.shutdown().await;
    }
    Ok(())
}

#[tokio::test]
async fn branch_sync_respects_model_capabilities_on_resume_and_rewind() -> TestResult {
    let ws = tempdir()?;
    let dir = tempdir()?;
    let start = || {
        launch(
            ws.path(),
            dir.path(),
            Arc::new(ScriptedProvider::new(vec![])),
        )
    };
    let mut options = start()?;
    options.config.thinking =
        medal_core::ThinkingConfig::adaptive(medal_protocol::ReasoningEffort::Medium);
    let mut client = Client::new_session(options).await?;
    turn(&mut client, None).await?;
    let point = client.handle().rewind_points().await?.remove(0);
    let id = client.handle().session_id();
    client.shutdown().await;

    let mut options = start()?;
    options.config.catalog_entry.capabilities.supports_thinking = false;
    options.config.resume.restore_model = false;
    let mut resumed = Client::resume(options, id).await?;
    assert!(!resumed.branch_state().await?.thinking.is_enabled());
    resumed.rewind(&point, false).await?;
    assert!(!resumed.branch_state().await?.thinking.is_enabled());
    resumed.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn branch_sync_handles_unavailable_provider_without_retaining_stale_adapters() -> TestResult {
    use medal_bootstrap::{
        auth::AuthStore,
        branch::{self, Host},
        wiring::spawn_wired_session,
    };

    for terminal in [true, false] {
        let ws = tempdir()?;
        let dir = tempdir()?;
        let provider = Arc::new(ScriptedProvider::new(vec![]));
        let mut options = launch(ws.path(), dir.path(), provider.clone())?;
        let cfg = &mut options.config;
        cfg.model_id = "offline-branch-model".into();
        cfg.catalog_entry.model_id.clone_from(&cfg.model_id);
        cfg.catalog_entry.provider_id = "test-unknown".into();
        cfg.policy_mode = PolicyMode::Yolo;
        cfg.security.sandbox = None;
        let mut wired = spawn_wired_session(cfg, provider, None, None).await?;
        let state = wired.handle.branch_state().await?;
        // Model the client adapters immediately after the actor moves to a different branch.
        cfg.model_id = "previous-model".into();
        cfg.policy_mode = PolicyMode::Standard;
        cfg.sandbox_enabled = true;
        if terminal {
            let result = branch::sync(
                &mut wired,
                cfg,
                None,
                Host::Terminal {
                    catalog: &mut ModelCatalog::builtin(),
                    auth: &AuthStore::new(),
                    global: None,
                    project: None,
                },
            )
            .await?;
            assert_eq!(result.provider_ready, Some(false));
            assert!(
                result
                    .warnings
                    .iter()
                    .any(|warning| warning.contains("/login") && warning.contains("/model"))
            );
            assert_eq!(result.sandbox_before_yolo, Some(true));
            assert!(!cfg.sandbox_enabled);
            assert_eq!(cfg.model_id, state.model);
            assert_eq!(cfg.policy_mode, state.policy_mode);
            assert_eq!(
                wired.handle.branch_state().await?.head_entry_id,
                state.head_entry_id
            );
            wired.shutdown().await;
        } else {
            let result =
                branch::sync(&mut wired, cfg, None, Host::Native(&mut options.options)).await;
            assert!(result.is_err());
            assert!(wired.handle.branch_state().await.is_err());
        }
    }
    Ok(())
}

#[tokio::test]
async fn same_session_reload_during_approval_preserves_the_in_flight_turn() -> TestResult {
    use std::time::Duration;
    use tokio::time::timeout;

    let ws = tempdir()?;
    let dir = tempdir()?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        single_tool_step(
            "write",
            "write_file",
            &json!({"path":"approved.txt","content":"ok"}),
        )?,
        text_step("completed"),
    ]));
    let start = || launch(ws.path(), dir.path(), provider.clone());
    let mut client = Client::new_session(start()?).await?;
    let old = client.handle().clone();
    let id = old.session_id();
    timeout(Duration::from_secs(10), async {
        client.prompt("write").await?;
        let mut approved = false;
        while let Some(event) = client.events().recv().await {
            match event {
                AgentEvent::ApprovalRequested { call_id, .. } => {
                    let error = Box::pin(client.switch_session(start()?, Some(id)))
                        .await
                        .unwrap_err();
                    assert!(
                        error.to_string().contains("cannot reload a busy session"),
                        "{error}"
                    );
                    assert_eq!(client.generation(), 0);
                    assert_eq!(old.branch_state().await?.session_id, id);
                    client
                        .approve(call_id, ApprovalDecision::ApproveOnce)
                        .await?;
                    approved = true;
                }
                AgentEvent::TurnCompleted { stop_reason, .. } => {
                    assert!(approved);
                    assert_eq!(stop_reason, StopReason::EndTurn);
                    return TestResult::Ok(());
                }
                AgentEvent::Error { message, .. } => return Err(message.into()),
                _ => {}
            }
        }
        Err("event stream ended before turn completion".into())
    })
    .await??;
    assert_eq!(
        std::fs::read_to_string(ws.path().join("approved.txt"))?,
        "ok"
    );
    client.switch_session(start()?, Some(id)).await?;
    assert_eq!(client.generation(), 1);
    assert!(old.status().await.is_err());
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn runtime_updates_reject_while_busy_without_mutating_active_session() -> TestResult {
    use std::time::Duration;
    use tokio::time::timeout;

    let ws = tempdir()?;
    let dir = tempdir()?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        single_tool_step(
            "busy-write",
            "write_file",
            &json!({"path":"busy.txt","content":"kept"}),
        )?,
        text_step("finished"),
    ]));
    let mut cfg_launch = launch(ws.path(), dir.path(), provider)?;
    let mut auth = medal_bootstrap::auth::AuthStore::new();
    auth.insert(
        "openai",
        medal_bootstrap::auth::StoredCredential::ApiKey {
            key: "offline-test-key".into(),
            base_url: None,
            protocol: None,
        },
    );
    cfg_launch.options.auth_store = Some(auth);
    let mut client = Client::new_session(cfg_launch).await?;
    let initial_model = client.branch_state().await?.model;

    timeout(Duration::from_secs(10), async {
        client.prompt("write").await?;
        let mut approved = false;
        while let Some(event) = client.events().recv().await {
            match event {
                AgentEvent::ApprovalRequested { call_id, .. } => {
                    assert!(
                        Box::pin(client.set_policy_mode(PolicyMode::Yolo))
                            .await
                            .is_err()
                    );
                    assert!(
                        Box::pin(client.switch_model("gpt-6.3-astra"))
                            .await
                            .is_err()
                    );
                    let state = client.branch_state().await?;
                    assert_eq!(state.policy_mode, PolicyMode::Standard);
                    assert_eq!(state.model, initial_model);
                    client
                        .approve(call_id, ApprovalDecision::ApproveOnce)
                        .await?;
                    approved = true;
                }
                AgentEvent::TurnCompleted { stop_reason, .. } => {
                    assert!(approved);
                    assert_eq!(stop_reason, StopReason::EndTurn);
                    return TestResult::Ok(());
                }
                AgentEvent::Error { message, .. } => return Err(message.into()),
                _ => {}
            }
        }
        Err("event stream ended before turn completion".into())
    })
    .await??;
    assert_eq!(std::fs::read_to_string(ws.path().join("busy.txt"))?, "kept");
    assert!(matches!(
        client.set_policy_mode(PolicyMode::Yolo).await?,
        AgentEvent::PolicyModeChanged {
            previous: PolicyMode::Standard,
            current: PolicyMode::Yolo,
        }
    ));
    client.switch_model("gpt-6.3-astra").await?;
    let after = client.branch_state().await?;
    assert_eq!(after.policy_mode, PolicyMode::Yolo);
    assert_eq!(after.model, "gpt-6.3-astra");
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn yolo_transition_updates_sandbox_and_default_prompt_in_one_commit() -> TestResult {
    let ws = tempdir()?;
    let dir = tempdir()?;
    let opts = LaunchOptions {
        mode: Some(PolicyMode::Standard),
        model: Some("claude-sonnet-5-6".into()),
        session_dir: Some(dir.path().into()),
        no_skills: true,
        no_memory: true,
        ..LaunchOptions::new(ws.path())
    };
    let cfg = resolve_config(&opts, None, None, &ModelCatalog::builtin(), false, |_| None)?;
    if medal_bootstrap::wiring::build_sandbox_with_spill(&cfg, None).is_err() {
        return Ok(());
    }
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_step("one"),
        text_step("two"),
        text_step("three"),
    ]));
    let mut cfg_launch = Launch::new(cfg);
    cfg_launch.provider = Some(Arc::clone(&provider) as Arc<dyn ModelProvider>);
    cfg_launch.options.interactive = true;
    let mut client = Client::new_session(cfg_launch).await?;

    assert_eq!(turn(&mut client, None).await?.0, "one");
    client.set_policy_mode(PolicyMode::Yolo).await?;
    assert_eq!(turn(&mut client, None).await?.0, "two");
    client.set_policy_mode(PolicyMode::Standard).await?;
    assert_eq!(turn(&mut client, None).await?.0, "three");

    let prompts = provider.prompts().await;
    assert_eq!(prompts.len(), 3);
    assert!(
        prompts[0].contains("sandbox: enabled"),
        "turn 1 prompt: {}",
        prompts[0]
    );
    assert!(
        prompts[1].contains("sandbox: disabled"),
        "turn 2 prompt: {}",
        prompts[1]
    );
    assert!(
        prompts[2].contains("sandbox: enabled"),
        "turn 3 prompt: {}",
        prompts[2]
    );
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn reload_config_trusts_project_clamps_yolo_and_detects_tampering() -> TestResult {
    let ws = tempdir()?;
    let home = tempdir()?;
    let dir = tempdir()?;
    std::fs::write(
        ws.path().join(".medal.toml"),
        "policy_mode = \"yolo\"\nmax_turn_steps = 7\nstrict_read_before_edit = false\n",
    )?;
    std::fs::write(ws.path().join("MEDAL.md"), "native memory v1")?;
    let skill_dir = ws.path().join(".medal/skills/alpha");
    std::fs::create_dir_all(&skill_dir)?;
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\ndescription: alpha skill\n---\nAlpha body.",
    )?;

    let opts = LaunchOptions {
        no_sandbox: true,
        mode: None,
        model: Some("claude-sonnet-5-6".into()),
        session_dir: Some(dir.path().into()),
        ..LaunchOptions::new(ws.path())
    };
    let mut cfg = resolve_config(&opts, None, None, &ModelCatalog::builtin(), false, |_| None)?;
    cfg.medal_home = home.path().to_path_buf();
    cfg.cache_path = home.path().join("cache/models.dev.json");
    medal_bootstrap::prompt::refresh_context(&mut cfg);
    let provider = Arc::new(ScriptedProvider::new(vec![text_step("ok")]));
    let mut cfg_launch = Launch::new(cfg);
    cfg_launch.provider = Some(Arc::clone(&provider) as Arc<dyn ModelProvider>);
    cfg_launch.options.interactive = true;

    let mut client = Client::new_session(cfg_launch).await?;
    assert!(!client.host().config().trust_project_config);
    let baseline_skills = client.host().config().skills.len();

    // Trusting `.medal.toml` clamps unconfirmed YOLO to Standard, keeps the warning,
    // persists trust only after commit, and loads memory + skills into the live prompt.
    let report = client.reload_config(Some(true)).await?;
    assert!(report.trust_project);
    assert_eq!(report.memory_files, 1);
    assert_eq!(report.skills, baseline_skills);
    assert!(
        client
            .host()
            .config()
            .skills
            .iter()
            .any(|s| s.name == "alpha")
    );
    assert!(
        report.warnings.iter().any(|w| w.contains("yolo")),
        "expected yolo clamp warning, got: {:?}",
        report.warnings
    );
    assert_eq!(
        client.branch_state().await?.policy_mode,
        PolicyMode::Standard
    );
    assert_eq!(client.host().config().max_turn_steps, Some(7));
    assert!(!client.host().config().strict_read_before_edit);
    assert!(home.path().join("trusted_projects.json").is_file());

    assert_eq!(turn(&mut client, None).await?.0, "ok");
    let prompts = provider.prompts().await;
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("native memory v1"));
    assert!(prompts[0].contains("alpha"));

    // Tampering with `.medal.toml` after trust fails closed on reload_config(None).
    std::fs::write(ws.path().join(".medal.toml"), "max_turn_steps = 2\n")?;
    let tampered = client.reload_config(None).await?;
    assert!(!tampered.trust_project);
    assert!(!client.host().config().trust_project_config);
    assert_eq!(client.host().config().max_turn_steps, None);
    assert!(client.host().config().strict_read_before_edit);

    // Explicitly trusting malformed TOML fails without mutating live settings.
    std::fs::write(
        ws.path().join(".medal.toml"),
        "max_turn_steps = [unclosed\n",
    )?;
    assert!(client.reload_config(Some(true)).await.is_err());
    assert!(!client.host().config().trust_project_config);

    // Re-trusting valid config and explicitly revoking trust drops project overrides.
    std::fs::write(ws.path().join(".medal.toml"), "max_turn_steps = 9\n")?;
    assert!(client.reload_config(Some(true)).await?.trust_project);
    assert_eq!(client.host().config().max_turn_steps, Some(9));
    let revoked = client.reload_config(Some(false)).await?;
    assert!(!revoked.trust_project);
    assert!(!client.host().config().trust_project_config);
    assert_eq!(client.host().config().max_turn_steps, None);

    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn refresh_context_updates_memory_and_skills_live_and_rejects_while_busy() -> TestResult {
    use std::time::Duration;
    use tokio::time::timeout;

    let ws = tempdir()?;
    let home = tempdir()?;
    let dir = tempdir()?;
    let opts = LaunchOptions {
        no_sandbox: true,
        mode: Some(PolicyMode::Standard),
        model: Some("claude-sonnet-5-6".into()),
        session_dir: Some(dir.path().into()),
        ..LaunchOptions::new(ws.path())
    };
    let mut cfg = resolve_config(&opts, None, None, &ModelCatalog::builtin(), false, |_| None)?;
    cfg.medal_home = home.path().to_path_buf();
    cfg.cache_path = home.path().join("cache/models.dev.json");
    medal_bootstrap::prompt::refresh_context(&mut cfg);
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_step("turn-1"),
        text_step("turn-2"),
        single_tool_step(
            "ctx-busy",
            "write_file",
            &json!({"path":"ctx.txt","content":"ok"}),
        )?,
        text_step("turn-3"),
    ]));
    let mut cfg_launch = Launch::new(cfg);
    cfg_launch.provider = Some(Arc::clone(&provider) as Arc<dyn ModelProvider>);
    cfg_launch.options.interactive = true;

    let mut client = Client::new_session(cfg_launch).await?;
    let baseline_skills = client.host().config().skills.len();

    // 1. Memory-only refresh uses the prompt-only path.
    std::fs::write(ws.path().join("MEDAL.md"), "fresh memory note")?;
    let mem = client.refresh_context().await?;
    assert!(mem.applied_live);
    assert_eq!(mem.memory_files, 1);
    assert_eq!(mem.skills, baseline_skills);
    assert_eq!(turn(&mut client, None).await?.0, "turn-1");

    // 2. Adding a skill stages and commits tools + prompt together.
    let beta = ws.path().join(".medal/skills/beta");
    std::fs::create_dir_all(&beta)?;
    std::fs::write(
        beta.join("SKILL.md"),
        "---\ndescription: beta skill\n---\nBeta body.",
    )?;
    let with_skill = client.refresh_context().await?;
    assert!(with_skill.applied_live);
    assert_eq!(with_skill.skills, baseline_skills + 1);
    assert_eq!(turn(&mut client, None).await?.0, "turn-2");

    // 3. Context refresh during an in-flight approval is rejected without mutating live config.
    let gamma = ws.path().join(".medal/skills/gamma");
    std::fs::create_dir_all(&gamma)?;
    std::fs::write(
        gamma.join("SKILL.md"),
        "---\ndescription: gamma skill\n---\nGamma body.",
    )?;
    timeout(Duration::from_secs(10), async {
        client.prompt("write").await?;
        let mut approved = false;
        while let Some(event) = client.events().recv().await {
            match event {
                AgentEvent::ApprovalRequested { call_id, .. } => {
                    assert!(Box::pin(client.refresh_context()).await.is_err());
                    assert_eq!(client.host().config().skills.len(), baseline_skills + 1);
                    client
                        .approve(call_id, ApprovalDecision::ApproveOnce)
                        .await?;
                    approved = true;
                }
                AgentEvent::TurnCompleted { stop_reason, .. } => {
                    assert!(approved);
                    assert_eq!(stop_reason, StopReason::EndTurn);
                    return TestResult::Ok(());
                }
                AgentEvent::Error { message, .. } => return Err(message.into()),
                _ => {}
            }
        }
        Err("event stream ended before turn completion".into())
    })
    .await??;

    // 4. Once idle, context refresh succeeds and picks up gamma.
    let after = client.refresh_context().await?;
    assert_eq!(after.skills, baseline_skills + 2);

    let prompts = provider.prompts().await;
    assert!(prompts[0].contains("fresh memory note"));
    assert!(!prompts[0].contains("beta"));
    assert!(prompts[1].contains("beta"));
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn busy_session_rejects_rule_and_credential_edits_without_publishing() -> TestResult {
    use std::time::Duration;
    use tokio::time::timeout;

    let ws = tempdir()?;
    let home = tempdir()?;
    let dir = tempdir()?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        single_tool_step(
            "perm-busy",
            "write_file",
            &json!({"path":"perm.txt","content":"ok"}),
        )?,
        text_step("done"),
    ]));
    let mut cfg_launch = launch(ws.path(), dir.path(), provider)?;
    cfg_launch.config.medal_home = home.path().to_owned();
    cfg_launch.config.cache_path = home.path().join("cache/models.dev.json");
    let mut client = Client::new_session(cfg_launch).await?;
    let rule = medal_core::PolicyRule {
        id: "allow-read".into(),
        tool_pattern: Some("read_file".into()),
        capability: None,
        action: medal_core::PolicyAction::Allow,
        hard_deny: false,
        reason: Some("allow workspace reads".into()),
    };
    client.add_permission_rule(rule.clone()).await?;
    assert_eq!(client.host().config().policy_rules.len(), 1);
    let saved = medal_bootstrap::config::load_toml_file(&home.path().join("config.toml"))?
        .ok_or("config.toml missing")?;
    assert_eq!(saved.policy_rules.len(), 1);

    let auth_path = home.path().join("auth.json");
    let auth_before = br#"{"version":1,"providers":{"openai":{"type":"api_key","key":"offline"}}}"#;
    std::fs::write(&auth_path, auth_before)?;
    let config_before = std::fs::read(home.path().join("config.toml"))?;
    // Rejecting a rule edit while busy must not persist to config.toml.
    timeout(Duration::from_secs(10), async {
        client.prompt("write").await?;
        let mut approved = false;
        while let Some(event) = client.events().recv().await {
            match event {
                AgentEvent::ApprovalRequested { call_id, .. } => {
                    assert!(
                        Box::pin(client.add_permission_rule(rule.clone()))
                            .await
                            .is_err()
                    );
                    let update = medal_bootstrap::accounts::ProviderAuthUpdate {
                        provider_id: "offline-gateway".into(),
                        api_key: Some("candidate-key".into()),
                        base_url: Some("https://example.invalid/v1".into()),
                        protocol: None,
                        default_model: Some("offline-model".into()),
                        is_custom: true,
                    };
                    assert!(Box::pin(client.save_provider_auth(update)).await.is_err());
                    assert!(
                        Box::pin(client.remove_provider_auth("openai"))
                            .await
                            .is_err()
                    );
                    assert_eq!(std::fs::read(&auth_path)?, auth_before);
                    assert_eq!(
                        std::fs::read(home.path().join("config.toml"))?,
                        config_before
                    );
                    assert_eq!(client.host().config().policy_rules.len(), 1);
                    assert_eq!(client.branch_state().await?.model, "claude-sonnet-5-6");
                    client
                        .approve(call_id, ApprovalDecision::ApproveOnce)
                        .await?;
                    approved = true;
                }
                AgentEvent::TurnCompleted { stop_reason, .. } => {
                    assert!(approved);
                    assert_eq!(stop_reason, StopReason::EndTurn);
                    return TestResult::Ok(());
                }
                AgentEvent::Error { message, .. } => return Err(message.into()),
                _ => {}
            }
        }
        Err("event stream ended before turn completion".into())
    })
    .await??;
    let still_one = medal_bootstrap::config::load_toml_file(&home.path().join("config.toml"))?
        .ok_or("config.toml missing")?;
    assert_eq!(still_one.policy_rules.len(), 1);

    client.remove_permission_rule("1").await?;
    assert_eq!(client.host().config().policy_rules.len(), 0);
    let cleared = medal_bootstrap::config::load_toml_file(&home.path().join("config.toml"))?
        .ok_or("config.toml missing")?;
    assert_eq!(cleared.policy_rules.len(), 0);
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn sandbox_policy_updates_enforce_storage_confinement_and_reset() -> TestResult {
    use medal_app::sandbox::SandboxPolicyUpdate;

    let ws = tempdir()?;
    let home = tempdir()?;
    let dir = tempdir()?;
    let extra = tempdir()?;
    let opts = LaunchOptions {
        no_sandbox: true,
        mode: Some(PolicyMode::Standard),
        model: Some("claude-sonnet-5-6".into()),
        session_dir: Some(dir.path().into()),
        no_skills: true,
        no_memory: true,
        ..LaunchOptions::new(ws.path())
    };
    let mut cfg = resolve_config(&opts, None, None, &ModelCatalog::builtin(), false, |_| None)?;
    cfg.medal_home = home.path().to_path_buf();
    cfg.cache_path = home.path().join("cache/models.dev.json");
    let mut cfg_launch = Launch::new(cfg);
    cfg_launch.provider = Some(Arc::new(ScriptedProvider::new(vec![])));
    cfg_launch.options.interactive = true;

    let mut client = Client::new_session(cfg_launch).await?;
    client
        .update_sandbox_policy(SandboxPolicyUpdate::SetGitWrite(true))
        .await?;
    assert!(client.host().config().sandbox_prefs.allow_git_write);

    // Allowing writes to the session storage directory must be refused.
    assert!(
        client
            .update_sandbox_policy(SandboxPolicyUpdate::AllowWrite(dir.path().to_path_buf()))
            .await
            .is_err()
    );
    client
        .update_sandbox_policy(SandboxPolicyUpdate::AllowRead(extra.path().to_path_buf()))
        .await?;
    assert_eq!(
        client.host().config().sandbox_prefs.allow_read_paths.len(),
        1
    );

    client
        .update_sandbox_policy(SandboxPolicyUpdate::Reset)
        .await?;
    assert!(!client.host().config().sandbox_prefs.allow_git_write);
    assert_eq!(
        client.host().config().sandbox_prefs.allow_read_paths.len(),
        0
    );
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn provider_auth_save_and_remove_persist_and_evict_revoked_key() -> TestResult {
    use medal_bootstrap::accounts::ProviderAuthUpdate;

    let ws = tempdir()?;
    let home = tempdir()?;
    let dir = tempdir()?;
    let opts = LaunchOptions {
        no_sandbox: true,
        mode: Some(PolicyMode::Standard),
        model: Some("claude-sonnet-5-6".into()),
        session_dir: Some(dir.path().into()),
        no_skills: true,
        no_memory: true,
        ..LaunchOptions::new(ws.path())
    };
    let mut cfg = resolve_config(&opts, None, None, &ModelCatalog::builtin(), false, |_| None)?;
    cfg.medal_home = home.path().to_path_buf();
    cfg.cache_path = home.path().join("cache/models.dev.json");
    let mut cfg_launch = Launch::new(cfg);
    cfg_launch.provider = Some(Arc::new(ScriptedProvider::new(vec![])));
    cfg_launch.options.interactive = true;

    let mut client = Client::new_session(cfg_launch).await?;

    // Save OpenAI credentials with a default model -> writes auth.json, switches live model,
    // and persists provider/model defaults.
    client
        .save_provider_auth(ProviderAuthUpdate {
            provider_id: "openai".into(),
            api_key: Some("offline-test-key".into()),
            base_url: Some("https://example.invalid/v1".into()),
            protocol: None,
            default_model: Some("gpt-6.3-astra".into()),
            is_custom: false,
        })
        .await?;
    assert_eq!(client.branch_state().await?.model, "gpt-6.3-astra");
    assert!(client.host().provider_ready());
    let auth_path = medal_bootstrap::auth::default_auth_path(home.path());
    let (loaded_auth, err) = medal_bootstrap::auth::load_auth_store_lenient(&auth_path);
    assert!(err.is_none());
    assert!(loaded_auth.get("openai").is_some());

    // Malformed auth.json blocks further edits without overwriting it.
    std::fs::write(&auth_path, "{broken json")?;
    assert!(
        client
            .save_provider_auth(ProviderAuthUpdate {
                provider_id: "deepseek".into(),
                api_key: Some("k".into()),
                base_url: None,
                protocol: None,
                default_model: None,
                is_custom: false,
            })
            .await
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(&auth_path)?, "{broken json");

    // Restore valid auth.json and remove the active provider -> immediately evicts revoked key.
    medal_bootstrap::auth::save_auth_store(&auth_path, &loaded_auth)?;
    assert!(client.remove_provider_auth("openai").await?);
    assert!(!client.host().provider_ready());
    let (after_auth, err) = medal_bootstrap::auth::load_auth_store_lenient(&auth_path);
    assert!(err.is_none());
    assert!(after_auth.get("openai").is_none());

    // Subsequent prompt must fail with missing credentials rather than using the deleted key.
    let err = turn(&mut client, None).await.unwrap_err();
    assert!(
        err.to_string().to_ascii_lowercase().contains("key")
            || err.to_string().to_ascii_lowercase().contains("login")
            || err.to_string().to_ascii_lowercase().contains("configured"),
        "unexpected error after auth removal: {err}"
    );
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn stale_credential_edit_restores_config_and_preserves_other_writer() -> TestResult {
    use medal_bootstrap::{
        auth::{AuthEdit, AuthStore, StoredCredential, save_auth_store},
        config::{FileConfig, stage_config_field},
    };
    use medal_core::LiveSetting;
    let ws = tempdir()?;
    let dir = tempdir()?;
    let launch = launch(
        ws.path(),
        dir.path(),
        Arc::new(ScriptedProvider::new(vec![])),
    )?;
    let mut client = Client::new_session(launch).await?;
    assert!(client.configuration().is_some());
    assert!(client.credentials().is_some());
    let path = ws.path().join("config.toml");
    let original = "# keep this comment\nmax_tokens = 2048\n";
    std::fs::write(&path, original)?;
    let target = FileConfig {
        max_tokens: Some(4096),
        ..FileConfig::default()
    };
    let (_, config) = stage_config_field(&path, "max_tokens", None, &target)?;
    let auth_path = ws.path().join("auth.json");
    let (auth, snapshot) = AuthEdit::load(&auth_path)?;
    let write = config.then(snapshot.prepare(&auth)?);
    let mut winner = AuthStore::new();
    winner.insert(
        "openai",
        StoredCredential::ApiKey {
            key: "concurrent-key".into(),
            base_url: None,
            protocol: None,
        },
    );
    save_auth_store(&auth_path, &winner)?;
    let before = client.snapshot().await?;
    let err = client
        .handle()
        .apply_setting_with_write(LiveSetting::PolicyMode(PolicyMode::Plan), Some(write))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("auth.json changed"));
    assert!(!err.to_string().contains("concurrent-key"));
    assert_eq!(std::fs::read_to_string(&path)?, original);
    assert_eq!(
        medal_bootstrap::auth::load_auth_store_lenient(&auth_path).0,
        winner
    );
    let after = client.snapshot().await?;
    assert_eq!(after.head_entry_id, before.head_entry_id);
    assert_eq!(after.policy_mode, before.policy_mode);
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn native_client_recovers_live_changes_and_requires_reload_after_lost_prompt_ack()
-> TestResult {
    let ws = tempdir()?;
    let dir = tempdir()?;
    let home = tempdir()?;
    let mut start = launch(
        ws.path(),
        dir.path(),
        Arc::new(ScriptedProvider::new(vec![])),
    )?;
    start.config.medal_home = home.path().into();
    start.config.cache_path = home.path().join("cache.json");
    let mut client = Client::new_session(start).await?;
    let handle = client.handle().clone();
    let mut request = Box::pin(client.set_policy_mode(PolicyMode::Plan));
    assert!(futures::poll!(&mut request).is_pending());
    handle.ordered_runtime_state().await?;
    assert!(futures::poll!(&mut request).is_pending());
    assert_eq!(handle.policy_mode().await?, PolicyMode::Plan);
    drop(request);
    client
        .set_thinking(medal_core::ThinkingConfig::disabled())
        .await?;
    assert_eq!(client.host().config().policy_mode, PolicyMode::Plan);

    let before = client.runtime_state().revision;
    let mut refresh = Box::pin(client.refresh_context());
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while handle.runtime_state().revision == before {
            assert!(futures::poll!(&mut refresh).is_pending());
            handle.policy_mode().await?;
        }
        TestResult::Ok(())
    })
    .await??;
    drop(refresh);
    let err = client
        .set_policy_mode(PolicyMode::Standard)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("without acknowledgement"));
    assert_eq!(client.runtime_state().policy_mode, PolicyMode::Plan);
    client.reload_config(None).await?;
    client.set_policy_mode(PolicyMode::Standard).await?;
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn lost_provider_ack_reloads_committed_target_and_does_not_revive_revoked_credentials()
-> TestResult {
    use medal_bootstrap::accounts::ProviderAuthUpdate;
    let ws = tempdir()?;
    let dir = tempdir()?;
    let home = tempdir()?;
    let mut start = launch(
        ws.path(),
        dir.path(),
        Arc::new(ScriptedProvider::new(vec![])),
    )?;
    start.config.medal_home = home.path().into();
    start.config.cache_path = home.path().join("cache.json");
    let mut client = Client::new_session(start).await?;
    let handle = client.handle().clone();
    let mut save = Box::pin(client.save_provider_auth(ProviderAuthUpdate {
        provider_id: "openai".into(),
        api_key: Some("offline-test-key".into()),
        base_url: Some("https://example.invalid/v1".into()),
        protocol: None,
        default_model: Some("gpt-6.3-astra".into()),
        is_custom: false,
    }));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while handle.ordered_runtime_state().await?.provider_generation == 0 {
            assert!(futures::poll!(&mut save).is_pending());
        }
        TestResult::Ok(())
    })
    .await??;
    drop(save);
    client.reload_config(None).await?;
    assert_eq!(client.branch_state().await?.model, "gpt-6.3-astra");
    assert_eq!(client.host().config().catalog_entry.provider_id, "openai");
    assert!(client.host().provider_ready());
    let before = client.runtime_state().provider_generation;
    let mut revoke = Box::pin(client.remove_provider_auth("openai"));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while handle.ordered_runtime_state().await?.provider_generation == before {
            assert!(futures::poll!(&mut revoke).is_pending());
        }
        TestResult::Ok(())
    })
    .await??;
    drop(revoke);
    assert!(client.set_policy_mode(PolicyMode::Plan).await.is_err());
    client.reload_config(None).await?;
    assert!(!client.host().provider_ready());
    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn allow_unconfigured_cold_start_and_credential_recovery() -> TestResult {
    use medal_bootstrap::{
        accounts::ProviderAuthUpdate,
        auth::{AuthStore, StoredCredential, default_auth_path, save_auth_store},
    };

    let ws = tempdir()?;
    let home = tempdir()?;
    let dir = tempdir()?;
    let opts = LaunchOptions {
        no_sandbox: true,
        mode: Some(PolicyMode::Standard),
        model: Some("claude-sonnet-5-6".into()),
        session_dir: Some(dir.path().into()),
        no_skills: true,
        no_memory: true,
        ..LaunchOptions::new(ws.path())
    };
    let mut cfg = resolve_config(&opts, None, None, &ModelCatalog::builtin(), false, |_| None)?;
    cfg.medal_home = home.path().to_path_buf();
    cfg.cache_path = home.path().join("cache/models.dev.json");

    // Default Launch::new keeps strict startup and rejects missing credentials.
    let strict = Launch::new(cfg.clone());
    assert!(!strict.allow_unconfigured);
    assert!(Client::new_session(strict).await.is_err());

    // Opting into allow_unconfigured installs UnconfiguredProvider without failing startup.
    let mut unconfigured = Launch::new(cfg);
    unconfigured.allow_unconfigured = true;
    unconfigured.options.interactive = true;
    unconfigured.options.catalog = Some(ModelCatalog::builtin());
    unconfigured.options.auth_store = Some(AuthStore::new());
    let mut client = Client::new_session(unconfigured).await?;
    assert!(!client.host().provider_ready());
    assert!(client.host().catalog().is_some());
    assert!(client.host().auth_store().is_some());
    assert!(!client.host().sandbox_enabled());
    assert_eq!(
        client.host().workspace_root(),
        client.host().config().workspace_root.as_path()
    );

    // Prompting while unconfigured fails cleanly rather than panicking.
    let err = turn(&mut client, None).await.unwrap_err();
    let lowered = err.to_string().to_ascii_lowercase();
    assert!(
        lowered.contains("key") || lowered.contains("login") || lowered.contains("configured"),
        "unexpected unconfigured prompt error: {err}"
    );

    // Recovery via save_provider_auth installs a real provider and marks provider_ready() true.
    client
        .save_provider_auth(ProviderAuthUpdate {
            provider_id: "offline-gateway".into(),
            api_key: Some("offline-test-key".into()),
            base_url: Some("https://example.invalid/v1".into()),
            protocol: None,
            default_model: Some("offline-model".into()),
            is_custom: true,
        })
        .await?;
    assert!(client.host().provider_ready());
    assert_eq!(client.branch_state().await?.model, "offline-model");
    assert!(
        client
            .host()
            .auth_store()
            .and_then(|store| store.get("offline-gateway"))
            .is_some()
    );

    // Removing credentials degrades cleanly back to UnconfiguredProvider; reload_config succeeds
    // while unconfigured and also recovers once credentials reappear on disk.
    assert!(client.remove_provider_auth("offline-gateway").await?);
    assert!(!client.host().provider_ready());
    client.reload_config(None).await?;
    assert!(!client.host().provider_ready());

    let mut disk_auth = AuthStore::new();
    disk_auth.insert(
        "offline-gateway",
        StoredCredential::ApiKey {
            key: "reloaded-offline-key".into(),
            base_url: Some("https://example.invalid/v1".into()),
            protocol: None,
        },
    );
    save_auth_store(&default_auth_path(home.path()), &disk_auth)?;
    client.reload_config(None).await?;
    assert!(client.host().provider_ready());
    client.shutdown().await;
    Ok(())
}

struct RecordingProvider {
    queue: Mutex<VecDeque<Vec<Result<ModelStreamEvent, ProviderError>>>>,
    requests: Mutex<Vec<Vec<medal_protocol::Message>>>,
}

#[async_trait]
impl ModelProvider for RecordingProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::claude_5_6()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        self.requests.lock().await.push(request.messages);
        let events = self.queue.lock().await.pop_front().unwrap_or_else(|| {
            vec![
                Ok(ModelStreamEvent::TextDelta("summary".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]
        });
        Ok(Box::pin(stream::iter(events)))
    }
}

fn messages_have_text_and_png(msgs: &[medal_protocol::Message], needle: &str, b64: &str) -> bool {
    use medal_protocol::{ContentBlock, MediaSource};
    msgs.iter().any(|m| {
        let has_text = m
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Text { text } if text == needle));
        let has_img = m.content.iter().any(|b| {
            matches!(
                b,
                ContentBlock::Image {
                    media_type,
                    source: MediaSource::Base64 { data },
                    ..
                } if media_type == "image/png" && data == b64
            )
        });
        has_text && has_img
    })
}

#[tokio::test]
async fn multimodal_prompt_blocks_steer_blocks_and_session_wrappers() -> TestResult {
    use medal_protocol::ContentBlock;
    use std::time::Duration;
    use tokio::time::timeout;

    let ws = tempdir()?;
    let dir = tempdir()?;
    let provider = Arc::new(RecordingProvider {
        queue: Mutex::new(
            vec![
                single_tool_step(
                    "steer-write",
                    "write_file",
                    &json!({"path": "mm.txt", "content": "ok"}),
                )?,
                text_step("steered-response"),
                text_step("compacted-summary"),
            ]
            .into(),
        ),
        requests: Mutex::new(Vec::new()),
    });
    let mut client = Client::new_session(launch(ws.path(), dir.path(), provider.clone())?).await?;

    let initial_blocks = vec![
        ContentBlock::text("inspect initial screenshot"),
        ContentBlock::image_base64("image/png", "aW1nMQ=="),
    ];
    let steer_blocks = vec![
        ContentBlock::text("follow-up steer image"),
        ContentBlock::image_base64("image/png", "aW1nMg=="),
    ];

    client.prompt_blocks(initial_blocks).await?;
    let mut output = String::new();
    let mut steered = false;
    timeout(Duration::from_secs(10), async {
        while let Some(event) = client.events().recv().await {
            match event {
                AgentEvent::ModelTextDelta { delta, .. } => output.push_str(&delta),
                AgentEvent::ApprovalRequested { call_id, .. } => {
                    client.steer_blocks(steer_blocks.clone()).await?;
                    client
                        .approve(call_id, ApprovalDecision::ApproveForSession)
                        .await?;
                    steered = true;
                }
                AgentEvent::TurnCompleted { stop_reason, .. } => {
                    assert_eq!(stop_reason, StopReason::EndTurn);
                    return TestResult::Ok(());
                }
                AgentEvent::Error { message, .. } => return Err(message.into()),
                _ => {}
            }
        }
        Err("event stream ended before turn completion".into())
    })
    .await??;

    assert!(steered);
    assert_eq!(output, "steered-response");

    let recorded = provider.requests.lock().await.clone();
    assert_eq!(recorded.len(), 2);
    assert!(messages_have_text_and_png(
        &recorded[0],
        "inspect initial screenshot",
        "aW1nMQ=="
    ));
    assert!(messages_have_text_and_png(
        &recorded[1],
        "follow-up steer image",
        "aW1nMg=="
    ));

    // Exercise the remaining AppSession convenience wrappers.
    assert_eq!(client.clear_approvals().await?, 1);
    assert_eq!(
        client.rename("Multimodal Session").await?.as_deref(),
        Some("Multimodal Session")
    );
    let branch = client.active_branch().await?;
    assert!(branch.len() >= 3);
    let root = branch[0].id;

    let compacted = client.compact(Some("be brief".into())).await?;
    assert!(matches!(compacted, AgentEvent::ContextCompacted { .. }));

    let forked = client.fork(root).await?;
    assert_eq!(forked, root);
    assert_eq!(client.status().await?.head_entry_id, Some(root));

    client.shutdown().await;
    Ok(())
}

#[test]
fn attachments_expand_at_mentions_rejects_traversal_and_expands_multimodal() -> TestResult {
    use medal_bootstrap::attachments::expand_at_mentions;
    use medal_protocol::ContentBlock;

    let root = tempdir()?;
    let ws = root.path().join("ws");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(ws.join("src"))?;
    std::fs::create_dir_all(&outside)?;

    std::fs::write(ws.join("src/lib.rs"), "line 1\nline 2\nline 3\nline 4\n")?;
    std::fs::write(outside.join("secret.txt"), "top-secret-outside")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.join("secret.txt"), ws.join("escape_link.txt"))?;

    // Minimal valid PNG header (16x8), minimal PDF header, and minimal Jupyter notebook.
    let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR\x00\x00\x00\x10\x00\x00\x00\x08";
    std::fs::write(ws.join("shot.png"), png_bytes)?;
    std::fs::write(ws.join("paper.pdf"), b"%PDF-1.4\n(Hello PDF)\n%%EOF\n")?;
    std::fs::write(
        ws.join("demo.ipynb"),
        json!({
            "cells": [
                {"cell_type": "markdown", "source": ["# Demo Notebook\n"]},
                {"cell_type": "code", "source": ["print('hi')\n"], "outputs": []}
            ],
            "metadata": {},
            "nbformat": 4,
            "nbformat_minor": 5
        })
        .to_string(),
    )?;

    let prompt = "Check @src/lib.rs:2-3, @src, @shot.png, @paper.pdf, @demo.ipynb, \
                  ignore dev@example.com, block @../outside/secret.txt and @escape_link.txt";
    let expanded = expand_at_mentions(prompt, &ws);

    assert!(
        expanded
            .final_prompt
            .contains("<file path=\"src/lib.rs\" lines=\"2-3\">")
    );
    assert!(expanded.final_prompt.contains("   2 | line 2"));
    assert!(expanded.final_prompt.contains("   3 | line 3"));
    assert!(!expanded.final_prompt.contains("   1 | line 1"));
    assert!(expanded.final_prompt.contains("<directory path=\"src\">"));
    assert!(
        expanded
            .final_prompt
            .contains("<image path=\"shot.png\" media_type=\"image/png\" 16x8")
    );
    assert!(
        expanded
            .final_prompt
            .contains("<document path=\"paper.pdf\" media_type=\"application/pdf\"")
    );
    assert!(
        expanded
            .final_prompt
            .contains("<notebook path=\"demo.ipynb\">")
    );
    assert!(!expanded.final_prompt.contains("top-secret-outside"));
    assert!(
        expanded
            .warnings
            .iter()
            .any(|w| w.contains("blocked") && w.contains("secret.txt"))
    );
    #[cfg(unix)]
    assert!(
        expanded
            .warnings
            .iter()
            .any(|w| w.contains("blocked") && w.contains("escape_link.txt"))
    );
    assert_eq!(expanded.attachments.len(), 5);
    assert_eq!(expanded.media_blocks.len(), 2);

    let blocks = expanded.into_content_blocks();
    assert_eq!(blocks.len(), 3);
    assert!(matches!(blocks[0], ContentBlock::Text { .. }));
    assert!(matches!(
        &blocks[1],
        ContentBlock::Image { media_type, .. } if media_type == "image/png"
    ));
    assert!(matches!(
        &blocks[2],
        ContentBlock::Document { media_type, .. } if media_type == "application/pdf"
    ));
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn native_host_config_approver_custom_model_defaults_and_runtime_prefs() -> TestResult {
    use medal_bootstrap::{
        client::{ApproverTestTarget, DefaultSettingsPatch, RuntimePreferencesPatch},
        config::{CustomModelConfig, ResumeFileConfig, SandboxPolicyConfig, load_toml_file},
        reviewer::{ApprovalConfig, Fallback, Reviewer},
    };
    use medal_core::CacheTtl;
    use medal_protocol::WireProtocol;

    let ws = tempdir()?;
    let dir = tempdir()?;
    let home = tempdir()?;
    let mut start = launch(
        ws.path(),
        dir.path(),
        Arc::new(ScriptedProvider::new(vec![])),
    )?;
    start.config.medal_home = home.path().to_path_buf();
    start.config.cache_path = home.path().join("cache/models.dev.json");
    start.config.load_skills = true;
    start.config.load_project_memory = true;
    let mut client = Client::new_session(start).await?;

    // bg_shells() and global_config() accessors work cleanly.
    assert_eq!(client.host().bg_shells().active_count().await, 0);
    assert!(client.host().global_config().is_none());

    // 1. Approval config validation & persistence.
    let bad_timeout = ApprovalConfig {
        timeout_secs: 0,
        ..ApprovalConfig::default()
    };
    assert!(
        client
            .host_mut()
            .save_approval_config(bad_timeout)
            .await
            .is_err()
    );
    let over_timeout = ApprovalConfig {
        timeout_secs: 301,
        ..ApprovalConfig::default()
    };
    assert!(
        client
            .host_mut()
            .save_approval_config(over_timeout)
            .await
            .is_err()
    );

    let mut approval = ApprovalConfig {
        provider: "human".into(),
        timeout_secs: 45,
        on_timeout: Fallback::Human,
        on_error: Fallback::Deny,
        on_escalate: Fallback::Human,
        on_restricted: Fallback::Deny,
        ..ApprovalConfig::default()
    };
    let script = r#"read -r req
id=$(printf '%s' "$req" | sed 's/.*"approval_id":"\([^"]*\)".*/\1/')
printf '{"version":1,"approval_id":"%s","decision":"approve_once","reason":"native test ok"}' "$id""#;
    approval.providers.insert(
        "local_cli".into(),
        Reviewer::Cli {
            command: std::path::PathBuf::from("sh"),
            args: vec![
                "-c".into(),
                script.into(),
                "--".into(),
                "{system_prompt}".into(),
            ],
            pass_env: Vec::new(),
            instructions_file: None,
        },
    );

    let msg = client
        .host_mut()
        .save_approval_config(approval.clone())
        .await?;
    assert!(msg.contains("human"), "{msg}");
    assert_eq!(client.host().config().approval.timeout_secs, 45);
    assert_eq!(client.host().config().approval.on_timeout, Fallback::Human);
    assert!(
        client
            .host()
            .global_config()
            .and_then(|g| g.approval.as_ref())
            .is_some_and(|a| a.providers.contains_key("local_cli"))
    );

    // Delegated active approver is rejected when sandbox is disabled.
    let mut active_without_sandbox = approval.clone();
    active_without_sandbox.provider = "local_cli".into();
    assert!(
        client
            .host_mut()
            .save_approval_config(active_without_sandbox)
            .await
            .is_err()
    );

    #[cfg(unix)]
    {
        let saved_report = client
            .host()
            .test_approver(ApproverTestTarget::Saved("local_cli".into()))
            .await?;
        assert!(saved_report.contains("native test ok"), "{saved_report}");

        let draft_report = client
            .host()
            .test_approver(ApproverTestTarget::CliDraft {
                name: "draft_cli".into(),
                command: std::path::PathBuf::from("sh"),
                args: vec![
                    "-c".into(),
                    script.into(),
                    "--".into(),
                    "{system_prompt}".into(),
                ],
                pass_env: Vec::new(),
                instructions_file: None,
            })
            .await?;
        assert!(draft_report.contains("native test ok"), "{draft_report}");
    }

    assert!(
        client
            .host_mut()
            .remove_approver_profile("local_cli")
            .await?
    );
    assert!(
        !client
            .host_mut()
            .remove_approver_profile("local_cli")
            .await?
    );
    assert!(
        !client
            .host()
            .config()
            .approval
            .providers
            .contains_key("local_cli")
    );

    // 2. Custom model upsert, catalog visibility, reload survival, and removal.
    let custom_cfg = CustomModelConfig {
        provider: Some("MyGateway".into()),
        protocol: Some(WireProtocol::OpenAiChat),
        base_url: Some("https://gw.example.invalid/v1".into()),
        context_window: Some(131_072),
        max_output_tokens: Some(8_192),
        supports_thinking: Some(true),
        preserve_reasoning_content: Some(true),
        ..CustomModelConfig::default()
    };
    let upsert_msg = client
        .host_mut()
        .upsert_custom_model("my-local-model".into(), custom_cfg)
        .await?;
    assert!(upsert_msg.contains("my-local-model"), "{upsert_msg}");
    let entry = client
        .host()
        .catalog()
        .and_then(|c| c.lookup(Some("mygateway"), "my-local-model"))
        .ok_or("custom model missing from catalog")?;
    assert_eq!(entry.capabilities.context_window, 131_072);
    assert!(entry.preserve_reasoning_content);

    // 3. Default settings persistence and validation.
    assert!(
        client
            .host_mut()
            .save_default_settings(DefaultSettingsPatch {
                effort: Some("bogus".into()),
                ..DefaultSettingsPatch::default()
            })
            .await
            .is_err()
    );
    let defaults_msg = client
        .host_mut()
        .save_default_settings(DefaultSettingsPatch {
            provider: Some("openai".into()),
            model: Some("gpt-6.3-astra".into()),
            effort: Some("high".into()),
            policy_mode: Some("auto-edit".into()),
            cache_ttl: Some(CacheTtl::Extended),
        })
        .await?;
    assert!(defaults_msg.contains("5 default setting"), "{defaults_msg}");
    assert_eq!(client.host().config().cache_ttl, CacheTtl::Extended);
    // Custom model survived reload triggered by cache_ttl.
    assert!(
        client
            .host()
            .catalog()
            .and_then(|c| c.lookup(Some("mygateway"), "my-local-model"))
            .is_some()
    );

    assert!(
        client
            .host_mut()
            .remove_custom_model("my-local-model")
            .await?
    );
    assert!(
        !client
            .host_mut()
            .remove_custom_model("my-local-model")
            .await?
    );
    assert!(
        client
            .host()
            .catalog()
            .and_then(|c| c.lookup(Some("mygateway"), "my-local-model"))
            .is_none()
    );

    // Atomic custom model rename: failed rename preserves original entry; valid rename replaces it.
    client
        .host_mut()
        .upsert_custom_model(
            "rename-src".to_owned(),
            CustomModelConfig {
                provider: Some("mygateway".to_owned()),
                context_window: Some(64_000),
                ..CustomModelConfig::default()
            },
        )
        .await?;
    assert!(
        client
            .host_mut()
            .upsert_custom_model_with_rename(
                "rename-dst".to_owned(),
                Some("rename-src"),
                CustomModelConfig {
                    base_url: Some("ftp://invalid-scheme".to_owned()),
                    ..CustomModelConfig::default()
                },
            )
            .await
            .is_err()
    );
    assert!(
        client
            .host()
            .global_config()
            .is_some_and(|g| g.models.contains_key("rename-src")),
        "failed atomic rename must preserve original custom model"
    );
    client
        .host_mut()
        .upsert_custom_model_with_rename(
            "rename-dst".to_owned(),
            Some("rename-src"),
            CustomModelConfig {
                provider: Some("mygateway".to_owned()),
                context_window: Some(128_000),
                ..CustomModelConfig::default()
            },
        )
        .await?;
    assert!(
        client.host().global_config().is_some_and(|g| {
            !g.models.contains_key("rename-src") && g.models.contains_key("rename-dst")
        }),
        "atomic rename must remove old model and persist new model"
    );
    assert!(client.host_mut().remove_custom_model("rename-dst").await?);

    // Reject persisting unsafe sandbox paths (e.g. '/') into config.toml.
    assert!(
        client
            .host_mut()
            .save_runtime_preferences(RuntimePreferencesPatch {
                sandbox_policy: Some(SandboxPolicyConfig {
                    extra_writable_paths: vec![std::path::PathBuf::from("/")],
                    ..SandboxPolicyConfig::default()
                }),
                ..RuntimePreferencesPatch::default()
            })
            .await
            .is_err()
    );

    // 4. Runtime preferences persistence + live reload.
    let prefs_msg = client
        .host_mut()
        .save_runtime_preferences(RuntimePreferencesPatch {
            load_skills: Some(false),
            load_project_memory: Some(false),
            strict_read_before_edit: Some(false),
            synthesize_on_max_steps: Some(false),
            max_tokens: Some(Some(4_096)),
            max_turn_steps: Some(Some(40)),
            max_subagent_steps: Some(Some(12)),
            max_provider_retries: Some(7),
            subagent_timeout_secs: Some(Some(180)),
            resume: Some(ResumeFileConfig {
                restore_model: Some(false),
                restore_effort: Some(true),
                restore_mode: Some(false),
                restore_bypass_modes: Some(false),
            }),
            sandbox_policy: Some(SandboxPolicyConfig {
                allow_git_write: Some(true),
                include_dev_caches: Some(false),
                scrub_secrets: Some(true),
                ..SandboxPolicyConfig::default()
            }),
        })
        .await?;
    assert!(prefs_msg.contains("reloaded"), "{prefs_msg}");
    let live = client.host().config();
    assert!(!live.load_skills);
    assert!(!live.load_project_memory);
    assert!(!live.strict_read_before_edit);
    assert!(!live.synthesize_on_max_steps);
    assert_eq!(live.max_tokens, 4_096);
    assert_eq!(live.max_turn_steps, Some(40));
    assert_eq!(live.max_subagent_steps, Some(12));
    assert_eq!(live.max_provider_retries, 7);
    assert_eq!(live.subagent_timeout_secs, Some(180));
    assert!(!live.resume.restore_model);
    assert!(!live.resume.restore_mode);
    assert!(live.sandbox_prefs.allow_git_write);
    assert!(!live.sandbox_prefs.include_dev_caches);

    // Verify TOML on disk contains all persisted keys cleanly.
    let on_disk =
        load_toml_file(&home.path().join("config.toml"))?.ok_or("expected config.toml on disk")?;
    assert_eq!(on_disk.provider.as_deref(), Some("openai"));
    assert_eq!(on_disk.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(on_disk.max_tokens, Some(4_096));
    assert_eq!(on_disk.max_provider_retries, Some(7));

    client.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn rewind_deduplicates_warnings_and_failed_runtime_prefs_rollback_atomically() -> TestResult {
    use medal_bootstrap::client::RuntimePreferencesPatch;

    let ws = tempdir()?;
    let dir = tempdir()?;
    let home = tempdir()?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_step("turn 1"),
        text_step("turn 2"),
    ]));
    let mut opts = launch(ws.path(), dir.path(), provider)?;
    opts.config.medal_home = home.path().to_path_buf();
    let config_path = home.path().join("config.toml");
    let original_toml = "max_tokens = 8192\n";
    std::fs::write(&config_path, original_toml)?;

    let mut client = Client::new_session(opts).await?;

    // 1. Repeated rewinds must not accumulate duplicate warnings.
    assert_eq!(turn(&mut client, None).await?.0, "turn 1");
    let p1 = client.handle().rewind_points().await?.remove(0);
    client.host_mut().warnings.push("shared-warning".to_owned());
    client.rewind(&p1, false).await?;
    assert_eq!(turn(&mut client, None).await?.0, "turn 2");
    let p2 = client.handle().rewind_points().await?.remove(0);
    client.rewind(&p2, false).await?;
    let mut unique = client.host().warnings.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(
        client.host().warnings.len(),
        unique.len(),
        "rewind must not accumulate duplicate warnings: {:?}",
        client.host().warnings
    );

    // 2. When `save_runtime_preferences` triggers a reload failure (invalid max_tokens = 0),
    //    `config.toml` must be atomically rolled back without leaving stray rollback temp files.
    let err = client
        .host_mut()
        .save_runtime_preferences(RuntimePreferencesPatch {
            max_tokens: Some(Some(0)),
            ..RuntimePreferencesPatch::default()
        })
        .await;
    if err.is_err() {
        let on_disk = std::fs::read_to_string(&config_path)?;
        assert_eq!(on_disk, original_toml);
        let stray: Vec<String> = std::fs::read_dir(home.path())?
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".config.toml.rollback."))
            .collect();
        assert!(stray.is_empty(), "stray rollback temp files: {stray:?}");
    }

    client.shutdown().await;
    Ok(())
}
