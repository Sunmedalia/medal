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
}

impl ScriptedProvider {
    fn new(steps: Vec<Vec<Result<ModelStreamEvent, ProviderError>>>) -> Self {
        Self {
            queue: Mutex::new(steps.into()),
        }
    }
}

#[async_trait]
impl ModelProvider for ScriptedProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::claude_5_6()
    }

    async fn stream(
        &self,
        _request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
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
    assert!(client.switch_session(start()?, Some(id)).await.is_err());
    assert_eq!(client.generation(), 0);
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
    assert!(client.switch_model("").await.is_err());
    assert_eq!(client.status().await?.model, original);
    client.switch_model("gpt-6.3-astra").await?;
    assert_eq!(client.status().await?.model, "gpt-6.3-astra");
    client.shutdown().await;
    Ok(())
}
