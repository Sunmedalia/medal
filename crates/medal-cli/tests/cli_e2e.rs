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
use medal_cli::repl::{ApprovalHandler, drive_turn_rendered, run_oneshot};
use medal_cli::wiring::spawn_wired_session;
use medal_core::{
    BoxStream, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities, ProviderError,
    SessionStore,
};
use medal_protocol::{EntryPayload, StopReason, TokenUsage, ToolCallId};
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

fn multi_tool_step(
    calls: &[(&str, &str, Value)],
) -> TestResult<Vec<Result<ModelStreamEvent, ProviderError>>> {
    let mut events = Vec::new();
    for (id, name, args) in calls {
        let call_id = ToolCallId::new(*id)?;
        events.push(Ok(ModelStreamEvent::ToolCallStart {
            id: call_id.clone(),
            name: (*name).to_owned(),
        }));
        events.push(Ok(ModelStreamEvent::ToolCallArgsDelta {
            id: call_id.clone(),
            delta: args.to_string(),
        }));
        events.push(Ok(ModelStreamEvent::ToolCallEnd { id: call_id }));
    }
    events.push(Ok(ModelStreamEvent::Usage(TokenUsage {
        input_tokens: 100,
        output_tokens: 25,
        cache_read_tokens: 0,
        cache_write_tokens: 0,
    })));
    events.push(Ok(ModelStreamEvent::Done {
        stop_reason: StopReason::ToolUse,
    }));
    Ok(events)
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
        "--no-skills",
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

    let models = Command::new(bin)
        .env("HOME", sess_dir.path())
        .args(["models", "list"])
        .output()?;
    assert!(models.status.success());
    let models_stdout = String::from_utf8(models.stdout)?;
    assert!(models_stdout.contains("claude-opus-5-6"));
    assert!(models_stdout.contains("gpt-6.3-astra"));
    assert!(models_stdout.contains("deepseek-flash"));

    let sessions = Command::new(bin)
        .env("HOME", sess_dir.path())
        .args(["--session-dir", sess_str, "sessions", "list"])
        .output()?;
    assert!(sessions.status.success());
    let sessions_stdout = String::from_utf8(sessions.stdout)?;
    assert!(sessions_stdout.contains("No sessions found"));

    Ok(())
}

