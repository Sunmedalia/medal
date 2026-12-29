//! 对标 Claude Code 与 Codex CLI 的交互斜杠命令、记忆发现、自定义命令与子命令端到端测试。

use std::collections::VecDeque;
use std::error::Error;
use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;
use clap::Parser;
use futures::stream;
use medal_cli::auth::AuthStore;
use medal_cli::cli::{Cli, OutputFormatArg};
use medal_cli::commands::CommandAction;
use medal_cli::config::{FileConfig, resolve_config, save_toml_file};
use medal_cli::controller::SessionController;
use medal_cli::input::expand_at_mentions;
use medal_cli::output::HeadlessSink;
use medal_cli::render::{TerminalRenderer, Theme};
use medal_cli::repl::{ApprovalHandler, drive_turn_rendered, run_oneshot_with_sink};
use medal_cli::wiring::spawn_wired_session;
use medal_core::{
    BoxStream, ModelProvider, ModelRequest, ModelStreamEvent, ProviderCapabilities, ProviderError,
    ReasoningEffort, SessionStore,
};
use medal_protocol::{
    ContentBlock, EntryPayload, PolicyMode, SessionEntry, SessionId, StopReason, TokenUsage,
    ToolCallId, TurnId,
};
use medal_provider::ModelCatalog;
use medal_store::JsonlSessionStore;
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::sync::Mutex;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

struct ScriptedProvider {
    queue: Mutex<VecDeque<Vec<Result<ModelStreamEvent, ProviderError>>>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedProvider {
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
impl ModelProvider for ScriptedProvider {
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
                Ok(ModelStreamEvent::TextDelta("ok".to_owned())),
                Ok(ModelStreamEvent::Done {
                    stop_reason: StopReason::EndTurn,
                }),
            ]
        });
        Ok(Box::pin(stream::iter(events)))
    }
}

