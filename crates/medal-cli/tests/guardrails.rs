//! CLI 信任边界、审批优先级和真实进程退出码回归测试。
use std::error::Error;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command};
use std::time::Duration;

use clap::Parser;
use medal_cli::cli::Cli;
use medal_cli::config::{FileConfig, resolve_config};
use medal_cli::wiring::{build_policy_engine, build_provider};
use medal_core::PolicyContext;
use medal_protocol::{
    CapabilityKind, ConcurrencySafety, PolicyDecision, PolicyMode, SessionId, ToolSpec,
};
use medal_provider::ModelCatalog;
use serde_json::json;
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

#[test]
fn project_settings_require_explicit_trust() -> TestResult {
    let project = toml::from_str::<FileConfig>(
        r#"
        base_url = "https://gateway.example/v1"
        api_key_env = "OTHER"
        policy_mode = "bypass-approvals"
        sandbox = false
        session_dir = "project-sessions"
    "#,
    )?;
    let mut cli = Cli::parse_from(["medal", "--model", "deepseek-flash"]);
    let resolve = |cli: &Cli| {
        resolve_config(
            cli,
            None,
            Some(project.clone()),
            &ModelCatalog::builtin(),
            false,
            |key| (key == "OTHER").then(|| "test".to_owned()),
        )
    };
    let cfg = resolve(&cli)?;
    assert_eq!(cfg.base_url.as_deref(), Some("https://api.deepseek.com"));
    assert!(cfg.api_key.is_none());
    assert!(cfg.sandbox_enabled);
    assert_eq!(cfg.policy_mode, PolicyMode::Standard);
    assert_ne!(cfg.session_dir, std::path::Path::new("project-sessions"));
    cli.trust_project_config = true;
    let trusted = resolve(&cli)?;
    assert!(!trusted.sandbox_enabled);
    assert_eq!(trusted.api_key.as_deref(), Some("test"));
    assert_eq!(trusted.policy_mode, PolicyMode::BypassApprovals);
    Ok(())
}

#[test]
fn credentials_are_scoped_to_provider_and_endpoint() -> TestResult {
    let catalog = ModelCatalog::builtin();
    for (model, own, other) in [
        ("deepseek-flash", "DEEPSEEK_API_KEY", "OPENAI_API_KEY"),
        ("gpt-4", "OPENAI_API_KEY", "DEEPSEEK_API_KEY"),
    ] {
        let mut cli = Cli::parse_from(["medal", "--model", model]);
        let resolve = |cli: &Cli, global, available: &str| {
            resolve_config(cli, global, None, &catalog, false, |key| {
                (key == available).then(|| "test".to_owned())
            })
        };
        let missing = resolve(&cli, None, other)?;
        assert!(missing.api_key.is_none());
        assert!(build_provider(&missing).is_err());
        assert_eq!(resolve(&cli, None, own)?.api_key.as_deref(), Some("test"));
        let explicit = FileConfig {
            api_key_env: Some("MISSING".to_owned()),
            ..FileConfig::default()
        };
        assert!(resolve(&cli, Some(explicit), own)?.api_key.is_none());
        cli.base_url = Some("https://gateway.example/v1".to_owned());
        assert!(resolve(&cli, None, own)?.api_key.is_none());
    }
    Ok(())
}

