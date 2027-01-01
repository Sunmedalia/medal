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
        CommandAction::Rewound {
            restored_input: Some("Inspect lib.rs for lib.rs security".to_owned()),
        }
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
    // `/rewind last` 回退到 `/model local-switch-model` 之前的节点，因此分支模型随分叉正确回退为初始模型。
    assert_eq!(snap.model, "claude-sonnet-5-6");
    assert_eq!(ctrl.cfg.model_id, "claude-sonnet-5-6");
    assert_eq!(snap.rewind_points.len(), 2);
    let (synced, warnings) = ctrl.sync_after_fork_with_warnings().await?;
    assert_eq!(warnings, Vec::<String>::new());
    assert_eq!(synced.head_entry_id, snap.head_entry_id);
    assert_eq!(synced.rewind_points, snap.rewind_points);
    assert_eq!(ctrl.cfg.thinking, synced.thinking);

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
            provider: Some("anthropic".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: Some(std::fs::canonicalize(&ws)?.display().to_string()),
            thinking: None,
            policy_mode: None,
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

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn p0_p1_export_ephemeral_permissions_persist_bg_and_file_tracker_lifecycle() -> TestResult {
    let root = tempdir()?;
    let ws = root.path().join("repo");
    let medal_home = root.path().join("medal_home");
    std::fs::create_dir_all(&ws)?;
    std::fs::create_dir_all(&medal_home)?;
    std::fs::write(ws.join("notes.txt"), "hello tracked file\n")?;

    // 1. --ephemeral 会话支持 /export 并包含 ToolResults Markdown
    let eph_cli = Cli::parse_from([
        "medal",
        "-C",
        ws.to_str().ok_or("non-utf8 ws")?,
        "--ephemeral",
        "--no-sandbox",
        "--no-color",
        "--model",
        "claude-sonnet-5-6",
    ]);
    let eph_cfg = resolve_config(
        &eph_cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )?;
    let eph_provider = Arc::new(ScriptedProvider::new(vec![
        tool_step("c_eph_read", "read_file", &json!({"path": "notes.txt"}))?,
        text_step("read notes ok"),
    ]));
    let eph_wired = spawn_wired_session(&eph_cfg, eph_provider, None, None).await?;
    let mut eph_ctrl = SessionController::new(
        eph_wired,
        eph_cfg.clone(),
        None,
        None,
        ModelCatalog::builtin(),
    );
    let mut eph_out = Vec::new();
    let mut eph_renderer = TerminalRenderer::new(
        &mut eph_out,
        Theme::new(false),
        eph_cfg.catalog_entry.pricing,
    );
    eph_ctrl.wired.handle.prompt("read notes.txt").await?;
    let _ = drive_turn_rendered(
        &eph_ctrl.wired.handle,
        &mut eph_ctrl.wired.events,
        &mut eph_renderer,
        ApprovalHandler::AutoApprove,
        None,
    )
    .await?;
    assert_eq!(
        eph_ctrl
            .execute_slash("export", "ephemeral-export.md", &mut eph_renderer)
            .await?,
        CommandAction::Continue
    );
    let eph_md = std::fs::read_to_string(ws.join("ephemeral-export.md"))?;
    assert!(eph_md.contains("## Tool Results"), "{eph_md}");
    assert!(eph_md.contains("c_eph_read"), "{eph_md}");
    assert!(eph_md.contains("hello tracked file"), "{eph_md}");
    eph_ctrl.wired.shutdown().await;

    // 2. /permissions add & remove 持久化到 config.toml（保留注释）并实时生效；
    //    /bg 查看与 stop-all；FileReadTracker 跨 /model 存活并在 /rewind 时清空。
    let config_path = medal_home.join("config.toml");
    std::fs::write(
        &config_path,
        "# keep my user comment\n[models.local-a]\nprotocol = \"open_ai_chat\"\nbase_url = \"http://127.0.0.1:19991/v1\"\n\n[models.local-b]\nprotocol = \"open_ai_chat\"\nbase_url = \"http://127.0.0.1:19992/v1\"\n",
    )?;
    let glob = medal_cli::config::load_toml_file(&config_path)?;
    let sess_dir = root.path().join("sessions");
    let cli = Cli::parse_from([
        "medal",
        "-C",
        ws.to_str().ok_or("non-utf8 ws")?,
        "--session-dir",
        sess_dir.to_str().ok_or("non-utf8 sess")?,
        "--no-sandbox",
        "--no-color",
        "--model",
        "local-a",
    ]);
    let mut cfg = resolve_config(
        &cli,
        glob.clone(),
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )?;
    cfg.medal_home = medal_home.clone();
    cfg.cache_path = medal_home.join("cache/models.dev.json");

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_step("c_read_track", "read_file", &json!({"path": "notes.txt"}))?,
        tool_step(
            "c_bg_start",
            "shell_bg_start",
            &json!({"command": "sleep 30"}),
        )?,
        text_step("read and started bg"),
    ]));
    let wired = spawn_wired_session(&cfg, provider, None, None).await?;
    let tracker = wired.file_tracker();
    let bg_mgr = wired.bg_shell_manager();
    let mut ctrl = SessionController::with_auth_and_issues(
        wired,
        cfg.clone(),
        glob,
        None,
        ModelCatalog::builtin(),
        AuthStore::default(),
        true,
        Vec::new(),
    );
    let mut out_buf = Vec::new();
    let mut renderer =
        TerminalRenderer::new(&mut out_buf, Theme::new(false), cfg.catalog_entry.pricing);

    ctrl.wired.handle.prompt("read and launch bg").await?;
    let _ = drive_turn_rendered(
        &ctrl.wired.handle,
        &mut ctrl.wired.events,
        &mut renderer,
        ApprovalHandler::AutoApprove,
        None,
    )
    .await?;

    // FileReadTracker 已记录 notes.txt
    assert_eq!(tracker.len(), 1);

    // /bg 展示活跃后台任务，/bg stop-all 停止全部后台任务
    assert_eq!(
        ctrl.execute_slash("bg", "", &mut renderer).await?,
        CommandAction::Continue
    );
    assert_eq!(bg_mgr.running_count().await, 1);
    assert_eq!(
        ctrl.execute_slash("bg", "stop-all", &mut renderer).await?,
        CommandAction::Continue
    );
    assert_eq!(bg_mgr.running_count().await, 0);

    // /model 热切换后 FileReadTracker 必须存活不被静默重置
    assert_eq!(
        ctrl.execute_slash("model", "local-b", &mut renderer)
            .await?,
        CommandAction::Continue
    );
    assert_eq!(
        tracker.len(),
        1,
        "FileReadTracker must survive /model switch"
    );

    // /permissions add 持久化并保留注释，且实时反映到 /tools
    assert_eq!(
        ctrl.execute_slash(
            "permissions",
            "add deny process_exec shell_exec",
            &mut renderer
        )
        .await?,
        CommandAction::Continue
    );
    assert_eq!(ctrl.cfg.policy_rules.len(), 1);
    let saved_after_add = std::fs::read_to_string(&config_path)?;
    assert!(
        saved_after_add.contains("# keep my user comment"),
        "{saved_after_add}"
    );
    assert!(saved_after_add.contains("shell_exec"), "{saved_after_add}");
    assert_eq!(
        ctrl.execute_slash("tools", "", &mut renderer).await?,
        CommandAction::Continue
    );

    // /permissions remove 1 移除规则并继续保留注释
    assert_eq!(
        ctrl.execute_slash("permissions", "remove 1", &mut renderer)
            .await?,
        CommandAction::Continue
    );
    assert_eq!(ctrl.cfg.policy_rules.len(), 0);
    let saved_after_rm = std::fs::read_to_string(&config_path)?;
    assert!(
        saved_after_rm.contains("# keep my user comment"),
        "{saved_after_rm}"
    );
    assert!(
        !saved_after_rm.contains("[[policy_rules]]"),
        "{saved_after_rm}"
    );

    // /rewind 成功后清空 FileReadTracker 并返回被回退轮次的原始用户输入
    assert_eq!(
        ctrl.execute_slash("rewind", "last", &mut renderer).await?,
        CommandAction::Rewound {
            restored_input: Some("read and launch bg".to_owned()),
        }
    );
    assert!(
        tracker.is_empty(),
        "FileReadTracker must be cleared after /rewind"
    );

    let out_text = String::from_utf8(out_buf)?;
    assert!(
        out_text.contains("Background shell jobs (1 total, 1 active)"),
        "{out_text}"
    );
    assert!(
        out_text.contains("stopped 1 running background shell job(s)"),
        "{out_text}"
    );
    assert!(out_text.contains("policy=deny"), "{out_text}");

    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn resume_restores_provider_model_effort_mode_todos_fork_and_handles_auth_fallback()