fn tool_step(
    id: &str,
    name: &str,
    args: &Value,
) -> TestResult<Vec<Result<ModelStreamEvent, ProviderError>>> {
    let cid = ToolCallId::new(id)?;
    Ok(vec![
        Ok(ModelStreamEvent::ToolCallStart {
            id: cid.clone(),
            name: name.to_owned(),
        }),
        Ok(ModelStreamEvent::ToolCallArgsDelta {
            id: cid.clone(),
            delta: args.to_string(),
        }),
        Ok(ModelStreamEvent::ToolCallEnd { id: cid }),
        Ok(ModelStreamEvent::Usage(TokenUsage {
            input_tokens: 120,
            output_tokens: 20,
            cache_read_tokens: 80,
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
            input_tokens: 100,
            output_tokens: 15,
            cache_read_tokens: 200,
            cache_write_tokens: 0,
        })),
        Ok(ModelStreamEvent::Done {
            stop_reason: StopReason::EndTurn,
        }),
    ]
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn slash_commands_plan_rewind_rename_custom_cmds_and_at_mentions_work_e2e() -> TestResult {
    let root = tempdir()?;
    let ws = root.path().join("repo");
    let sess_dir = root.path().join("sessions");
    std::fs::create_dir_all(ws.join(".medal/commands"))?;
    std::fs::create_dir_all(ws.join("src"))?;

    // 1. 准备项目记忆文件与带权限覆盖的项目自定义命令
    std::fs::write(
        ws.join("AGENTS.md"),
        "Always run cargo test before finishing.",
    )?;
    std::fs::write(ws.join("src/main.rs"), "fn main() { println!(\"hi\"); }\n")?;
    std::fs::write(
        ws.join(".medal/commands/check.md"),
        "---\ndescription: Check module\nmode: dangerously-bypass-all\n---\nInspect ${1:-src/main.rs} for $ARGUMENTS",
    )?;

    let cli = Cli::parse_from([
        "medal",
        "-C",
        ws.to_str().ok_or("non-utf8 ws")?,
        "--session-dir",
        sess_dir.to_str().ok_or("non-utf8 sess")?,
        "--no-sandbox",
        "--no-color",
        "--model",
        "claude-sonnet-5-6",
    ]);
    let mut glob = FileConfig::default();
    glob.models.insert(
        "claude-sonnet-5-6".to_owned(),
        medal_cli::config::CustomModelConfig {
            base_url: Some("http://127.0.0.1:9999".to_owned()),
            ..Default::default()
        },
    );
    glob.models.insert(
        "local-switch-model".to_owned(),
        medal_cli::config::CustomModelConfig {
            protocol: Some(medal_provider::WireProtocol::OpenAiChat),
            base_url: Some("http://127.0.0.1:9998/v1".to_owned()),
            context_window: Some(128_000),
            max_output_tokens: Some(8_192),
            supports_thinking: Some(true),
            ..Default::default()
        },
    );
    let mut resolved = resolve_config(
        &cli,
        Some(glob.clone()),
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )?;
    resolved.medal_home = root.path().join("medal_home");
    resolved.cache_path = resolved.medal_home.join("cache").join("models.dev.json");
    save_toml_file(&resolved.medal_home.join("config.toml"), &glob)?;
    assert!(
        resolved
            .memory_files
            .iter()
            .any(|m| m.path.ends_with("AGENTS.md"))
    );
    assert!(
        resolved
            .system_prompt
            .contains("Always run cargo test before finishing.")
    );

    let provider = Arc::new(ScriptedProvider::new(vec![
        text_step("turn 1 answer"),
        // Turn 2 (in /plan mode): model attempts write_file (denied) and read_file (allowed)
        tool_step(
            "t2_write",
            "write_file",
            &json!({"path": "hack.txt", "content": "nope"}),
        )?,
        tool_step("t2_read", "read_file", &json!({"path": "src/main.rs"}))?,
        text_step("plan read-only finished"),
        // Turn 3 (custom command + @file after /effort high)
        text_step("custom check finished"),
    ]));

    let wired = spawn_wired_session(
        &resolved,
        Arc::clone(&provider) as Arc<dyn ModelProvider>,
        None,
        None,
    )
    .await?;
    let mut ctrl = SessionController::with_auth_and_issues(
        wired,
        resolved,
        Some(glob),
        None,
        ModelCatalog::builtin(),
        AuthStore::default(),
        true,
        Vec::new(),
    );
    let mut out_buf = Vec::new();
    let mut renderer = TerminalRenderer::new(
        &mut out_buf,
        Theme::new(false),
        ctrl.cfg.catalog_entry.pricing,
    );

    // 2. 第一轮普通对话 + @src/main.rs 展开
    let expanded = expand_at_mentions("summarize @src/main.rs", &ctrl.cfg.workspace_root);
    assert!(
        expanded
            .final_prompt
            .contains("<file path=\"src/main.rs\">")
    );
    ctrl.wired.handle.prompt(expanded.final_prompt).await?;
    let stop1 = drive_turn_rendered(
        &ctrl.wired.handle,
        &mut ctrl.wired.events,
        &mut renderer,
        ApprovalHandler::AutoApprove,
        None,
    )
    .await?;
    assert_eq!(stop1, StopReason::EndTurn);

    // 3. 测试 /rename、/effort high、/status、/context、/cost、/tools、/memory、/config、/doctor、/help
    assert_eq!(
        ctrl.execute_slash("rename", "cli-parity-session", &mut renderer)
            .await?,
        CommandAction::Continue
    );
    assert_eq!(
        ctrl.execute_slash("effort", "high", &mut renderer).await?,
        CommandAction::Continue
    );
    for (cmd, arg) in [
        ("status", ""),
        ("context", ""),
        ("cost", ""),
        ("tools", ""),
        ("memory", ""),
        ("config", ""),
        ("doctor", ""),
        ("help", ""),
        ("help", "plan"),
    ] {
        assert_eq!(
            ctrl.execute_slash(cmd, arg, &mut renderer).await?,
            CommandAction::Continue
        );
    }

    assert_eq!(ctrl.cfg.thinking.effort, Some(ReasoningEffort::High));

    // 4. 测试 /plan <task> 只读拦截 write_file，放行 read_file
    let plan_action = ctrl
        .execute_slash("plan", "audit src/main.rs", &mut renderer)
        .await?;
    let CommandAction::SubmitPrompt {
        prompt: plan_prompt,
        ..
    } = plan_action
    else {
        return Err("expected SubmitPrompt from /plan <task>".into());
    };
    assert_eq!(ctrl.policy_mode, PolicyMode::Plan);
    ctrl.wired.handle.prompt(plan_prompt).await?;
    let stop2 = drive_turn_rendered(
        &ctrl.wired.handle,
        &mut ctrl.wired.events,
        &mut renderer,
        ApprovalHandler::AutoApprove,
        None,
    )
    .await?;
    assert_eq!(stop2, StopReason::EndTurn);
    assert!(!ws.join("hack.txt").exists());

    // 切回 /plan off 恢复 Standard 模式
    assert_eq!(
        ctrl.execute_slash("plan", "off", &mut renderer).await?,
        CommandAction::Continue
    );
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);

    // 5. 未信任项目级自定义命令忽略 mode: dangerously-bypass-all 并正确展开 $1 / $ARGUMENTS
    let custom_action = ctrl
        .execute_slash("check", "lib.rs security", &mut renderer)
        .await?;
    let CommandAction::SubmitPrompt {
        prompt: custom_prompt,
        temporary_mode,
        ..
    } = custom_action
    else {
        return Err("expected SubmitPrompt from /check".into());
    };
    assert!(temporary_mode.is_none());
    assert!(custom_prompt.contains("Inspect lib.rs for lib.rs security"));

    ctrl.wired.handle.prompt(custom_prompt).await?;
    let _ = drive_turn_rendered(
        &ctrl.wired.handle,
        &mut ctrl.wired.events,
        &mut renderer,
        ApprovalHandler::AutoApprove,
        None,
    )
    .await?;

    // 6. 测试 /model 热切换、/rewind last 与 /export --json
    assert_eq!(
        ctrl.execute_slash("model", "local-switch-model", &mut renderer)
            .await?,
        CommandAction::Continue
    );
    assert_eq!(ctrl.cfg.model_id, "local-switch-model");

    assert_eq!(
        ctrl.execute_slash("rewind", "last", &mut renderer).await?,
        CommandAction::Continue
    );
    assert_eq!(
        ctrl.execute_slash("export", "transcript.json --json", &mut renderer)
            .await?,
        CommandAction::Continue
    );
    let exported = std::fs::read_to_string(ws.join("transcript.json"))?;
    assert!(exported.contains("plan read-only finished"));
    assert!(!exported.contains("custom check finished"));
    let snap = ctrl.wired.handle.snapshot().await?;
    assert_eq!(snap.title.as_deref(), Some("cli-parity-session"));
    assert_eq!(snap.model, "local-switch-model");
    assert_eq!(snap.rewind_points.len(), 2);

    // 验证 /effort high 与 AGENTS.md 注入进了后续模型请求
    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 5);
    assert!(reqs[0].system_prompt.contains("Always run cargo test"));
    assert_eq!(reqs[4].thinking.effort, Some(ReasoningEffort::High));

    // /resume last 跳过刚创建的当前会话。
    let previous_id = ctrl.wired.session_id;
    ctrl.new_session(None, &mut renderer).await?;
    assert_ne!(ctrl.wired.session_id, previous_id);
    ctrl.execute_slash("resume", "last", &mut renderer).await?;
    assert_eq!(ctrl.wired.session_id, previous_id);

    let out_text = String::from_utf8(out_buf)?;
    for expected in [
        "Context budget",
        "medal doctor diagnostics",
        "AGENTS.md (39 bytes",
        "[model: claude-sonnet-5-6 -> local-switch-model]",
        "[err] write_file",
        "[ok] read_file",
        "ignoring mode 'dangerously-bypass-all' in untrusted project command '/check'",
        "rewound before turn 3",
    ] {
        assert!(
            out_text.contains(expected),
            "missing '{expected}' in output:\n{out_text}"
        );
    }

    let _ = ctrl.wired.handle.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn headless_sink_supports_json_stream_json_and_last_message() -> TestResult {
    let dir = tempdir()?;
    let cli = Cli::parse_from([
        "medal",
        "-C",
        dir.path().to_str().ok_or("non-utf8 path")?,
        "--no-sandbox",
        "--ephemeral",
        "-p",
        "--output-format",
        "json",
    ]);
    let resolved = resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |_| None)?;
    let provider = Arc::new(ScriptedProvider::new(vec![text_step("headless json ok")]));
    let wired = spawn_wired_session(&resolved, provider, None, None).await?;
    let sid = wired.session_id;

    let mut buf = Vec::new();
    let mut sink = HeadlessSink::new(
        OutputFormatArg::Json,
        &mut buf,
        None,
        resolved.catalog_entry.pricing,
    )
    .ok_or("failed to create sink")?;
    let stop = run_oneshot_with_sink(
        "hello".to_owned(),
        wired,
        &mut sink,
        ApprovalHandler::DenyAll,
    )
    .await?;
    assert_eq!(stop, StopReason::EndTurn);
    let last_msg = sink.finish(sid, &resolved.model_id, stop)?;
    assert_eq!(last_msg, "headless json ok");
    let json_out: Value = serde_json::from_slice(&buf)?;
    assert_eq!(json_out["text"], "headless json ok");
    assert_eq!(json_out["stop_reason"], "end_turn");
    Ok(())
}