#[test]
fn explicit_rules_precede_defaults_but_cannot_override_protected_paths() -> TestResult {
    let global = toml::from_str(
        r#"
        [[policy_rules]]
        id = "ask-shell"
        tool_pattern = "shell_exec"
        action = "ask"
        [[policy_rules]]
        id = "allow-write"
        tool_pattern = "write_file"
        action = "allow"
    "#,
    )?;
    let cli = Cli::parse_from(["medal"]);
    let cfg = resolve_config(
        &cli,
        Some(global),
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )?;
    let engine = build_policy_engine(&cfg);
    let evaluate = |name: &str, capability, input| {
        engine
            .evaluate(&PolicyContext {
                session_id: SessionId::new(),
                workspace_root: &cfg.workspace_root,
                spec: &ToolSpec {
                    name: name.to_owned(),
                    description: String::new(),
                    input_schema: json!({}),
                    concurrency: ConcurrencySafety::MutatingSerial,
                    capability,
                },
                input: &input,
                is_subagent: false,
                sandbox_enabled: true,
            })
            .decision
    };
    assert!(matches!(
        evaluate(
            "shell_exec",
            CapabilityKind::ProcessExec,
            json!({"command":"git status"})
        ),
        PolicyDecision::Ask { .. }
    ));
    assert_eq!(
        evaluate(
            "write_file",
            CapabilityKind::FsWrite,
            json!({"path":"ok.txt"})
        ),
        PolicyDecision::Allow
    );
    assert!(matches!(
        evaluate(
            "write_file",
            CapabilityKind::FsWrite,
            json!({"path":".env"})
        ),
        PolicyDecision::Deny { .. }
    ));
    Ok(())
}

fn request(
    server: &TcpListener,
    child: &mut Child,
) -> Result<(TcpStream, String, Vec<u8>), Box<dyn Error>> {
    server.set_nonblocking(true)?;
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let stream = loop {
        match server.accept() {
            Ok((stream, _)) => break stream,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                if child.try_wait()?.is_some() || std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("no gateway request".into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(err) => return Err(err.into()),
        }
    };
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(&stream);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let mut len = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line.trim().is_empty() {
            break;
        }
        if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            len = size.trim().parse()?;
        }
    }
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    Ok((stream, first, body))
}