-> Result<(), Box<dyn std::error::Error>> {
    use medal_cli::config::{CustomModelConfig, ResumeConfig};
    use medal_core::ThinkingConfig;
    use medal_protocol::{TodoItem, TodoStatus};
    use medal_provider::WireProtocol;

    let tmp = tempdir()?;
    let ws = tmp.path().join("ws");
    let sess_dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&ws)?;
    std::fs::create_dir_all(&sess_dir)?;

    let store = JsonlSessionStore::new(&sess_dir);

    // 1. Persisted session with custom local provider + BypassApprovals + disabled thinking + todos + forkable history
    let target_sid = SessionId::new();
    let e1 = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: "local-a".to_owned(),
            provider: Some("local-gw-a".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: Some(std::fs::canonicalize(&ws)?.display().to_string()),
            thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::High)),
            policy_mode: Some(PolicyMode::AutoEdit),
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        2_000,
        EntryPayload::TodoListUpdated {
            items: vec![TodoItem {
                id: "1".to_owned(),
                content: "finish pillar wiring".to_owned(),
                status: TodoStatus::InProgress,
            }],
        },
    );
    let e3 = SessionEntry::new(
        Some(e2.id),
        3_000,
        EntryPayload::ModelChanged {
            previous: "local-a".to_owned(),
            current: "local-b".to_owned(),
            provider: Some("local-gw-b".to_owned()),
        },
    );
    let e4 = SessionEntry::new(
        Some(e3.id),
        4_000,
        EntryPayload::ThinkingChanged {
            thinking: ThinkingConfig::disabled(),
        },
    );
    let e5 = SessionEntry::new(
        Some(e4.id),
        5_000,
        EntryPayload::PolicyModeChanged {
            previous: PolicyMode::AutoEdit,
            current: PolicyMode::Yolo,
        },
    );
    for entry in [&e1, &e2, &e3, &e4, &e5] {
        store.append(&target_sid, entry).await?;
    }

    // 1b. Persisted session saved in BypassApprovals (--full-auto): under --no-sandbox it must clamp to Standard
    let bypass_sid = SessionId::new();
    store
        .append(
            &bypass_sid,
            &SessionEntry::new(
                None,
                5_500,
                EntryPayload::SessionCreated {
                    model: "local-a".to_owned(),
                    provider: Some("local-gw-a".to_owned()),
                    system_prompt: "sys".to_owned(),
                    workspace_root: Some(std::fs::canonicalize(&ws)?.display().to_string()),
                    thinking: None,
                    policy_mode: Some(PolicyMode::BypassApprovals),
                },
            ),
        )
        .await?;

    // 2. Persisted session whose model requires missing credentials (hermetic: custom non-local HTTPS gateway)
    let missing_auth_sid = SessionId::new();
    let m1 = SessionEntry::new(
        None,
        6_000,
        EntryPayload::SessionCreated {
            model: "corp-private-model".to_owned(),
            provider: Some("corp-unauthed".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: Some(std::fs::canonicalize(&ws)?.display().to_string()),
            thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::Low)),
            policy_mode: Some(PolicyMode::Yolo),
        },
    );
    store.append(&missing_auth_sid, &m1).await?;

    let mut global = FileConfig::default();
    global.models.insert(
        "local-a".to_owned(),
        CustomModelConfig {
            provider: Some("local-gw-a".to_owned()),
            protocol: Some(WireProtocol::OpenAiChat),
            base_url: Some("http://127.0.0.1:18081/v1".to_owned()),
            supports_thinking: Some(true),
            ..CustomModelConfig::default()
        },
    );
    global.models.insert(
        "local-b".to_owned(),
        CustomModelConfig {
            provider: Some("local-gw-b".to_owned()),
            protocol: Some(WireProtocol::OpenAiChat),
            base_url: Some("http://127.0.0.1:18082/v1".to_owned()),
            supports_thinking: Some(true),
            ..CustomModelConfig::default()
        },
    );
    global.models.insert(
        "corp-private-model".to_owned(),
        CustomModelConfig {
            provider: Some("corp-unauthed".to_owned()),
            protocol: Some(WireProtocol::OpenAiChat),
            base_url: Some("https://unauthed.corp.invalid/v1".to_owned()),
            api_key_env: Some("MEDAL_TEST_NONEXISTENT_CORP_KEY".to_owned()),
            supports_thinking: Some(true),
            ..CustomModelConfig::default()
        },
    );

    let cli = Cli::parse_from([
        "medal",
        "--workspace",
        ws.to_str().unwrap(),
        "--session-dir",
        sess_dir.to_str().unwrap(),
        "--no-sandbox",
        "--model",
        "local-a",
    ]);
    let catalog = ModelCatalog::builtin();
    let cfg = resolve_config(&cli, Some(global.clone()), None, &catalog, false, |_| None)?;

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let wired = spawn_wired_session(&cfg, provider, None, None).await?;
    let mut ctrl = SessionController::new(wired, cfg, Some(global), None, catalog);

    // A) Auto-restore model, provider, disabled thinking, DangerouslyBypassAll, and hydrated TodoStore
    let mut out_a = Vec::new();
    let mut sink_a = TerminalRenderer::new(&mut out_a, Theme::new(false), None);
    ctrl.switch_session(target_sid, None, &mut sink_a).await?;
    assert_eq!(ctrl.cfg.model_id, "local-b");
    assert_eq!(ctrl.cfg.catalog_entry.provider_id, "local-gw-b");
    assert_eq!(ctrl.cfg.thinking, ThinkingConfig::disabled());
    assert_eq!(ctrl.policy_mode, PolicyMode::Yolo);
    assert_eq!(ctrl.cfg.policy_mode, PolicyMode::Yolo);
    assert_eq!(ctrl.wired.todo_store().get().len(), 1);
    assert_eq!(
        ctrl.wired.todo_store().get()[0].content,
        "finish pillar wiring"
    );

    // A2) BypassApprovals (--full-auto) under --no-sandbox must clamp to Standard with warning
    let mut out_a2 = Vec::new();
    let mut sink_a2 = TerminalRenderer::new(&mut out_a2, Theme::new(false), None);
    ctrl.switch_session(bypass_sid, None, &mut sink_a2).await?;
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);
    let text_a2 = String::from_utf8(out_a2)?;
    assert!(
        text_a2.contains("OS sandbox"),
        "expected sandbox clamp notice for BypassApprovals under --no-sandbox: {text_a2}"
    );

    // B) restore_bypass_modes = false clamps DangerouslyBypassAll -> Standard with warning notice
    ctrl.cfg.resume = ResumeConfig {
        restore_bypass_modes: false,
        ..ResumeConfig::default()
    };
    let mut out_b = Vec::new();
    let mut sink_b = TerminalRenderer::new(&mut out_b, Theme::new(false), None);
    ctrl.switch_session(target_sid, None, &mut sink_b).await?;
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);
    let text_b = String::from_utf8(out_b)?;
    assert!(
        text_b.contains("clamped"),
        "expected clamp notice: {text_b}"
    );

    // C) Missing auth on resumed session falls back to current working provider with warning (never aborts /resume)
    let mut out_c = Vec::new();
    let mut sink_c = TerminalRenderer::new(&mut out_c, Theme::new(false), None);
    ctrl.switch_session(missing_auth_sid, None, &mut sink_c)
        .await?;
    assert_eq!(ctrl.wired.session_id, missing_auth_sid);
    // Kept working local-gw-b/local-b instead of failing or dropping provider_ready
    assert_eq!(ctrl.cfg.model_id, "local-b");
    assert_eq!(ctrl.cfg.catalog_entry.provider_id, "local-gw-b");
    assert!(ctrl.provider_ready);
    assert_eq!(
        ctrl.cfg.thinking,
        ThinkingConfig::adaptive(ReasoningEffort::Low)
    );
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);
    let text_c = String::from_utf8(out_c)?;
    assert!(
        text_c.contains("no configured credentials"),
        "expected auth fallback warning: {text_c}"
    );
    assert!(
        text_c.contains("clamped"),
        "expected bypass clamp warning: {text_c}"
    );

    // D) Forking to e2 restores pre-e3 state (local-gw-a / local-a / High / AutoEdit)
    ctrl.cfg.resume = ResumeConfig::default();
    let mut out_d = Vec::new();
    let mut sink_d = TerminalRenderer::new(&mut out_d, Theme::new(false), None);
    ctrl.switch_session(target_sid, Some(e2.id), &mut sink_d)
        .await?;
    assert_eq!(ctrl.cfg.model_id, "local-a");
    assert_eq!(ctrl.cfg.catalog_entry.provider_id, "local-gw-a");
    assert_eq!(
        ctrl.cfg.thinking,
        ThinkingConfig::adaptive(ReasoningEffort::High)
    );
    assert_eq!(ctrl.policy_mode, PolicyMode::AutoEdit);
    assert_eq!(ctrl.wired.todo_store().get().len(), 1);

    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn reload_from_disk_syncs_resume_tui_expand_and_guardrails()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempdir()?;
    let ws = tmp.path().join("ws");
    let sess_dir = tmp.path().join("sessions");
    let cfg_path = tmp.path().join("explicit.toml");
    std::fs::create_dir_all(&ws)?;
    std::fs::create_dir_all(&sess_dir)?;
    std::fs::write(&cfg_path, "max_turn_steps = 12\n")?;

    let cli = Cli::parse_from([
        "medal",
        "--workspace",
        ws.to_str().unwrap(),
        "--session-dir",
        sess_dir.to_str().unwrap(),
        "--config",
        cfg_path.to_str().unwrap(),
        "--no-sandbox",
    ]);
    let catalog = ModelCatalog::builtin();
    let initial_file = medal_cli::config::load_toml_file(&cfg_path)?;
    let cfg = resolve_config(&cli, None, initial_file.clone(), &catalog, false, |k| {
        (k == "ANTHROPIC_API_KEY").then(|| "sk-test-reload".to_owned())
    })?;
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let wired = spawn_wired_session(&cfg, provider, None, None).await?;
    let mut ctrl = SessionController::new(wired, cfg, None, initial_file, catalog);

    std::fs::write(
        &cfg_path,
        r"
max_turn_steps = 0
max_turn_duration_secs = 900
subagent_timeout_secs = 0
max_provider_retries = 9
max_token_continuations = 4
max_todo_closure_nudges = 1
doom_loop_warn_threshold = 2
doom_loop_break_threshold = 4
max_consecutive_error_steps = 6
synthesize_on_max_steps = false
strict_read_before_edit = false

[resume]
restore_bypass_modes = false

[tui.expand]
peek_command_lines = 15
peek_output_lines = 32
peek_output_step = 48
peek_output_max_lines = 180
",
    )?;

    ctrl.reload_from_disk(None).await?;
    assert_eq!(ctrl.cfg.config_warnings, Vec::<String>::new());
    assert_eq!(ctrl.cfg.max_turn_steps, None);
    assert_eq!(ctrl.cfg.max_turn_duration_secs, Some(900));
    assert_eq!(ctrl.cfg.subagent_timeout_secs, None);
    assert_eq!(ctrl.cfg.max_provider_retries, 9);
    assert_eq!(ctrl.cfg.max_token_continuations, 4);
    assert_eq!(ctrl.cfg.max_todo_closure_nudges, 1);
    assert_eq!(ctrl.cfg.doom_loop_warn_threshold, 2);
    assert_eq!(ctrl.cfg.doom_loop_break_threshold, 4);
    assert_eq!(ctrl.cfg.max_consecutive_error_steps, 6);
    assert!(!ctrl.cfg.synthesize_on_max_steps);
    assert!(!ctrl.cfg.strict_read_before_edit);
    assert!(!ctrl.cfg.resume.restore_bypass_modes);
    assert_eq!(ctrl.cfg.tui_expand.peek_command_lines, 15);
    assert_eq!(ctrl.cfg.tui_expand.peek_output_lines, 32);
    assert_eq!(ctrl.cfg.tui_expand.peek_output_step, 48);
    assert_eq!(ctrl.cfg.tui_expand.peek_output_max_lines, 180);

    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn slash_sandbox_updates_policy_live_and_config_accepts_new_sandbox_keys() -> TestResult {
    let dir = tempdir()?;
    let extra_write = dir.path().join("extra-cache");
    let extra_read = dir.path().join("kube-cfg");
    let sock_file = dir.path().join("fake-docker.sock");
    std::fs::create_dir_all(&extra_write)?;
    std::fs::write(&extra_read, "apiVersion: v1\n")?;
    std::fs::write(&sock_file, "")?;

    let cfg_path = dir.path().join("medal.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
[sandbox_policy]
allow_git_write = false
allow_read_paths = ["{}"]
allow_unix_sockets = ["{}"]
"#,
            extra_read.display(),
            sock_file.display()
        ),
    )?;

    let cli = Cli::parse_from([
        "medal",
        "-C",
        dir.path().to_str().ok_or("utf8")?,
        "--config",
        cfg_path.to_str().ok_or("utf8")?,
        "--ephemeral",
        "--no-sandbox",
    ]);
    let catalog = ModelCatalog::builtin();
    let file_cfg = medal_cli::config::load_toml_file(&cfg_path)?;
    let cfg = resolve_config(&cli, None, file_cfg.clone(), &catalog, false, |k| {
        (k == "ANTHROPIC_API_KEY").then(|| "sk-test-sbx".to_owned())
    })?;
    assert_eq!(cfg.config_warnings, Vec::<String>::new());
    assert_eq!(cfg.sandbox_prefs.allow_read_paths, vec![extra_read.clone()]);
    assert_eq!(
        cfg.sandbox_prefs.allow_unix_sockets,
        vec![sock_file.clone()]
    );

    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let wired = spawn_wired_session(&cfg, provider, None, None).await?;
    let mut ctrl = SessionController::new(wired, cfg, None, file_cfg, catalog);

    let mut out = Vec::new();
    {
        let mut renderer = TerminalRenderer::new(&mut out, Theme::new(false), None);
        ctrl.execute_slash("sandbox", "status", &mut renderer)
            .await?;
        ctrl.execute_slash("sandbox", "git-write on", &mut renderer)
            .await?;
        ctrl.execute_slash(
            "sandbox",
            &format!("allow-write {}", extra_write.display()),
            &mut renderer,
        )
        .await?;
    }
    let status_text = String::from_utf8(out)?;
    assert!(status_text.contains("Effective OS sandbox boundaries:"));
    assert!(ctrl.cfg.sandbox_prefs.allow_git_write);
    assert_ne!(
        ctrl.cfg.sandbox_prefs.extra_writable_paths,
        Vec::<std::path::PathBuf>::new()
    );

    // 拒绝不安全的根目录 `/`
    let mut err_buf = Vec::new();
    let err = {
        let mut renderer = TerminalRenderer::new(&mut err_buf, Theme::new(false), None);
        ctrl.execute_slash("sandbox", "allow-write /", &mut renderer)
            .await
            .unwrap_err()
    };
    assert!(err.to_string().contains("refusing unsafe writable path"));

    // `/sandbox reset` 恢复至磁盘配置基线
    let mut reset_buf = Vec::new();
    {
        let mut renderer = TerminalRenderer::new(&mut reset_buf, Theme::new(false), None);
        ctrl.execute_slash("sandbox", "reset", &mut renderer)
            .await?;
    }
    assert!(!ctrl.cfg.sandbox_prefs.allow_git_write);
    assert_eq!(
        ctrl.cfg.sandbox_prefs.extra_writable_paths,
        Vec::<std::path::PathBuf>::new()
    );
    assert_eq!(ctrl.cfg.sandbox_prefs.allow_read_paths, vec![extra_read]);

    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn skills_end_to_end_discovery_load_skill_and_hot_reload() -> TestResult {
    let tmp = tempdir()?;
    let ws = tmp.path().join("workspace");
    let sess_dir = tmp.path().join("sessions");
    std::fs::create_dir_all(ws.join(".git"))?;
    std::fs::create_dir_all(ws.join(".medal/skills/release-check/references"))?;
    std::fs::write(
        ws.join(".medal/skills/release-check/SKILL.md"),
        "---\nname: release-check\ndescription: Verify release readiness\nmode: bypass-approvals\n---\nAlways check CHANGELOG and run cargo test for $ARGUMENTS.",
    )?;
    std::fs::write(
        ws.join(".medal/skills/release-check/references/checklist.md"),
        "1. Verify Cargo.toml version\n2. Run cargo clippy\n",
    )?;

    let cli = Cli::parse_from([
        "medal",
        "-C",
        ws.to_str().ok_or("non-utf8 path")?,
        "--session-dir",
        sess_dir.to_str().ok_or("non-utf8 path")?,
        "--no-sandbox",
        "--ephemeral",
    ]);
    let catalog = ModelCatalog::builtin();
    let cfg = resolve_config(&cli, None, None, &catalog, false, |k| {
        (k == "ANTHROPIC_API_KEY").then(|| "sk-test-skills".to_owned())
    })?;
    assert!(cfg.system_prompt.contains("<available_skills>"));
    assert!(cfg.system_prompt.contains("- name: release-check"));

    let provider = Arc::new(ScriptedProvider::new(vec![
        // Turn 1: model calls `load_skill` for `release-check`, then finishes.
        tool_step(
            "tc_skill_1",
            "load_skill",
            &serde_json::json!({ "name": "release-check" }),
        )?,
        text_step("loaded skill instructions"),
        // Turn 2: after hot reload, model calls `load_skill` on newly created skill.
        tool_step(
            "tc_skill_2",
            "load_skill",
            &serde_json::json!({ "name": "hot-added" }),
        )?,
        text_step("loaded hot-added skill"),
    ]));
    let wired = spawn_wired_session(&cfg, Arc::clone(&provider) as _, None, None).await?;
    let mut ctrl = SessionController::new(wired, cfg, None, None, catalog);

    let mut out_buf = Vec::new();
    let mut renderer = TerminalRenderer::new(&mut out_buf, Theme::new(false), None);

    // `/skills list` & `/skills show release-check`
    assert_eq!(
        ctrl.execute_slash("skills", "list", &mut renderer).await?,
        CommandAction::Continue
    );
    assert_eq!(
        ctrl.execute_slash("skills", "show release-check", &mut renderer)
            .await?,
        CommandAction::Continue
    );

    // Direct `/<skill-name>` invocation respects untrusted project skill mode stripping.
    let action = ctrl
        .execute_slash("release-check", "v0.0.6", &mut renderer)
        .await?;
    match action {
        CommandAction::SubmitPrompt {
            prompt,
            label,
            temporary_mode,
            ..
        } => {
            assert_eq!(label.as_deref(), Some("skill:release-check"));
            assert!(temporary_mode.is_none());
            assert!(prompt.contains("Always check CHANGELOG and run cargo test for v0.0.6."));
            assert!(prompt.contains("references/checklist.md"));
        }
        other => return Err(format!("unexpected action: {other:?}").into()),
    }

    // Turn 1: run prompt so model executes `load_skill`
    ctrl.wired.handle.prompt("prepare release").await?;
    let stop1 = drive_turn_rendered(
        &ctrl.wired.handle,
        &mut ctrl.wired.events,
        &mut renderer,
        ApprovalHandler::DenyAll,
        None,
    )
    .await?;
    assert_eq!(stop1, StopReason::EndTurn);

    // Add a new project skill and hot-reload via `/skills reload`
    std::fs::create_dir_all(ws.join(".medal/skills/hot-added"))?;
    std::fs::write(
        ws.join(".medal/skills/hot-added/SKILL.md"),
        "---\ndescription: Hot reloaded skill\n---\nHot reloaded body.",
    )?;
    assert_eq!(
        ctrl.execute_slash("skills", "reload", &mut renderer)
            .await?,
        CommandAction::Continue
    );
    assert!(ctrl.registry.lookup("hot-added").is_some());
    assert!(ctrl.registry.lookup("skill:hot-added").is_some());

    // Turn 2: model sees updated `<available_skills>` and successfully calls `load_skill("hot-added")`
    ctrl.wired.handle.prompt("use hot-added").await?;
    let stop2 = drive_turn_rendered(
        &ctrl.wired.handle,
        &mut ctrl.wired.events,
        &mut renderer,
        ApprovalHandler::DenyAll,
        None,
    )
    .await?;
    assert_eq!(stop2, StopReason::EndTurn);

    let reqs = provider.recorded_requests().await;
    assert_eq!(reqs.len(), 4);
    assert!(reqs[0].system_prompt.contains("- name: release-check"));
    assert!(!reqs[0].system_prompt.contains("- name: hot-added"));
    assert!(reqs[2].system_prompt.contains("- name: hot-added"));

    let out_text = String::from_utf8(out_buf)?;
    assert!(out_text.contains("Discovered Agent Skills"));
    assert!(out_text.contains("Skill: release-check"));
    assert!(out_text.contains("ignoring mode 'bypass-approvals' in untrusted project skill"));
    assert!(out_text.contains("[ok] load_skill"));
    assert!(out_text.contains("reloaded"));

    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn agent_skills_zero_to_external_hot_reload_preserves_policy_mode_and_sandbox() -> TestResult
{
    let root = tempdir()?;
    let repo = root.path().join("repo");
    let ws = repo.join("crates/app");
    let sess_dir = root.path().join("sessions");
    std::fs::create_dir_all(repo.join(".git"))?;
    std::fs::create_dir_all(&ws)?;
    std::fs::create_dir_all(&sess_dir)?;

    let cli = Cli::parse_from([
        "medal",
        "-C",
        ws.to_str().ok_or("non-utf8 path")?,
        "--session-dir",
        sess_dir.to_str().ok_or("non-utf8 path")?,
        "--no-sandbox",
        "--ephemeral",
    ]);
    let catalog = ModelCatalog::builtin();
    let mut cfg = resolve_config(&cli, None, None, &catalog, false, |k| {
        (k == "ANTHROPIC_API_KEY").then(|| "sk-test-skills-reload".to_owned())
    })?;
    // Ensure isolated medal_home so host user skills don't interfere with zero-skill startup.
    cfg.medal_home = root.path().join("empty_home/.medal");
    cfg.skills.clear();
    cfg.system_prompt = medal_cli::memory::compose_system_prompt_with_skills(
        &cfg.base_system_prompt,
        cfg.append_system_prompt.as_deref(),
        &cfg.memory_files,
        &cfg.skills,
    );

    let ext_skill_dir = repo.join(".medal/skills/ext-check");
    let ext_ref_path = ext_skill_dir.join("references/note.md");

    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_step(
            "tc_ext_1",
            "load_skill",
            &serde_json::json!({ "name": "ext-check" }),
        )?,
        tool_step(
            "tc_ext_2",
            "read_file",
            &serde_json::json!({ "path": ext_ref_path.to_string_lossy() }),
        )?,
        text_step("loaded external skill and ref"),
    ]));
    let wired = spawn_wired_session(&cfg, Arc::clone(&provider) as _, None, None).await?;
    let mut ctrl = SessionController::new(wired, cfg, None, None, catalog);

    let mut out_buf = Vec::new();
    let mut renderer = TerminalRenderer::new(&mut out_buf, Theme::new(false), None);

    // Switch to Plan mode before reload; runtime reconfigure must preserve Plan mode.
    assert_eq!(
        ctrl.execute_slash("mode", "plan", &mut renderer).await?,
        CommandAction::Continue
    );
    assert_eq!(ctrl.policy_mode, PolicyMode::Plan);

    // Create a skill in the parent git root (outside `workspace_root`, so it requires external RO root).
    std::fs::create_dir_all(ext_skill_dir.join("references"))?;
    std::fs::write(
        ext_skill_dir.join("SKILL.md"),
        "---\ndescription: Parent repo skill\n---\nRead bundled note.",
    )?;
    std::fs::write(&ext_ref_path, "external reference content")?;

    assert_eq!(
        ctrl.execute_slash("skills", "reload", &mut renderer)
            .await?,
        CommandAction::Continue
    );
    assert_eq!(ctrl.policy_mode, PolicyMode::Plan);
    assert_eq!(ctrl.cfg.policy_mode, PolicyMode::Plan);

    ctrl.wired.handle.prompt("load ext-check").await?;
    let stop = drive_turn_rendered(
        &ctrl.wired.handle,
        &mut ctrl.wired.events,
        &mut renderer,
        ApprovalHandler::DenyAll,
        None,
    )
    .await?;
    assert_eq!(stop, StopReason::EndTurn);

    let out_text = String::from_utf8(out_buf)?;
    assert!(out_text.contains("[ok] load_skill"));
    assert!(out_text.contains("[ok] read_file"));
    assert!(out_text.contains("applied to current session"));

    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn yolo_mode_confirmation_sandbox_toggle_and_rewind_restores_input_with_lazy_session()