#[tokio::test]
async fn oneshot_wiring_exercises_all_seven_tools_and_policy_guardrails() -> TestResult {
    let ws = tempdir()?;
    let sess_dir = tempdir()?;

    let git_status = Command::new("git")
        .args(["init", "-q"])
        .current_dir(ws.path())
        .status()?;
    assert!(git_status.success());
    std::fs::write(ws.path().join(".gitignore"), "ignored.log\n")?;
    std::fs::write(
        ws.path().join("ignored.log"),
        "new_needle inside ignored log\n",
    )?;

    let ws_str = ws.path().to_str().ok_or("non-utf8 workspace path")?;
    let sess_str = sess_dir.path().to_str().ok_or("non-utf8 session path")?;

    let cli = Cli::parse_from([
        "medal",
        "--workspace",
        ws_str,
        "--session-dir",
        sess_str,
        "--no-sandbox",
        "--no-skills",
        "--no-color",
        "--mode",
        "auto-edit",
        "--model",
        "claude-sonnet-5-6",
    ]);

    let catalog = ModelCatalog::builtin();
    let resolved = resolve_config(&cli, None, None, &catalog, false, |_| None)?;

    let provider = Arc::new(ScriptedCliProvider::new(vec![
        // 0: Parent step 1 - write_file
        single_tool_step(
            "c1_write",
            "write_file",
            &json!({
                "path": "src/app.rs",
                "content": "pub fn greet() -> &'static str {\n    \"old_needle\"\n}\n"
            }),
        )?,
        // 1: Parent step 2 - edit_file
        single_tool_step(
            "c2_edit",
            "edit_file",
            &json!({
                "path": "src/app.rs",
                "old_text": "old_needle",
                "new_text": "new_needle"
            }),
        )?,
        // 2: Parent step 3 - parallel reads (read_file, glob, grep)
        multi_tool_step(&[
            (
                "c3_read",
                "read_file",
                json!({"path": "src/app.rs", "start_line": 1, "end_line": 3}),
            ),
            ("c4_glob", "glob", json!({"pattern": "**/*.rs"})),
            (
                "c5_grep",
                "grep",
                json!({"pattern": "new_needle", "include": "*.rs"}),
            ),
        ])?,
        // 3: Parent step 4 - guardrails (.env HardDeny, ../ escape, blank subagent prompt)
        multi_tool_step(&[
            (
                "c6_env",
                "write_file",
                json!({"path": ".env", "content": "SECRET=1\n"}),
            ),
            ("c7_escape", "read_file", json!({"path": "../escape.txt"})),
            ("c8_bad_sub", "spawn_subagent", json!({"prompt": "   "})),
        ])?,
        // 4: Parent step 5 - ShellPrefixPolicy (git status allowed directly vs printf needing approval)
        multi_tool_step(&[
            ("c9_git", "shell_exec", json!({"command": "git status"})),
            (
                "c10_sh",
                "shell_exec",
                json!({"command": "printf 'shell-ok'"}),
            ),
        ])?,
        // 5: Parent step 6 - real spawn_subagent delegation
        single_tool_step(
            "c11_sub",
            "spawn_subagent",
            &json!({
                "prompt": "Read src/app.rs and summarize what greet returns",
                "allowed_tools": ["read_file"],
                "max_steps": 4
            }),
        )?,
        // 6: Child step 1 - subagent reads src/app.rs
        single_tool_step("sub_read", "read_file", &json!({"path": "src/app.rs"}))?,
        // 7: Child step 2 - subagent attempts scoped-out write_file
        single_tool_step(
            "sub_write",
            "write_file",
            &json!({"path": "hack.txt", "content": "nope"}),
        )?,
        // 8: Child step 3 - subagent finishes
        text_step("child confirmed greet returns new_needle"),
        // 9: Parent step 7 - parent final response
        text_step("all seven tools and guardrails verified"),
    ]));

    let wired = spawn_wired_session(
        &resolved,
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        None,
        None,
    )
    .await?;
    let session_id = wired.session_id;

    let mut out = Vec::new();
    let mut renderer =
        TerminalRenderer::new(&mut out, Theme::new(false), resolved.catalog_entry.pricing);
    let stop = run_oneshot(
        "exercise all tools".to_owned(),
        wired,
        &mut renderer,
        ApprovalHandler::AutoApprove,
    )
    .await?;
    assert_eq!(stop, StopReason::EndTurn);

    let app_rs = std::fs::read_to_string(ws.path().join("src/app.rs"))?;
    assert!(app_rs.contains("new_needle"));
    assert!(!app_rs.contains("old_needle"));
    assert!(!ws.path().join(".env").exists());
    assert!(!ws.path().join("hack.txt").exists());

    let transcript = String::from_utf8(out)?;
    for expected in [
        "[ok] write_file",
        "[ok] edit_file",
        "[ok] read_file",
        "[ok] glob",
        "[ok] grep",
        "[ok] shell_exec",
        "[ok] spawn_subagent",
        "[err] write_file",
        "[err] read_file",
        "[err] spawn_subagent",
        "[subagent] running read_file",
        "[subagent] read_file done",
        "all seven tools and guardrails verified",
    ] {
        assert!(
            transcript.contains(expected),
            "missing '{expected}' in transcript:\n{transcript}"
        );
    }

    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 10);

    let tool_names: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(
        tool_names,
        vec![
            "edit_file",
            "glob",
            "grep",
            "list_dir",
            "multi_edit",
            "read_file",
            "shell_bg_poll",
            "shell_bg_start",
            "shell_bg_stop",
            "shell_exec",
            "spawn_subagent",
            "todo_read",
            "todo_write",
            "write_file",
        ]
    );

    let req3_msgs = format!("{:?}", reqs[3].messages);
    assert!(req3_msgs.contains("src/app.rs"));
    assert!(!req3_msgs.contains("ignored.log"));

    let req4_msgs = format!("{:?}", reqs[4].messages);
    assert!(req4_msgs.contains("protected-paths"));
    assert!(req4_msgs.contains("prompt must not be empty"));

    let child_tool_names: Vec<&str> = reqs[6].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(child_tool_names, vec!["read_file"]);

    let req8_msgs = format!("{:?}", reqs[8].messages);
    assert!(req8_msgs.contains("unknown tool 'write_file'"));

    let req9_msgs = format!("{:?}", reqs[9].messages);
    assert!(req9_msgs.contains("[subagent session="));
    assert!(req9_msgs.contains("child confirmed greet returns new_needle"));

    let store = JsonlSessionStore::new(sess_dir.path());
    let listed = store.list_sessions().await?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, session_id);

    let entries = store.load_entries(&session_id).await?;
    let approval_calls: Vec<&str> = entries
        .iter()
        .filter_map(|e| match &e.payload {
            EntryPayload::ApprovalRecorded { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert!(approval_calls.contains(&"c10_sh"));
    assert!(approval_calls.contains(&"c11_sub"));
    assert!(!approval_calls.contains(&"c9_git"));

    Ok(())
}

#[tokio::test]
async fn default_workspace_context_and_live_memory_reload_apply_without_new_session() -> TestResult
{
    let ws = tempdir()?;
    let sess_dir = tempdir()?;
    let medal_home = tempdir()?;
    std::fs::create_dir_all(ws.path().join(".git"))?;
    std::fs::write(ws.path().join(".git/HEAD"), "ref: refs/heads/phase1-test\n")?;
    std::fs::write(ws.path().join("MEDAL.md"), "Rule V1: keep tests green.")?;

    let cli = Cli::try_parse_from([
        "medal",
        "-C",
        ws.path().to_str().ok_or("non-utf8 ws")?,
        "--session-dir",
        sess_dir.path().to_str().ok_or("non-utf8 sess")?,
        "--model",
        "claude-sonnet-5-6",
        "--no-sandbox",
    ])?;
    let mut cfg = resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |k| {
        (k == "ANTHROPIC_API_KEY").then(|| "sk-test".to_owned())
    })?;
    cfg.medal_home = medal_home.path().to_path_buf();

    let provider = Arc::new(ScriptedCliProvider::new(vec![
        text_step("turn 1 ok"),
        text_step("turn 2 ok"),
    ]));
    let wired = spawn_wired_session(&cfg, provider.clone(), None, None).await?;
    let mut ctrl = medal_cli::controller::SessionController::new(
        wired,
        cfg.clone(),
        None,
        None,
        ModelCatalog::builtin(),
    );

    let mut out_buf = Vec::new();
    let mut renderer =
        TerminalRenderer::new(&mut out_buf, Theme::new(false), cfg.catalog_entry.pricing);
    ctrl.wired.handle.prompt("first turn").await?;
    let _ = drive_turn_rendered(
        &ctrl.wired.handle,
        &mut ctrl.wired.events,
        &mut renderer,
        ApprovalHandler::AutoApprove,
        None,
    )
    .await?;

    // 原地修改 MEDAL.md 并执行 /memory reload，不新建会话直接发下一轮
    std::fs::write(ws.path().join("MEDAL.md"), "Rule V2: updated live!")?;
    let _ = ctrl
        .execute_slash("memory", "reload", &mut renderer)
        .await?;

    ctrl.wired.handle.prompt("second turn").await?;
    let _ = drive_turn_rendered(
        &ctrl.wired.handle,
        &mut ctrl.wired.events,
        &mut renderer,
        ApprovalHandler::AutoApprove,
        None,
    )
    .await?;

    let notice = String::from_utf8_lossy(&out_buf).into_owned();
    assert!(
        notice.contains("applied to current session"),
        "expected live apply notice, got: {notice}"
    );

    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].system_prompt.contains("<workspace_context>"));
    assert!(reqs[0].system_prompt.contains("git_branch: phase1-test"));
    assert!(reqs[0].system_prompt.contains("Rule V1: keep tests green."));
    assert!(reqs[1].system_prompt.contains("Rule V2: updated live!"));
    assert!(!reqs[1].system_prompt.contains("Rule V1: keep tests green."));
    let _ = ctrl.wired.handle.shutdown().await;
    Ok(())
}