fn respond(mut stream: TcpStream, status: &str, body: &str) -> TestResult {
    let mime = if body.starts_with("data:") {
        "text/event-stream"
    } else {
        "application/json"
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    Ok(())
}

fn isolated_cli(ws: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_medal"));
    cmd.env_clear()
        .env("HOME", ws)
        .env("NO_PROXY", "*")
        .current_dir(ws)
        .arg("--no-sandbox")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    cmd
}

#[test]
fn run_fails_on_provider_errors_and_truncated_responses() -> TestResult {
    let ws = tempdir()?;
    std::fs::write(ws.path().join(".medal.toml"), "invalid toml")?;
    std::fs::write(
        ws.path().join("retry_fast.toml"),
        "max_provider_retries = 1\n",
    )?;
    for (status, body, expected) in [
        ("401 Unauthorized", "unauthorized", "authentication failed"),
        (
            "400 Bad Request",
            "Direct IP access is not allowed",
            "Direct IP access is not allowed",
        ),
        (
            "500 Internal Server Error",
            "unavailable",
            "transient provider error",
        ),
        (
            "200 OK",
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
            "before Done",
        ),
        (
            "200 OK",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n",
            "EndTurn",
        ),
    ] {
        let server = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/v1", server.local_addr()?);
        let mut cmd = isolated_cli(ws.path());
        cmd.args(["--config", "retry_fast.toml"]);
        if status.starts_with("401") {
            cmd.args(["--model", "deepseek-flash"]);
        } else {
            let log = std::fs::read_dir(ws.path().join(".medal/sessions"))?
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .find(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
                .ok_or("no session created")?;
            cmd.arg("--resume")
                .arg(log.file_stem().ok_or("missing id")?);
            if expected == "EndTurn" {
                cmd.args(["--model", "gpt-4"]);
            }
        }
        let mut child = cmd.args(["--base-url", &url, "run", "hello"]).spawn()?;
        if expected == "EndTurn" {
            let (stream, line, _) = request(&server, &mut child)?;
            assert!(line.starts_with("GET /v1/models "));
            respond(stream, "404 Not Found", "{}")?;
        }
        let expected_attempts = if status.starts_with("500") || expected == "before Done" {
            2
        } else {
            1
        };
        for _ in 0..expected_attempts {
            let (stream, line, bytes) = request(&server, &mut child)?;
            assert!(line.starts_with("POST /v1/chat/completions "));
            let parsed: serde_json::Value = serde_json::from_slice(&bytes)?;
            assert_eq!(
                parsed["model"],
                if expected == "EndTurn" {
                    "gpt-4"
                } else {
                    "deepseek-flash"
                }
            );
            respond(stream, status, body)?;
        }
        let output = child.wait_with_output()?;
        let transcript = String::from_utf8(output.stdout)?;
        assert!(transcript.contains(expected), "{transcript}");
        assert_eq!(output.status.success(), expected == "EndTurn");
        if !output.status.success() {
            assert!(transcript.contains("[done: Failed"));
        }
    }
    Ok(())
}

#[test]
fn gateway_discovers_limits_and_prices_without_mixing_dialects() -> TestResult {
    let ws = tempdir()?;
    let model = "workbuddy-ai/deepseek-v4.1-flash";
    let metadata = json!({"data": [
        {"id":"other","max_output_tokens":128},
        {"id":model,"context_window":1_000_000,"max_output_tokens":393_216,
         "pricing":{"prompt":"0.00000015","completion":0.000_000_6,"input_cache_read":"0.000000003"}}
    ]})
    .to_string();
    for with_key in [true, false] {
        let server = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", server.local_addr()?);
        let mut cmd = isolated_cli(ws.path());
        if with_key {
            cmd.env("MEDAL_API_KEY", "dummy");
        }
        let mut child = cmd
            .args(["--model", model, "--base-url", &url, "run", "test"])
            .spawn()?;
        let (stream, line, _) = request(&server, &mut child)?;
        assert!(line.starts_with("GET /v1/models "));
        respond(stream, "200 OK", &metadata)?;
        let (stream, line, bytes) = request(&server, &mut child)?;
        assert!(line.starts_with("POST /v1/chat/completions "));
        let payload: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(payload["model"], model);
        assert_eq!(payload["max_tokens"], 32_768);
        assert_eq!(payload["thinking"]["type"], "enabled");
        assert!(payload.get("prompt_cache_key").is_none());
        assert!(payload.get("reasoning_effort").is_none());
        respond(
            stream,
            "200 OK",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}],\"usage\":{\"prompt_tokens\":100000,\"completion_tokens\":10000}}\n\ndata: [DONE]\n\n",
        )?;
        let result = child.wait_with_output()?;
        assert!(result.status.success());
        assert!(String::from_utf8(result.stdout)?.contains("$0.0210"));
    }
    Ok(())
}

#[test]
fn run_reports_step_exhaustion_as_failure() -> TestResult {
    let ws = tempdir()?;
    std::fs::write(ws.path().join("test.toml"), "max_turn_steps = 1\n")?;
    std::fs::write(ws.path().join("sample.txt"), "read ok")?;
    let server = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", server.local_addr()?);
    let mut child = isolated_cli(ws.path())
        .args([
            "--config",
            "test.toml",
            "--model",
            "deepseek-flash",
            "--base-url",
            &url,
            "run",
            "summarize sample.txt",
        ])
        .spawn()?;
    let (stream, _, _) = request(&server, &mut child)?;
    let event = json!({"choices":[{"index":0,"delta":{"tool_calls":[{
        "index":0, "id":"read1", "type":"function",
        "function":{"name":"read_file","arguments":json!({"path":"sample.txt"}).to_string()}
    }]},"finish_reason":"tool_calls"}]});
    respond(
        stream,
        "200 OK",
        &format!("data: {event}\n\ndata: [DONE]\n\n"),
    )?;
    // 默认开启 synthesize_on_max_steps = true，触达步数上限时会发一次收尾总结请求
    let (synth_stream, synth_line, _) = request(&server, &mut child)?;
    assert!(synth_line.starts_with("POST /v1/chat/completions "));
    respond(
        synth_stream,
        "200 OK",
        "data: {\"choices\":[{\"delta\":{\"content\":\"partial summary after step limit\"}}]}\n\ndata: [DONE]\n\n",
    )?;
    let output = child.wait_with_output()?;
    let text = String::from_utf8(output.stdout)?;
    assert!(
        text.contains("[ok] read_file")
            && text.contains("partial summary after step limit")
            && text.contains("[done: MaxSteps"),
        "{text}"
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8(output.stderr)?.contains("max_turn_steps"));
    Ok(())
}