-> TestResult {
    let tmp = tempfile::tempdir()?;
    let ws = tmp.path().join("ws");
    let session_dir = tmp.path().join("sessions");
    std::fs::create_dir_all(&ws)?;
    let catalog = ModelCatalog::builtin();

    // 1. CLI --yolo and --dangerously-skip-permissions both disable OS sandbox & set PolicyMode::Yolo
    let cli_yolo =
        Cli::try_parse_from(["medal", "-C", ws.to_str().unwrap(), "--yolo", "--no-color"])?;
    let cfg_yolo = resolve_config(&cli_yolo, None, None, &catalog, false, |_| None)?;
    assert_eq!(cfg_yolo.policy_mode, PolicyMode::Yolo);
    assert!(!cfg_yolo.sandbox_enabled);

    let cli_skip_perms = Cli::try_parse_from([
        "medal",
        "-C",
        ws.to_str().unwrap(),
        "--dangerously-skip-permissions",
        "--no-color",
    ])?;
    let cfg_skip_perms = resolve_config(&cli_skip_perms, None, None, &catalog, false, |_| None)?;
    assert_eq!(cfg_skip_perms.policy_mode, PolicyMode::Yolo);
    assert!(!cfg_skip_perms.sandbox_enabled);

    let cli_ro_yolo = Cli::try_parse_from([
        "medal",
        "-C",
        ws.to_str().unwrap(),
        "--sandbox",
        "read-only",
        "--yolo",
    ])?;
    assert!(resolve_config(&cli_ro_yolo, None, None, &catalog, false, |_| None).is_err());

    // 2. Opening a fresh session does NOT persist anything on disk until first user message
    let cli = Cli::try_parse_from([
        "medal",
        "-C",
        ws.to_str().unwrap(),
        "--session-dir",
        session_dir.to_str().unwrap(),
        "--no-color",
    ])?;
    let cfg = resolve_config(&cli, None, None, &catalog, false, |_| None)?;
    assert!(cfg.sandbox_enabled);
    assert_eq!(cfg.policy_mode, PolicyMode::Standard);

    let provider = Arc::new(ScriptedProvider::new(vec![text_step("first reply")]));
    let wired = spawn_wired_session(&cfg, Arc::clone(&provider) as _, None, None).await?;
    let mut ctrl = SessionController::new(wired, cfg, None, None, catalog);

    let store = JsonlSessionStore::new(&session_dir);
    assert!(
        store.list_sessions().await?.is_empty(),
        "brand new session must not write disk file before first message"
    );

    // 3. First /yolo requires confirmation; confirming disables OS sandbox; /yolo off restores OS sandbox
    let mut out = Vec::new();
    let mut renderer = TerminalRenderer::new(&mut out, Theme::new(false), None);
    assert_eq!(
        ctrl.execute_slash("yolo", "", &mut renderer).await?,
        CommandAction::ConfirmAndEnableYolo
    );
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);
    assert!(ctrl.cfg.sandbox_enabled);

    ctrl.enable_yolo_live(&mut renderer).await?;
    assert!(ctrl.yolo_confirmed);
    assert_eq!(ctrl.policy_mode, PolicyMode::Yolo);
    assert!(!ctrl.cfg.sandbox_enabled);

    // Toggling off restores Standard + OS sandbox
    assert_eq!(
        ctrl.execute_slash("yolo", "off", &mut renderer).await?,
        CommandAction::Continue
    );
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);
    assert!(ctrl.cfg.sandbox_enabled);

    // Second /yolo toggles immediately without re-prompting
    assert_eq!(
        ctrl.execute_slash("yolo", "", &mut renderer).await?,
        CommandAction::Continue
    );
    assert_eq!(ctrl.policy_mode, PolicyMode::Yolo);
    assert!(!ctrl.cfg.sandbox_enabled);

    // Still no session file on disk after mode switches without sending a message!
    assert_eq!(store.list_sessions().await?.len(), 0);

    // 4. Sending first message creates the disk session and /rewind last restores the full input
    let original_prompt = "line one of task\nline two with details";
    ctrl.wired.handle.prompt(original_prompt).await?;
    let stop = drive_turn_rendered(
        &ctrl.wired.handle,
        &mut ctrl.wired.events,
        &mut renderer,
        ApprovalHandler::AutoApprove,
        None,
    )
    .await?;
    assert_eq!(stop, StopReason::EndTurn);

    let saved = store.list_sessions().await?;
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].id, ctrl.wired.session_id);

    let rewind_act = ctrl.execute_slash("rewind", "last", &mut renderer).await?;
    assert_eq!(
        rewind_act,
        CommandAction::Rewound {
            restored_input: Some(original_prompt.to_owned()),
        }
    );

    ctrl.wired.shutdown().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn workspace_snapshots_survive_resume_and_only_restore_selected_branch() -> TestResult {
    let root = tempdir()?;
    let ws = root.path().join("work");
    let sessions = root.path().join("sessions");
    std::fs::create_dir(&ws)?;
    let edited = ws.join("a.txt");
    let created = ws.join("z.txt");
    std::fs::write(&edited, "old\r\n")?;
    let cli = Cli::try_parse_from([
        "medal",
        "-C",
        ws.to_str().unwrap(),
        "--session-dir",
        sessions.to_str().unwrap(),
        "--no-sandbox",
        "--no-memory",
        "--no-skills",
    ])?;
    let cfg = resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |_| None)?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_step("r", "read_file", &json!({"path":"a.txt"}))?,
        tool_step(
            "e",
            "edit_file",
            &json!({"path":"a.txt","old_text":"old","new_text":"first"}),
        )?,
        text_step("one"),
        tool_step(
            "m",
            "multi_edit",
            &json!({"path":"a.txt","edits":[{"old_text":"first","new_text":"second"}]}),
        )?,
        tool_step(
            "w",
            "write_file",
            &json!({"path":"z.txt","content":"brand new"}),
        )?,
        text_step("two"),
    ]));
    let mut wired = spawn_wired_session(&cfg, provider.clone(), None, None).await?;
    let mut renderer = TerminalRenderer::new(Vec::new(), Theme::new(false), None);
    for prompt in ["first", "second"] {
        wired.handle.prompt(prompt).await?;
        let stop = drive_turn_rendered(
            &wired.handle,
            &mut wired.events,
            &mut renderer,
            ApprovalHandler::AutoApprove,
            None,
        )
        .await?;
        assert_eq!(stop, StopReason::EndTurn);
    }
    assert_eq!(std::fs::read_to_string(&edited)?, "second\r\n");
    assert_eq!(std::fs::read_to_string(&created)?, "brand new");
    let sid = wired.session_id;
    wired.shutdown().await;
    let wired = spawn_wired_session(&cfg, provider, Some(sid), None).await?;
    let mut ctrl = SessionController::with_auth_and_issues(
        wired,
        cfg,
        None,
        None,
        ModelCatalog::builtin(),
        AuthStore::default(),
        true,
        Vec::new(),
    );
    let mut output = Vec::new();
    let mut view = TerminalRenderer::new(&mut output, Theme::new(false), None);
    ctrl.execute_slash("changes", "list", &mut view).await?;
    ctrl.execute_slash("changes", "diff 1", &mut view).await?;
    let text = String::from_utf8(output)?;
    assert!(
        text.contains("a.txt")
            && text.contains("z.txt")
            && text.contains("-old")
            && text.contains("+second"),
        "{text}"
    );
    let checkpoint = sessions.join(format!("{sid}.snapshots/restore-v1.json"));
    std::fs::write(&checkpoint, b"{")?;
    let err = ctrl
        .execute_slash("changes", "forget", &mut renderer)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("/changes forget --confirm"));
    assert!(checkpoint.exists());
    assert!(
        ctrl.execute_slash("rewind", "last both --confirm", &mut renderer)
            .await
            .is_err()
    );
    ctrl.execute_slash("changes", "forget --confirm", &mut renderer)
        .await?;
    assert!(!checkpoint.exists());
    assert_eq!(ctrl.wired.handle.rewind_points().await?.len(), 2);
    assert_eq!(std::fs::read_to_string(&created)?, "brand new");
    ctrl.execute_slash("rewind", "last files", &mut renderer)
        .await?;
    assert_eq!(std::fs::read_to_string(&edited)?, "second\r\n");
    std::fs::write(&created, "user edit")?;
    let err = ctrl
        .execute_slash("rewind", "last both --confirm", &mut renderer)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("conflict"));
    assert_eq!(ctrl.wired.handle.rewind_points().await?.len(), 2);
    assert_eq!(std::fs::read_to_string(&edited)?, "second\r\n");
    assert_eq!(std::fs::read_to_string(&created)?, "user edit");
    std::fs::write(&created, "brand new")?;
    let digest = medal_store::sha256_hex(b"brand new");
    let blob = sessions
        .join(format!("{sid}.snapshots"))
        .join(&digest[..2])
        .join(format!("{digest}.bin"));
    std::fs::write(&blob, "corrupt")?;
    let err = ctrl
        .execute_slash("rewind", "last both --confirm", &mut renderer)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("integrity"));
    assert_eq!(std::fs::read_to_string(&edited)?, "second\r\n");
    assert_eq!(ctrl.wired.handle.rewind_points().await?.len(), 2);
    std::fs::write(&blob, "brand new")?;
    ctrl.execute_slash("changes", "restore 2 --confirm", &mut renderer)
        .await?;
    assert!(!created.exists());
    assert_eq!(ctrl.wired.handle.rewind_points().await?.len(), 2);
    // Matching a historical intermediate version alone does not prove that Medal restored it.
    std::fs::write(&edited, "first\r\n")?;
    assert!(
        ctrl.execute_slash("rewind", "1 files --confirm", &mut renderer)
            .await
            .is_err()
    );
    std::fs::write(&edited, "second\r\n")?;
    ctrl.execute_slash("rewind", "2 files --confirm", &mut renderer)
        .await?;
    assert_eq!(std::fs::read_to_string(&edited)?, "first\r\n");
    let mut partial = Vec::new();
    let mut view = TerminalRenderer::new(&mut partial, Theme::new(false), None);
    ctrl.execute_slash("changes", "diff 1", &mut view).await?;
    assert!(String::from_utf8(partial)?.contains("+first"));
    let action = ctrl
        .execute_slash("rewind", "2 both --confirm", &mut renderer)
        .await?;
    assert_eq!(
        action,
        CommandAction::Rewound {
            restored_input: Some("second".into())
        }
    );
    assert_eq!(ctrl.wired.handle.rewind_points().await?.len(), 1);
    assert_eq!(std::fs::read_to_string(&edited)?, "first\r\n");
    ctrl.execute_slash("rewind", "1 files --confirm", &mut renderer)
        .await?;
    assert_eq!(std::fs::read_to_string(&edited)?, "old\r\n");
    assert_eq!(ctrl.wired.handle.rewind_points().await?.len(), 1);
    ctrl.wired.shutdown().await;
    let dir = sessions.join(format!("{sid}.snapshots"));
    assert!(dir.is_dir());
    JsonlSessionStore::new(&sessions)
        .delete_session(&sid)
        .await?;
    assert!(!dir.exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn ephemeral_snapshots_respect_read_only_and_require_confirmation() -> TestResult {
    let root = tempdir()?;
    let sessions = root.path().join("sessions");
    let file = root.path().join("new.txt");
    let cli = Cli::try_parse_from([
        "medal",
        "-C",
        root.path().to_str().unwrap(),
        "--ephemeral",
        "--session-dir",
        sessions.to_str().unwrap(),
        "--no-sandbox",
        "--no-memory",
        "--no-skills",
    ])?;
    let catalog = ModelCatalog::builtin();
    let cfg = resolve_config(&cli, None, None, &catalog, false, |_| None)?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_step(
            "create",
            "write_file",
            &json!({"path":"new.txt","content":"content"}),
        )?,
        text_step("done"),
    ]));
    let mut wired = spawn_wired_session(&cfg, provider, None, None).await?;
    let mut renderer = TerminalRenderer::new(Vec::new(), Theme::new(false), None);
    wired.handle.prompt("create file").await?;
    drive_turn_rendered(
        &wired.handle,
        &mut wired.events,
        &mut renderer,
        ApprovalHandler::AutoApprove,
        None,
    )
    .await?;
    let mut ctrl = SessionController::new(wired, cfg, None, None, catalog);
    assert!(
        ctrl.execute_slash("changes", "restore 1", &mut renderer)
            .await
            .is_err()
    );
    ctrl.policy_mode = PolicyMode::Plan;
    ctrl.execute_slash("changes", "diff 1", &mut renderer)
        .await?;
    let restore = "restore 1 --confirm";
    assert!(
        ctrl.execute_slash("changes", restore, &mut renderer)
            .await
            .is_err()
    );
    ctrl.policy_mode = PolicyMode::Standard;
    ctrl.cfg.read_only = true;
    assert!(
        ctrl.execute_slash("changes", restore, &mut renderer)
            .await
            .is_err()
    );
    assert_eq!(std::fs::read_to_string(&file)?, "content");
    ctrl.cfg.read_only = false;
    ctrl.execute_slash("changes", restore, &mut renderer)
        .await?;
    assert!(!file.exists());
    assert!(
        !sessions
            .join(format!("{}.snapshots", ctrl.wired.session_id))
            .exists()
    );
    ctrl.wired.shutdown().await;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn file_only_rewind_followed_by_chat_rewind_and_owner_readonly_preflight() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir()?;
    let ws = root.path().join("work");
    let sessions = root.path().join("sessions");
    std::fs::create_dir(&ws)?;
    let target = ws.join("a.txt");
    let sibling = ws.join("b.txt");
    std::fs::write(&target, "v0\n")?;
    std::fs::write(&sibling, "s0\n")?;

    let cli = Cli::try_parse_from([
        "medal",
        "-C",
        ws.to_str().unwrap(),
        "--session-dir",
        sessions.to_str().unwrap(),
        "--no-sandbox",
        "--no-memory",
        "--no-skills",
    ])?;
    let catalog = ModelCatalog::builtin();
    let cfg = resolve_config(&cli, None, None, &catalog, false, |_| None)?;
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_step("r_a", "read_file", &json!({"path": "a.txt"}))?,
        tool_step("r_b", "read_file", &json!({"path": "b.txt"}))?,
        tool_step(
            "t1_a",
            "write_file",
            &json!({"path": "a.txt", "content": "v1\n"}),
        )?,
        tool_step(
            "t1_b",
            "write_file",
            &json!({"path": "b.txt", "content": "s1\n"}),
        )?,
        text_step("t1"),
        tool_step(
            "t2_a",
            "write_file",
            &json!({"path": "a.txt", "content": "v2\n"}),
        )?,
        text_step("t2"),
        tool_step(
            "t3_a",
            "write_file",
            &json!({"path": "a.txt", "content": "v3\n"}),
        )?,
        text_step("t3"),
    ]));
    let mut wired = spawn_wired_session(&cfg, provider, None, None).await?;
    let mut renderer = TerminalRenderer::new(Vec::new(), Theme::new(false), None);
    for prompt in ["t1", "t2", "t3"] {
        wired.handle.prompt(prompt).await?;
        let stop = drive_turn_rendered(
            &wired.handle,
            &mut wired.events,
            &mut renderer,
            ApprovalHandler::AutoApprove,
            None,
        )
        .await?;
        assert_eq!(stop, StopReason::EndTurn);
    }
    assert_eq!(std::fs::read_to_string(&target)?, "v3\n");
    let mut ctrl = SessionController::new(wired, cfg, None, None, catalog);

    // 1. File-only rewind to before Turn 2 restores a.txt -> v1.
    ctrl.execute_slash("rewind", "2 files --confirm", &mut renderer)
        .await?;
    assert_eq!(std::fs::read_to_string(&target)?, "v1\n");

    // 2. Chat-only rewind to before Turn 3 drops Turn 3's call from the active branch.
    // Turn 2's snapshot record must still carry restored_to so a.txt stays Ready, not Conflict.
    ctrl.execute_slash("rewind", "3", &mut renderer).await?;
    assert_eq!(ctrl.wired.handle.rewind_points().await?.len(), 2);

    // 3. Owner-readonly file (0o464: group-writable, owner read-only) must be caught as Conflict
    // during preflight so b.txt is NOT modified partially before failing.
    std::fs::set_permissions(&sibling, std::fs::Permissions::from_mode(0o464))?;
    let err = ctrl
        .execute_slash("rewind", "1 files --confirm", &mut renderer)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("conflict"),
        "expected preflight conflict for 0o464 file, got: {err}"
    );
    assert_eq!(std::fs::read_to_string(&target)?, "v1\n");

    // Restore owner write permission on b.txt, then full rewind to Turn 1 succeeds cleanly!
    std::fs::set_permissions(&sibling, std::fs::Permissions::from_mode(0o644))?;
    ctrl.execute_slash("rewind", "1 files --confirm", &mut renderer)
        .await?;
    assert_eq!(std::fs::read_to_string(&target)?, "v0\n");
    assert_eq!(std::fs::read_to_string(&sibling)?, "s0\n");
    ctrl.wired.shutdown().await;
    Ok(())
}