struct SpillReadbackProvider {
    requests: Mutex<Vec<ModelRequest>>,
}

#[async_trait]
impl ModelProvider for SpillReadbackProvider {
    fn capabilities(&self) -> ProviderCapabilities {
        ProviderCapabilities::claude_5_6()
    }

    async fn stream(
        &self,
        request: ModelRequest,
    ) -> Result<BoxStream<'static, Result<ModelStreamEvent, ProviderError>>, ProviderError> {
        let step_idx = {
            let mut guard = self.requests.lock().await;
            guard.push(request.clone());
            guard.len() - 1
        };

        let events = match step_idx {
            0 => {
                // Step 0: 触发超大输出（>32 KiB），应截断并落盘到 spill_dir
                let id =
                    ToolCallId::new("c_big_read").map_err(|e| ProviderError::InvalidRequest {
                        message: e.to_string(),
                    })?;
                vec![
                    Ok(ModelStreamEvent::ToolCallStart {
                        id: id.clone(),
                        name: "shell_exec".to_owned(),
                    }),
                    Ok(ModelStreamEvent::ToolCallArgsDelta {
                        id: id.clone(),
                        delta: json!({"command": "cat big_log.txt"}).to_string(),
                    }),
                    Ok(ModelStreamEvent::ToolCallEnd { id }),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                    }),
                ]
            }
            1 => {
                // Step 1: 从上一步 ToolResult 中解析出 spill_path，验证 grep 只读成功且 write_file 写被拒
                let spill_path = request
                    .messages
                    .iter()
                    .flat_map(|m| m.content.iter())
                    .find_map(|b| match b {
                        medal_protocol::ContentBlock::ToolResult { content, .. } => {
                            content.iter().find_map(|tb| match tb {
                                medal_protocol::ToolOutputBlock::TruncatedNotice {
                                    spill_path,
                                    ..
                                } => spill_path.clone(),
                                _ => None,
                            })
                        }
                        _ => None,
                    })
                    .ok_or_else(|| ProviderError::InvalidRequest {
                        message: "expected TruncatedNotice with spill_path".to_owned(),
                    })?;

                let id_grep =
                    ToolCallId::new("c_spill_grep").map_err(|e| ProviderError::InvalidRequest {
                        message: e.to_string(),
                    })?;
                let id_write = ToolCallId::new("c_spill_write").map_err(|e| {
                    ProviderError::InvalidRequest {
                        message: e.to_string(),
                    }
                })?;
                vec![
                    Ok(ModelStreamEvent::ToolCallStart {
                        id: id_grep.clone(),
                        name: "grep".to_owned(),
                    }),
                    Ok(ModelStreamEvent::ToolCallArgsDelta {
                        id: id_grep.clone(),
                        delta: json!({"path": spill_path, "pattern": "SECRET_MIDDLE_NEEDLE_42"})
                            .to_string(),
                    }),
                    Ok(ModelStreamEvent::ToolCallEnd { id: id_grep }),
                    Ok(ModelStreamEvent::ToolCallStart {
                        id: id_write.clone(),
                        name: "write_file".to_owned(),
                    }),
                    Ok(ModelStreamEvent::ToolCallArgsDelta {
                        id: id_write.clone(),
                        delta: json!({"path": spill_path, "content": "overwrite attempt"})
                            .to_string(),
                    }),
                    Ok(ModelStreamEvent::ToolCallEnd { id: id_write }),
                    Ok(ModelStreamEvent::Done {
                        stop_reason: StopReason::ToolUse,
                    }),
                ]
            }
            _ => vec![
                Ok(ModelStreamEvent::TextDelta("spill verified".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ],
        };
        Ok(Box::pin(stream::iter(events)))
    }
}