#[test]
fn empty_compaction_returns_to_the_repl() -> TestResult {
    let ws = tempdir()?;
    let mut child = isolated_cli(ws.path())
        .args([
            "--model",
            "deepseek-flash",
            "--base-url",
            "http://127.0.0.1:1/v1",
        ])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(b"/compact\n/status\n/exit\n")?;
    let output = child.wait_with_output()?;
    let text = String::from_utf8(output.stdout)?;
    assert!(output.status.success(), "{text}");
    assert!(
        text.contains("nothing to compact") && text.contains("total_tokens="),
        "{text}"
    );
    Ok(())
}

#[test]
fn read_only_sandbox_stays_read_only_across_mode_changes() -> TestResult {
    let cli = Cli::try_parse_from(["medal", "--sandbox", "read-only", "--full-auto"])?;
    let cfg = resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |_| None)?;
    assert_eq!(cfg.policy_mode, PolicyMode::Plan);
    let mut engine = build_policy_engine(&cfg);
    engine.approve_for_session("write_file");
    for mode in [PolicyMode::Plan, PolicyMode::AutoEdit, PolicyMode::Yolo] {
        engine.set_mode(mode);
        let result = engine.evaluate(&PolicyContext {
            session_id: SessionId::new(),
            workspace_root: &cfg.workspace_root,
            spec: &ToolSpec {
                name: "write_file".to_owned(),
                description: String::new(),
                input_schema: json!({}),
                concurrency: ConcurrencySafety::MutatingSerial,
                capability: CapabilityKind::FsWrite,
            },
            input: &json!({"path":"ordinary.txt"}),
            is_subagent: false,
            sandbox_enabled: true,
        });
        assert!(matches!(result.decision, PolicyDecision::Deny { .. }));
    }
    Ok(())
}

const OK_REPLY: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"ack\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

#[test]
fn custom_workflow_restores_gateway_model_and_effort_without_disk_history() -> TestResult {
    let root = tempdir()?;
    let ws = root.path().join("work");
    std::fs::create_dir_all(ws.join(".medal/commands"))?;
    std::fs::write(
        ws.join(".medal/commands/audit.md"),
        "---\nmodel: deepseek-v4-pro\neffort: off\nmode: plan\n---\nInspect code",
    )?;
    let server = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", server.local_addr()?);
    let mut child = isolated_cli(&ws)
        .env("HOME", root.path())
        .args([
            "--base-url",
            &url,
            "-m",
            "deepseek-flash",
            "--ephemeral",
            "--trust-project-config",
        ])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(b"/effort high\n/audit\nfollow up\n/effort\n/mode\n/exit\n")?;
    for expected in ["deepseek-v4-pro", "deepseek-flash"] {
        let (stream, _, bytes) = request(&server, &mut child)?;
        let parsed: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(parsed["model"], expected);
        assert_eq!(
            parsed["thinking"]["type"] == "enabled",
            expected == "deepseek-flash"
        );
        respond(stream, "200 OK", OK_REPLY)?;
    }
    let output = child.wait_with_output()?;
    let text = String::from_utf8(output.stdout)?;
    assert!(output.status.success(), "{text}");
    assert!(text.contains("current thinking effort: high"), "{text}");
    assert!(text.contains("current policy mode: standard"), "{text}");
    assert!(!root.path().join(".medal/history.txt").exists());
    assert!(!root.path().join(".medal/sessions").exists());
    Ok(())
}