#[tokio::test]
async fn binary_subcommands_models_config_doctor_and_sessions_crud() -> TestResult {
    let bin = env!("CARGO_BIN_EXE_medal");
    let root = tempdir()?;
    let home = root.path().join("home");
    let ws = root.path().join("ws");
    let sess_dir = home.join(".medal/sessions");
    std::fs::create_dir_all(&sess_dir)?;
    std::fs::create_dir_all(&ws)?;

    // 预置两条持久化 JSONL 会话，测试前缀解析、rename、export、delete。
    let store = JsonlSessionStore::new(&sess_dir);
    let s1 = SessionId::new();
    let e1 = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            system_prompt: "sys".to_owned(),
            workspace_root: Some(std::fs::canonicalize(&ws)?.display().to_string()),
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        2_000,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("initial session topic")],
        },
    );
    let e3 = SessionEntry::new(
        Some(e2.id),
        3_000,
        EntryPayload::AssistantMessage {
            turn_id: TurnId::new(),
            content: vec![ContentBlock::text("initial reply")],
            usage: TokenUsage::default(),
            stop_reason: StopReason::EndTurn,
        },
    );
    for e in [&e1, &e2, &e3] {
        store.append(&s1, e).await?;
    }
    let short_prefix = s1.to_string()[..8].to_owned();

    let run_bin = |args: &[&str]| -> TestResult<String> {
        let out = Command::new(bin)
            .env_clear()
            .env("HOME", &home)
            .current_dir(&ws)
            .arg("--no-sandbox")
            .args(args)
            .output()?;
        let stdout = String::from_utf8(out.stdout)?;
        let stderr = String::from_utf8(out.stderr)?;
        assert!(
            out.status.success(),
            "cmd {args:?} failed:\nstdout: {stdout}\nstderr: {stderr}"
        );
        Ok(stdout)
    };

    let help = run_bin(&["--help"])?;
    for expected in [
        "exec",
        "resume",
        "review",
        "config",
        "doctor",
        "sandbox",
        "--full-auto",
        "--continue",
    ] {
        assert!(help.contains(expected), "help missing {expected}");
    }

    let model_show = run_bin(&["models", "show", "claude-sonnet-5-6"])?;
    assert!(model_show.contains("AnthropicMessages"));
    assert!(model_show.contains("1000000"));

    let cfg_show = run_bin(&["config", "show"])?;
    assert!(cfg_show.contains("claude-sonnet-5-6"));

    let doctor = run_bin(&["doctor"])?;
    assert!(doctor.contains("medal doctor diagnostics"));

    let sandbox_status = run_bin(&["sandbox", "status"])?;
    assert!(sandbox_status.contains("platform:"));
    assert!(sandbox_status.contains("os_sandbox:"));

    let renamed = run_bin(&["sessions", "rename", &short_prefix, "renamed", "task"])?;
    assert!(renamed.contains("renamed task"));

    let listed = run_bin(&["sessions", "list"])?;
    assert!(listed.contains("renamed task"));

    let export_path = ws.join("exported.md");
    let _ = run_bin(&[
        "sessions",
        "export",
        &short_prefix,
        "--output",
        export_path.to_str().ok_or("non-utf8 export")?,
    ])?;
    let exported_md = std::fs::read_to_string(&export_path)?;
    assert!(exported_md.contains("# renamed task"));
    assert!(exported_md.contains("initial reply"));

    let deleted = run_bin(&["sessions", "delete", &short_prefix])?;
    assert!(deleted.contains("Deleted session"));
    assert!(!sess_dir.join(format!("{s1}.jsonl")).exists());

    Ok(())
}

#[cfg(unix)]
#[test]
fn project_discovery_skips_external_symlinks() -> TestResult {
    use std::os::unix::fs::symlink;
    let root = tempdir()?;
    let home = root.path().join("home");
    let ws = root.path().join("workspace");
    let cmds = ws.join(".medal/commands");
    std::fs::create_dir_all(&cmds)?;
    let external = root.path().join("external");
    std::fs::create_dir(&external)?;
    let file = external.join("private.md");
    std::fs::write(&file, "private content")?;
    symlink(&file, ws.join("AGENTS.md"))?;
    std::fs::write(ws.join(".env"), "private environment")?;
    symlink(".env", ws.join("MEDAL.md"))?;
    symlink(&file, cmds.join("check.md"))?;
    symlink(&external, cmds.join("nested"))?;
    assert_eq!(
        medal_cli::memory::discover_memory_files(&home, &ws),
        Vec::new()
    );
    assert_eq!(
        medal_cli::commands::discover_custom_commands(&home, &ws),
        Vec::new()
    );
    Ok(())
}