#[tokio::test]
async fn spilled_tool_output_can_be_read_back_and_rejects_writes() -> TestResult {
    let ws = tempdir()?;
    let sess_dir = tempdir()?;
    let mut big = String::new();
    for i in 1..=900 {
        use std::fmt::Write as _;
        if i == 500 {
            big.push_str("row-500: SECRET_MIDDLE_NEEDLE_42\n");
        } else {
            let _ = writeln!(
                big,
                "row-{i:04}: filler-payload-line-to-exceed-32kib-inline-limit-abcdef0123456789"
            );
        }
    }
    std::fs::write(ws.path().join("big_log.txt"), &big)?;

    let cli = Cli::try_parse_from([
        "medal",
        "-C",
        ws.path().to_str().ok_or("non-utf8 ws")?,
        "--session-dir",
        sess_dir.path().to_str().ok_or("non-utf8 sess")?,
        "--model",
        "claude-sonnet-5-6",
        "--no-sandbox",
    ])?;
    let cfg = resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |k| {
        (k == "ANTHROPIC_API_KEY").then(|| "sk-test".to_owned())
    })?;

    let provider = Arc::new(SpillReadbackProvider {
        requests: Mutex::new(Vec::new()),
    });
    let mut wired = spawn_wired_session(&cfg, provider.clone(), None, None).await?;
    let spill_dir_path = wired
        .spill_dir_path()
        .ok_or("expected spill_dir")?
        .to_path_buf();
    assert!(spill_dir_path.is_dir());

    let mut out_buf = Vec::new();
    let mut renderer =
        TerminalRenderer::new(&mut out_buf, Theme::new(false), cfg.catalog_entry.pricing);
    wired.handle.prompt("inspect big log").await?;
    let _ = drive_turn_rendered(
        &wired.handle,
        &mut wired.events,
        &mut renderer,
        ApprovalHandler::AutoApprove,
        None,
    )
    .await?;

    let reqs = provider.requests.lock().await.clone();
    assert_eq!(reqs.len(), 3);
    let step2_msgs = format!("{:?}", reqs[2].messages);
    assert!(
        step2_msgs.contains("SECRET_MIDDLE_NEEDLE_42"),
        "expected grep to find spilled needle, got: {step2_msgs}"
    );
    assert!(
        step2_msgs.contains("escapes workspace root"),
        "expected write_file to spill_path to be rejected, got: {step2_msgs}"
    );

    let _ = wired.handle.shutdown().await;
    drop(wired);
    assert!(
        !spill_dir_path.exists(),
        "expected temporary spill_dir to be cleaned up on session drop"
    );
    Ok(())
}

