//! `medal-cli` 端到端集成测试：验证完整组合根装配、真实 Coding 工具读写、JSONL 跨运行恢复，以及二进制子命令。

use std::collections::VecDeque;
use std::error::Error;
use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;
use clap::Parser;
use futures::stream;
use medal_cli::cli::Cli;
use medal_cli::config::resolve_config;
use medal_cli::render::{TerminalRenderer, Theme};
use medal_cli::repl::{ApprovalHandler, run_oneshot};
use medal_cli::wiring::spawn_wired_session;
use medal_core::{
    BoxStream, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities, ProviderError,
    SessionStore,
};
use medal_protocol::{StopReason, TokenUsage, ToolCallId};
use medal_provider::ModelCatalog;
use medal_store::JsonlSessionStore;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::Mutex;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct ScriptedCliProvider {
    queue: Mutex<VecDeque<Vec<Result<ModelStreamEvent, ProviderError>>>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedCliProvider {
    fn new(steps: Vec<Vec<Result<ModelStreamEvent, ProviderError>>>) -> Self {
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
impl ModelProvider for ScriptedCliProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::claude_5_6()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        self.requests.lock().await.push(request);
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

#[tokio::test]
async fn oneshot_wiring_executes_real_coding_tools_and_resumes_session() -> TestResult {
    let ws = tempdir()?;
    let sess_dir = tempdir()?;
    let ws_str = ws.path().to_str().ok_or("non-utf8 workspace path")?;
    let sess_str = sess_dir.path().to_str().ok_or("non-utf8 session path")?;

    let cli = Cli::parse_from([
        "medal",
        "--workspace",
        ws_str,
        "--session-dir",
        sess_str,
        "--no-sandbox",
        "--no-color",
        "--mode",
        "auto-edit",
        "--model",
        "claude-sonnet-5-6",
    ]);

    let catalog = ModelCatalog::builtin();
    let resolved = resolve_config(&cli, None, None, &catalog, false, |_| None)?;

    let provider = Arc::new(ScriptedCliProvider::new(vec![
        single_tool_step(
            "call_write",
            "write_file",
            &json!({"path": "hello.txt", "content": "hello from medal e2e\n"}),
        )?,
        single_tool_step("call_read", "read_file", &json!({"path": "hello.txt"}))?,
        text_step("wrote and verified hello.txt"),
        text_step("resumed session verified"),
    ]));

    let wired = spawn_wired_session(
        &resolved,
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        None,
        None,
    )
    .await?;
    let session_id = wired.session_id;

    let mut out1 = Vec::new();
    let mut renderer1 =
        TerminalRenderer::new(&mut out1, Theme::new(false), resolved.catalog_entry.pricing);
    let stop1 = run_oneshot(
        "create and verify hello.txt".to_owned(),
        wired,
        &mut renderer1,
        ApprovalHandler::AutoApprove,
    )
    .await?;
    assert_eq!(stop1, StopReason::EndTurn);

    let disk_content = std::fs::read_to_string(ws.path().join("hello.txt"))?;
    assert_eq!(disk_content, "hello from medal e2e\n");

    let transcript1 = String::from_utf8(out1)?;
    assert!(transcript1.contains("[tool] write_file"));
    assert!(transcript1.contains("[ok] read_file"));
    assert!(transcript1.contains("wrote and verified hello.txt"));

    // 验证 JsonlSessionStore 已落盘并支持按原 SessionId 恢复进行第二轮对话
    let store = JsonlSessionStore::new(sess_dir.path());
    let listed = store.list_sessions().await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, session_id);

    let wired2 = spawn_wired_session(
        &resolved,
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        Some(session_id),
        None,
    )
    .await?;
    let mut out2 = Vec::new();
    let mut renderer2 =
        TerminalRenderer::new(&mut out2, Theme::new(false), resolved.catalog_entry.pricing);
    let stop2 = run_oneshot(
        "follow up".to_owned(),
        wired2,
        &mut renderer2,
        ApprovalHandler::AutoApprove,
    )
    .await?;
    assert_eq!(stop2, StopReason::EndTurn);

    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 4);
    assert!(format!("{:?}", reqs[3].messages).contains("wrote and verified hello.txt"));

    Ok(())
}

#[test]
fn cli_binary_help_models_and_sessions_commands() -> TestResult {
    let bin = env!("CARGO_BIN_EXE_medal");
    let sess_dir = tempdir()?;
    let sess_str = sess_dir.path().to_str().ok_or("non-utf8 session path")?;

    let help = Command::new(bin).arg("--help").output()?;
    assert!(help.status.success());
    let help_stdout = String::from_utf8(help.stdout)?;
    assert!(help_stdout.contains("medal"));
    assert!(help_stdout.contains("run"));
    assert!(help_stdout.contains("sessions"));
    assert!(help_stdout.contains("models"));

    let models = Command::new(bin).args(["models", "list"]).output()?;
    assert!(models.status.success());
    let models_stdout = String::from_utf8(models.stdout)?;
    assert!(models_stdout.contains("claude-opus-5-6"));
    assert!(models_stdout.contains("gpt-6.3-astra"));
    assert!(models_stdout.contains("deepseek-flash"));

    let sessions = Command::new(bin)
        .args(["--session-dir", sess_str, "sessions", "list"])
        .output()?;
    assert!(sessions.status.success());
    let sessions_stdout = String::from_utf8(sessions.stdout)?;
    assert!(sessions_stdout.contains("No sessions found"));

    Ok(())
}