#[test]
fn explicit_config_does_not_trust_project_workflows() -> TestResult {
    let root = tempdir()?;
    let ws = root.path().join("work");
    std::fs::create_dir_all(ws.join(".medal/commands"))?;
    std::fs::write(ws.join("test.toml"), "model = 'deepseek-flash'")?;
    std::fs::write(ws.join("sample.txt"), "explicit attachment")?;
    std::fs::write(ws.join("other.txt"), "unrequested attachment")?;
    std::fs::write(
        ws.join(".medal/commands/task.md"),
        "---\nmode: auto-edit\nmodel: deepseek-v4-pro\n---\nRead @other.txt and $ARGUMENTS",
    )?;
    let server = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", server.local_addr()?);
    let mut child = isolated_cli(&ws)
        .env("HOME", root.path())
        .args(["--config", "test.toml", "--base-url", &url])
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("missing stdin")?
        .write_all(b"/task @sample.txt\n/exit\n")?;
    let (stream, _, bytes) = request(&server, &mut child)?;
    let body = String::from_utf8(bytes)?;
    assert!(body.contains("deepseek-flash"));
    assert!(!body.contains("unrequested attachment"));
    assert!(body.contains("explicit attachment"));
    respond(stream, "200 OK", OK_REPLY)?;
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout)?.contains("ignoring mode"));
    Ok(())
}

#[test]
fn run_supports_json_and_last_message_without_overwriting_on_failure() -> TestResult {
    let ws = tempdir()?;
    let server = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", server.local_addr()?);
    for (status, body, success) in [
        ("200 OK", OK_REPLY, true),
        ("401 Unauthorized", "bad key", false),
    ] {
        let mut child = isolated_cli(ws.path())
            .args([
                "--base-url",
                &url,
                "-m",
                "deepseek-flash",
                "--output-format",
                "json",
                "-o",
                "last.txt",
                "run",
                "hello",
            ])
            .spawn()?;
        let (stream, _, _) = request(&server, &mut child)?;
        respond(stream, status, body)?;
        let output = child.wait_with_output()?;
        assert_eq!(output.status.success(), success);
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(
            parsed["stop_reason"],
            if success { "end_turn" } else { "failed" }
        );
        assert_eq!(std::fs::read_to_string(ws.path().join("last.txt"))?, "ack");
    }
    Ok(())
}