#[tokio::test]
async fn phase3_wiring_exposes_tools_runs_todos_and_cleans_up_bg_shells() -> TestResult {
    let (ws, sess_dir) = (tempdir()?, tempdir()?);
    let cli = Cli::try_parse_from([
        "medal",
        "-C",
        ws.path().to_str().ok_or("non-utf8 ws")?,
        "--session-dir",
        sess_dir.path().to_str().ok_or("non-utf8 sess")?,
        "--model",
        "claude-sonnet-5-6",
        "--no-sandbox",
    ])?;
    let cfg = resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |k| {
        (k == "ANTHROPIC_API_KEY").then(|| "sk-test".to_owned())
    })?;

    let headless =
        spawn_wired_session(&cfg, Arc::new(ScriptedCliProvider::new(vec![])), None, None).await?;
    let headless_tools: Vec<String> = headless
        .handle
        .snapshot()
        .await?
        .tools
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert!(!headless_tools.contains(&"ask_user".to_owned()));
    assert!(headless_tools.contains(&"todo_write".to_owned()));
    assert!(headless_tools.contains(&"shell_bg_start".to_owned()));
    headless.shutdown().await;

    let provider = Arc::new(ScriptedCliProvider::new(vec![
        multi_tool_step(&[
            (
                "t1",
                "todo_write",
                json!({"items": [
                    {"id": "1", "content": "Boot server", "status": "completed"},
                    {"id": "2", "content": "Verify endpoint", "status": "in_progress"}
                ]}),
            ),
            (
                "b1",
                "shell_bg_start",
                json!({"command": "printf 'srv-up\\n'; sleep 30"}),
            ),
        ])?,
        text_step("todo and background server started"),
    ]));
    let opts = medal_cli::wiring::SessionWiringOptions {
        interactive: true,
        catalog: Some(ModelCatalog::builtin()),
        ..medal_cli::wiring::SessionWiringOptions::default()
    };
    let wired =
        medal_cli::wiring::spawn_wired_session_with_options(&cfg, provider, None, None, &opts)
            .await?;
    let bg_handle = wired.bg_shells();
    assert!(
        wired
            .handle
            .snapshot()
            .await?
            .tools
            .iter()
            .any(|t| t.name == "ask_user")
    );

    let mut ctrl = medal_cli::controller::SessionController::new(
        wired,
        cfg.clone(),
        None,
        None,
        ModelCatalog::builtin(),
    );
    let mut out_buf = Vec::new();
    let mut renderer =
        TerminalRenderer::new(&mut out_buf, Theme::new(false), cfg.catalog_entry.pricing);
    ctrl.wired.handle.prompt("start tasks and bg job").await?;
    let _ = drive_turn_rendered(
        &ctrl.wired.handle,
        &mut ctrl.wired.events,
        &mut renderer,
        ApprovalHandler::AutoApprove,
        None,
    )
    .await?;

    let _ = ctrl.execute_slash("todos", "", &mut renderer).await?;
    let output_text = String::from_utf8_lossy(&out_buf).into_owned();
    assert!(
        output_text.contains("Active tasks (1/2 completed)"),
        "{output_text}"
    );
    assert!(output_text.contains("[x] (1) Boot server"), "{output_text}");
    assert!(
        output_text.contains("[>] (2) Verify endpoint"),
        "{output_text}"
    );
    assert_eq!(bg_handle.active_count().await, 1);

    ctrl.wired.shutdown().await;
    assert_eq!(bg_handle.active_count().await, 0);
    Ok(())
}

/// Minimal in-process client with no terminal renderer or REPL.
async fn headless_turn(
    handle: &medal_core::SessionHandle,
    events: &mut tokio::sync::mpsc::Receiver<medal_protocol::AgentEvent>,
    prompt: &str,
    cancel_on_approval: bool,
) -> TestResult<(Vec<String>, StopReason)> {
    use medal_protocol::{AgentEvent, ApprovalDecision};
    handle.prompt(prompt).await?;
    let mut deltas = Vec::new();
    let mut approvals = 0;
    while let Some(event) = events.recv().await {
        match event {
            AgentEvent::ModelTextDelta { delta, .. } => deltas.push(delta),
            AgentEvent::ApprovalRequested { call_id, .. } => {
                approvals += 1;
                if cancel_on_approval {
                    handle.cancel().await?;
                } else {
                    handle
                        .approve_tool(call_id, ApprovalDecision::ApproveOnce)
                        .await?;
                }
            }
            AgentEvent::TurnCompleted { stop_reason, .. } => {
                assert_eq!(approvals, 1);
                return Ok((deltas, stop_reason));
            }
            AgentEvent::Error { message, .. } => return Err(message.into()),
            _ => {}
        }
    }
    Err("event stream ended during turn".into())
}

#[tokio::test]
async fn headless_client_resumes_streams_approves_and_cancels() -> TestResult {
    use medal_app::sessions::Sessions;
    let ws = tempdir()?;
    let sessions = tempdir()?;
    let mut cli = Cli::try_parse_from([
        "medal",
        "--no-sandbox",
        "--mode",
        "standard",
        "--model",
        "claude-sonnet-5-6",
    ])?;
    cli.workspace = ws.path().to_owned();
    cli.session_dir = Some(sessions.path().to_owned());
    let cfg = resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |_| None)?;
    let mut text = text_step("done");
    text.insert(0, Ok(ModelStreamEvent::TextDelta("write ".into())));
    let provider = Arc::new(ScriptedCliProvider::new(vec![
        single_tool_step(
            "write1",
            "write_file",
            &json!({"path":"first.txt","content":"ok"}),
        )?,
        text,
        single_tool_step(
            "write2",
            "write_file",
            &json!({"path":"second.txt","content":"bad"}),
        )?,
    ]));
    let store = JsonlSessionStore::new(sessions.path());
    let mut wired = spawn_wired_session(&cfg, provider.clone(), None, None).await?;
    let id = wired.session_id;
    Sessions {
        active: &wired.handle,
        ephemeral: false,
    }
    .rename(&store, id, "headless")
    .await?;
    let timeout = std::time::Duration::from_secs(10);
    let (deltas, reason) = tokio::time::timeout(
        timeout,
        headless_turn(&wired.handle, &mut wired.events, "first", false),
    )
    .await??;
    assert_eq!(deltas, ["write ", "done"]);
    assert_eq!(reason, StopReason::EndTurn);
    assert_eq!(std::fs::read_to_string(ws.path().join("first.txt"))?, "ok");
    wired.shutdown().await;
    drop(wired);
    let mut resumed = spawn_wired_session(&cfg, provider, Some(id), None).await?;
    assert_eq!(
        resumed.handle.status().await?.title.as_deref(),
        Some("headless")
    );
    let history = Sessions {
        active: &resumed.handle,
        ephemeral: false,
    }
    .export(&store, id, true)
    .await?;
    assert!(history.contains("write done"));
    let (_, reason) = tokio::time::timeout(
        timeout,
        headless_turn(&resumed.handle, &mut resumed.events, "second", true),
    )
    .await??;
    assert_eq!(reason, StopReason::Cancelled);
    assert!(!ws.path().join("second.txt").exists());
    resumed.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn cross_process_cli_rename_and_delete_are_blocked_while_active_session_runs() -> TestResult {
    use medal_app::sessions::Sessions;

    let ws = tempdir()?;
    let sessions = tempdir()?;
    let mut cli = Cli::try_parse_from([
        "medal",
        "--no-sandbox",
        "--mode",
        "standard",
        "--model",
        "claude-sonnet-5-6",
    ])?;
    cli.workspace = ws.path().to_owned();
    cli.session_dir = Some(sessions.path().to_owned());
    let cfg = resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |_| None)?;

    let provider = Arc::new(ScriptedCliProvider::new(vec![
        text_step("reply 1"),
        text_step("reply 2"),
    ]));
    let store = JsonlSessionStore::new(sessions.path());
    let mut active = spawn_wired_session(&cfg, provider.clone(), None, None).await?;
    let sid = active.session_id;

    // 活跃进程 A 设置初始标题 "before"（延迟落盘：未发首条消息前磁盘不生成会话文件）
    Sessions {
        active: &active.handle,
        ephemeral: false,
    }
    .rename(&store, sid, "before")
    .await?;
    assert!(!sessions.path().join(format!("{sid}.jsonl")).exists());

    // 发出首条消息后会话落盘并持有独占写锁
    let timeout = std::time::Duration::from_secs(10);
    let mut render_buf = Vec::new();
    let mut renderer = TerminalRenderer::new(&mut render_buf, Theme::new(false), None);
    active.handle.prompt("start chat").await?;
    let first_reason = tokio::time::timeout(
        timeout,
        drive_turn_rendered(
            &active.handle,
            &mut active.events,
            &mut renderer,
            ApprovalHandler::AutoApprove,
            None,
        ),
    )
    .await??;
    assert_eq!(first_reason, StopReason::EndTurn);
    assert!(sessions.path().join(format!("{sid}.jsonl")).exists());

    let bin = env!("CARGO_BIN_EXE_medal");
    let run_cli_subproc = |args: &[&str]| -> std::io::Result<std::process::Output> {
        Command::new(bin)
            .env("HOME", ws.path())
            .arg("--workspace")
            .arg(ws.path())
            .arg("--session-dir")
            .arg(sessions.path())
            .args(args)
            .output()
    };

    // 1. 进程 B 尝试通过真实 CLI 子进程重命名活跃会话 -> 必须明确报占用冲突失败
    let sid_str = sid.to_string();
    let rename_busy = run_cli_subproc(&["sessions", "rename", &sid_str, "outside"])?;
    assert!(
        !rename_busy.status.success(),
        "external CLI rename must fail while session is active; stdout={}, stderr={}",
        String::from_utf8_lossy(&rename_busy.stdout),
        String::from_utf8_lossy(&rename_busy.stderr)
    );
    let rename_stderr = String::from_utf8_lossy(&rename_busy.stderr);
    assert!(
        rename_stderr.contains("currently in use"),
        "expected busy error on external rename, got: {rename_stderr}"
    );

    // 2. 进程 B 尝试通过真实 CLI 子进程删除活跃会话 -> 必须明确报占用冲突失败，日志文件完好
    let delete_busy = run_cli_subproc(&["sessions", "delete", &sid_str])?;
    assert!(
        !delete_busy.status.success(),
        "external CLI delete must fail while session is active; stdout={}, stderr={}",
        String::from_utf8_lossy(&delete_busy.stdout),
        String::from_utf8_lossy(&delete_busy.stderr)
    );
    let delete_stderr = String::from_utf8_lossy(&delete_busy.stderr);
    assert!(
        delete_stderr.contains("currently in use"),
        "expected busy error on external delete, got: {delete_stderr}"
    );
    assert!(sessions.path().join(format!("{sid}.jsonl")).exists());

    // 3. 进程 B 通过真实 CLI 子进程只读查看与导出活跃会话 -> 必须正常成功
    let show_ok = run_cli_subproc(&["sessions", "show", &sid_str])?;
    assert!(
        show_ok.status.success(),
        "external CLI show should succeed while active: {}",
        String::from_utf8_lossy(&show_ok.stderr)
    );
    assert!(String::from_utf8_lossy(&show_ok.stdout).contains("before"));

    let export_ok = run_cli_subproc(&["sessions", "export", &sid_str])?;
    assert!(
        export_ok.status.success(),
        "external CLI export should succeed while active: {}",
        String::from_utf8_lossy(&export_ok.stderr)
    );
    assert!(String::from_utf8_lossy(&export_ok.stdout).contains("# before"));

    // 4. 进程 A 继续对话并正常退出：标题保持 "before"，重启恢复无任何 UnknownParent 或分叉异常
    active.handle.prompt("continue chat").await?;
    let reason = tokio::time::timeout(
        timeout,
        drive_turn_rendered(
            &active.handle,
            &mut active.events,
            &mut renderer,
            ApprovalHandler::AutoApprove,
            None,
        ),
    )
    .await??;
    assert_eq!(reason, StopReason::EndTurn);
    active.shutdown().await;
    drop(active);

    let entries = store.load_entries(&sid).await?;
    let rebuilt = medal_core::SessionState::from_entries(sid, entries)?;
    assert_eq!(rebuilt.title(), Some("before"));
    assert_eq!(rebuilt.len(), 6);

    // 5. 进程 A 退出释放写锁后，外部 CLI 子进程重命名、恢复验证、删除均正常成功
    let rename_ok = run_cli_subproc(&["sessions", "rename", &sid_str, "outside"])?;
    assert!(
        rename_ok.status.success(),
        "external CLI rename should succeed after shutdown: {}",
        String::from_utf8_lossy(&rename_ok.stderr)
    );
    let resumed = spawn_wired_session(&cfg, provider, Some(sid), None).await?;
    assert_eq!(
        resumed.handle.status().await?.title.as_deref(),
        Some("outside")
    );
    resumed.shutdown().await;

    let delete_ok = run_cli_subproc(&["sessions", "delete", &sid_str])?;
    assert!(
        delete_ok.status.success(),
        "external CLI delete should succeed after shutdown: {}",
        String::from_utf8_lossy(&delete_ok.stderr)
    );
    assert!(!sessions.path().join(format!("{sid}.jsonl")).exists());
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[tokio::test]
async fn delegated_hook_approves_once_denies_and_persists_without_operator() -> TestResult {
    use medal_protocol::policy::ReviewOutcome;
    let ws = tempdir()?;
    let sessions = tempdir()?;
    let cli = Cli::parse_from([
        "medal",
        "--workspace",
        ws.path().to_str().unwrap(),
        "--session-dir",
        sessions.path().to_str().unwrap(),
        "--approver",
        "guardian",
        "--no-skills",
    ]);
    let settings = toml::from_str(
        r#"
[approval.providers.guardian]
type="command"
command="/bin/sh"
args=["-c", '''
read -r request
id=$(printf '%s' "$request" | sed 's/.*"approval_id":"\([^"]*\)".*/\1/')
case "$request" in
    *"create only good"*good.txt*) answer=approve_once ;;
    *) answer=deny ;;
esac
printf '{"version":1,"approval_id":"%s","decision":"%s","reason":"fixture"}' "$id" "$answer"
''']
"#,
    )?;
    let cfg = resolve_config(
        &cli,
        Some(settings),
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )?;
    let worker = Arc::new(ScriptedCliProvider::new(vec![
        single_tool_step(
            "yes",
            "shell_exec",
            &json!({"command":"printf ok > good.txt"}),
        )?,
        single_tool_step(
            "no",
            "shell_exec",
            &json!({"command":"printf no > bad.txt"}),
        )?,
        single_tool_step(
            "net",
            "shell_exec",
            &json!({"command":"printf ok > good.txt","allow_network":true}),
        )?,
        single_tool_step(
            "limited",
            "shell_exec",
            &json!({"command":"printf ok > good.txt","allow_git_write":true}),
        )?,
        text_step("finished"),
    ]));
    let wired = spawn_wired_session(&cfg, worker, None, None).await?;
    let id = wired.session_id;
    let mut output = Vec::new();
    let mut renderer =
        TerminalRenderer::new(&mut output, Theme::new(false), cfg.catalog_entry.pricing);
    assert_eq!(
        run_oneshot(
            "create only good".into(),
            wired,
            &mut renderer,
            ApprovalHandler::DenyAll
        )
        .await?,
        StopReason::EndTurn
    );
    assert_eq!(std::fs::read_to_string(ws.path().join("good.txt"))?, "ok");
    assert!(!ws.path().join("bad.txt").exists());
    let entries = JsonlSessionStore::new(sessions.path())
        .load_entries(&id)
        .await?;
    let outcomes = entries
        .iter()
        .filter_map(|e| match &e.payload {
            EntryPayload::ApprovalRecorded {
                review: Some(a), ..
            } => Some(a.outcome),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        outcomes,
        [
            ReviewOutcome::ApproveOnce,
            ReviewOutcome::Deny,
            ReviewOutcome::ApproveOnce,
            ReviewOutcome::Restricted
        ]
    );
    Ok(())
}