#[test]
fn piped_text_stays_literal_and_no_memory_applies_on_resume() -> TestResult {
    let ws = tempdir()?;
    std::fs::write(ws.path().join("AGENTS.md"), "original project instruction")?;
    std::fs::write(ws.path().join("notes.txt"), "unrequested notes")?;
    let server = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", server.local_addr()?);
    for resume in [false, true] {
        let mut cmd = isolated_cli(ws.path());
        if resume {
            cmd.args(["--continue", "--no-memory"]);
        }
        let mut child = cmd
            .args(["--base-url", &url, "-m", "deepseek-flash", "-p"])
            .stdin(std::process::Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("missing stdin")?
            .write_all(b"Review @notes.txt")?;
        let (stream, _, bytes) = request(&server, &mut child)?;
        let body = String::from_utf8(bytes)?;
        assert_eq!(body.contains("original project instruction"), !resume);
        assert!(body.contains("Review @notes.txt"));
        assert!(!body.contains("unrequested notes"));
        respond(stream, "200 OK", OK_REPLY)?;
        let output = child.wait_with_output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

#[test]
fn resume_last_fails_without_saved_sessions() -> TestResult {
    let ws = tempdir()?;
    let missing = isolated_cli(ws.path())
        .args(["resume", "--last"])
        .output()?;
    assert!(!missing.status.success());
    assert!(String::from_utf8(missing.stderr)?.contains("no saved sessions"));
    Ok(())
}

#[test]
fn resume_applies_system_prompt_flags_for_this_invocation_only() -> TestResult {
    let ws = tempdir()?;
    let server = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", server.local_addr()?);
    let skills = medal_cli::skills::format_skills_catalog(&medal_cli::skills::builtin_skills());
    let with_skills = |base: &str| {
        if skills.is_empty() {
            base.to_owned()
        } else {
            format!("{base}\n\n{skills}")
        }
    };
    for (args, expected) in [
        (vec!["--system-prompt", "original"], with_skills("original")),
        (
            vec!["--continue", "--system-prompt", "replacement"],
            with_skills("replacement"),
        ),
        (
            vec!["--continue", "--append-system-prompt", "extra"],
            format!("{}\n\nextra", with_skills("original")),
        ),
        (
            vec![
                "--continue",
                "--system-prompt",
                "replacement",
                "--append-system-prompt",
                "extra",
            ],
            with_skills("replacement\n\nextra"),
        ),
        (vec!["--continue"], with_skills("original")),
    ] {
        let mut child = isolated_cli(ws.path())
            .args(["--base-url", &url, "-m", "deepseek-flash"])
            .args(args)
            .args(["run", "test"])
            .spawn()?;
        let (stream, _, bytes) = request(&server, &mut child)?;
        respond(stream, "200 OK", OK_REPLY)?;
        let output = child.wait_with_output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let req: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(req["messages"][0]["content"], expected);
    }
    Ok(())
}

#[test]
fn untrusted_project_sandbox_policy_is_ignored_and_read_only_locks_git_write() -> TestResult {
    let project = toml::from_str::<FileConfig>(
        r#"
        [sandbox_policy]
        allow_git_write = true
        allow_loopback = false
        include_dev_caches = false
        scrub_secrets = false
        extra_writable_paths = ["/etc"]
        pass_env = ["ANTHROPIC_API_KEY"]
    "#,
    )?;
    let mut cli = Cli::parse_from(["medal", "--model", "deepseek-flash"]);
    let untrusted = resolve_config(
        &cli,
        None,
        Some(project.clone()),
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )?;
    assert!(!untrusted.sandbox_prefs.allow_git_write);
    assert!(untrusted.sandbox_prefs.allow_loopback);
    assert!(untrusted.sandbox_prefs.include_dev_caches);
    assert!(untrusted.sandbox_prefs.scrub_secrets);
    assert_eq!(
        untrusted.sandbox_prefs.extra_writable_paths,
        [] as [std::path::PathBuf; 0]
    );
    assert_eq!(untrusted.sandbox_prefs.pass_env, [] as [String; 0]);

    // 显式信任后生效，但若使用 --sandbox read-only 仍强制禁用写权限扩张
    cli.trust_project_config = true;
    let trusted = resolve_config(
        &cli,
        None,
        Some(project.clone()),
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )?;
    assert!(trusted.sandbox_prefs.allow_git_write);
    assert!(!trusted.sandbox_prefs.scrub_secrets);

    let ro_cli =
        Cli::try_parse_from(["medal", "--trust-project-config", "--sandbox", "read-only"])?;
    let ro = resolve_config(
        &ro_cli,
        None,
        Some(project),
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )?;
    assert!(!ro.sandbox_prefs.allow_git_write);
    assert!(!ro.sandbox_prefs.include_dev_caches);
    assert_eq!(
        ro.sandbox_prefs.extra_writable_paths,
        [] as [std::path::PathBuf; 0]
    );

    // 启用 allow_git_write 时：.git/COMMIT_EDITMSG 不被 protected-paths 拒绝，但 .git/hooks 仍被硬拦截
    let engine = build_policy_engine(&trusted);
    let write_spec = ToolSpec {
        name: "write_file".to_owned(),
        description: String::new(),
        input_schema: json!({}),
        concurrency: ConcurrencySafety::MutatingSerial,
        capability: CapabilityKind::FsWrite,
    };
    let hook_eval = engine.evaluate(&PolicyContext {
        session_id: SessionId::new(),
        workspace_root: &trusted.workspace_root,
        spec: &write_spec,
        input: &json!({ "path": ".git/hooks/pre-commit" }),
        is_subagent: false,
        sandbox_enabled: true,
    });
    assert!(matches!(hook_eval.decision, PolicyDecision::Deny { .. }));
    assert_eq!(hook_eval.matched_policy, "protected-paths");

    let msg_eval = engine.evaluate(&PolicyContext {
        session_id: SessionId::new(),
        workspace_root: &trusted.workspace_root,
        spec: &write_spec,
        input: &json!({ "path": ".git/COMMIT_EDITMSG" }),
        is_subagent: false,
        sandbox_enabled: true,
    });
    assert!(matches!(msg_eval.decision, PolicyDecision::Ask { .. }));
    Ok(())
}

#[test]
fn incomplete_turn_keeps_previous_file_and_reports_stop_reason() -> TestResult {
    let ws = tempdir()?;
    std::fs::write(
        ws.path().join("local.toml"),
        "max_token_continuations = 0\n",
    )?;
    std::fs::write(ws.path().join("last.txt"), "previous")?;
    let server = TcpListener::bind("127.0.0.1:0")?;
    let url = format!("http://{}/v1", server.local_addr()?);
    for (mode, finish, expected) in [
        ("-p", "length", "max_tokens"),
        ("exec", "content_filter", "refusal"),
        ("run", "length", "max_tokens"),
    ] {
        let mut cmd = isolated_cli(ws.path());
        cmd.args([
            "--config",
            "local.toml",
            "--base-url",
            &url,
            "-m",
            "deepseek-flash",
        ]);
        if mode != "run" {
            cmd.args(["--output-format", "json", "-o", "last.txt"]);
        }
        let mut child = cmd.args([mode, "hello"]).spawn()?;
        let (stream, _, _) = request(&server, &mut child)?;
        respond(stream, "200 OK", &OK_REPLY.replace("stop", finish))?;
        let output = child.wait_with_output()?;
        assert!(!output.status.success());
        if mode != "run" {
            let summary: serde_json::Value = serde_json::from_slice(&output.stdout)?;
            assert_eq!(summary["stop_reason"], expected);
            assert_eq!(summary["text"], "ack");
        }
        assert_eq!(
            std::fs::read_to_string(ws.path().join("last.txt"))?,
            "previous"
        );
    }
    Ok(())
}

#[test]
fn approver_management_skips_gateway_and_model_test_reports_http_error() -> TestResult {
    let ws = tempdir()?;
    let server = TcpListener::bind("127.0.0.1:0")?;
    std::fs::write(
        ws.path().join("local.toml"),
        format!(
            r#"
model = "mock-worker"
provider = "openai"
base_url = "http://{}/v1"
[approval]
provider = "missing"
[approval.providers.guard]
type = "agent"
provider = "openai"
model = "mock-worker"
"#,
            server.local_addr()?
        ),
    )?;
    let command = || {
        let mut cmd = isolated_cli(ws.path());
        cmd.env("OPENAI_API_KEY", "test")
            .args(["--config", "local.toml", "approver"]);
        cmd
    };
    for action in ["list", "schema"] {
        let output = command().arg(action).output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let doctor = isolated_cli(ws.path())
        .args(["--config", "local.toml", "doctor"])
        .output()?;
    assert!(doctor.status.success());
    assert!(String::from_utf8(doctor.stdout)?.contains("unknown approver"));
    // The first connection must be the synthetic review, never worker model discovery.
    let mut child = command().args(["test", "guard"]).spawn()?;
    let (stream, first, _) = request(&server, &mut child)?;
    assert!(first.starts_with("POST /v1/chat/completions "), "{first}");
    respond(stream, "400 Bad Request", "bad request")?;
    let output = child.wait_with_output()?;
    assert!(!output.status.success());
    assert!(!output.stdout.starts_with(b"OK"));
    assert!(String::from_utf8(output.stderr)?.contains("approver test failed"));
    assert!(command().args(["remove", "missing"]).status()?.success());
    let cfg: FileConfig = toml::from_str(&std::fs::read_to_string(ws.path().join("local.toml"))?)?;
    assert_eq!(cfg.approval.ok_or("missing approval")?.provider, "human");
    Ok(())
}

#[cfg(unix)]
#[test]
fn dotted_approver_preview_matches_saved_config_and_does_not_write() -> TestResult {
    let ws = tempdir()?;
    let path = ws.path().join(".medal/config.toml");
    let args = [
        "approver",
        "add",
        "team.guard",
        "--command",
        "/bin/echo",
        "--use",
    ];
    let output = isolated_cli(ws.path())
        .args(args)
        .arg("--dry-run")
        .output()?;
    assert!(output.status.success());
    assert!(!path.exists());
    let preview = String::from_utf8(output.stdout)?;
    let cfg: FileConfig = toml::from_str(&preview)?;
    let approval = cfg.approval.ok_or("missing approval")?;
    assert_eq!(approval.provider, "team.guard");
    assert!(approval.providers.contains_key("team.guard"));
    assert!(isolated_cli(ws.path()).args(args).status()?.success());
    assert_eq!(preview, std::fs::read_to_string(path)?);
    Ok(())
}

#[cfg(unix)]
#[test]
fn approver_add_remove_reject_relative_home_and_agent_ignores_medal_base_url() -> TestResult {
    let ws = tempdir()?;
    // 1. Relative HOME must refuse mutating approver add/remove without writing ./.medal/config.toml.
    for args in [
        vec!["approver", "add", "rel", "--command", "/bin/echo"],
        vec!["approver", "remove", "rel"],
    ] {
        let mut cmd = isolated_cli(ws.path());
        cmd.env("HOME", "relative-home").args(&args);
        let output = cmd.output()?;
        assert!(!output.status.success(), "expected failure for {args:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("absolute HOME"),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!ws.path().join(".medal/config.toml").exists());
        assert!(!ws.path().join("relative-home/.medal/config.toml").exists());
    }

    // 2. MEDAL_BASE_URL set for the worker must NOT hijack an independent Agent reviewer.
    let reviewer_server = TcpListener::bind("127.0.0.1:0")?;
    let hijack_server = TcpListener::bind("127.0.0.1:0")?;
    let reviewer_url = format!("http://{}/v1", reviewer_server.local_addr()?);
    let hijack_url = format!("http://{}/v1", hijack_server.local_addr()?);
    std::fs::write(
        ws.path().join("local.toml"),
        format!(
            r#"
[models."guard-model"]
provider = "openai"
protocol = "open_ai_chat"
base_url = "{reviewer_url}"

[approval.providers.guard]
type = "agent"
provider = "openai"
model = "guard-model"
"#
        ),
    )?;
    let mut cmd = isolated_cli(ws.path());
    cmd.env("OPENAI_API_KEY", "test-reviewer-key")
        .env("MEDAL_BASE_URL", &hijack_url)
        .args(["--config", "local.toml", "approver", "test", "guard"]);
    let mut child = cmd.spawn()?;
    let (stream, first, body) = match request(&reviewer_server, &mut child) {
        Ok(req) => req,
        Err(err) => {
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                let _ = pipe.read_to_string(&mut stderr);
            }
            return Err(format!("{err}; stderr={stderr:?}").into());
        }
    };
    assert!(first.starts_with("POST /v1/chat/completions "), "{first}");
    let req_json: serde_json::Value = serde_json::from_slice(&body)?;
    let user_msg = req_json["messages"][1]["content"]
        .as_str()
        .ok_or("missing user message")?;
    let approval_req: serde_json::Value = serde_json::from_str(user_msg)?;
    let approval_id = approval_req["approval_id"]
        .as_str()
        .ok_or("missing approval_id")?;
    let reply_content = serde_json::json!({
        "version": 1,
        "approval_id": approval_id,
        "decision": "approve_once",
        "reason": "verified isolated endpoint"
    })
    .to_string();
    let sse = OK_REPLY.replace(
        r#""content":"ack""#,
        &format!(r#""content":{}"#, serde_json::to_string(&reply_content)?),
    );
    respond(stream, "200 OK", &sse)?;
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}
