//! CLI 信任边界、审批优先级和真实进程退出码回归测试。
use std::error::Error;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;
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

#[test]
fn run_fails_on_unauthorized_and_truncated_responses() -> TestResult {
    let ws = tempdir()?;
    std::fs::write(ws.path().join(".medal.toml"), "invalid toml")?;
    for (status, body, expected) in [
        ("401 Unauthorized", "unauthorized", "authentication failed"),
        (
            "200 OK",
            "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n",
            "before Done",
        ),
        ("200 OK", "data: [DONE]\n\n", "EndTurn"),
    ] {
        let server = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/v1", server.local_addr()?);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_medal"));
        if status.starts_with("401") {
            cmd.args(["--model", "deepseek-flash"]);
        } else {
            let log = std::fs::read_dir(ws.path().join(".medal/sessions"))?
                .next()
                .ok_or("no session created")??
                .path();
            cmd.arg("--resume")
                .arg(log.file_stem().ok_or("missing id")?);
            if expected == "EndTurn" {
                cmd.args(["--model", "gpt-4"]);
            }
        }
        let mut child = cmd
            .env_clear()
            .env("HOME", ws.path())
            .env("NO_PROXY", "*")
            .current_dir(ws.path())
            .args(["--no-sandbox", "--base-url", &url, "run", "hello"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        server.set_nonblocking(true)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let (mut stream, _) = loop {
            match server.accept() {
                Ok(pair) => break pair,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    if child.try_wait()?.is_some() || std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        return Err(format!("no request: {:?}", child.wait_with_output()?).into());
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => return Err(err.into()),
            }
        };
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut reader = BufReader::new(&stream);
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
        let mut request = vec![0; len];
        reader.read_exact(&mut request)?;
        let parsed: serde_json::Value = serde_json::from_slice(&request)?;
        assert_eq!(
            parsed["model"],
            if expected == "EndTurn" {
                "gpt-4"
            } else {
                "deepseek-flash"
            }
        );
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )?;
        drop(stream);
        let output = child.wait_with_output()?;
        let transcript = String::from_utf8(output.stdout)?;
        assert!(transcript.contains(expected), "{transcript}");
        assert_eq!(output.status.success(), expected == "EndTurn");
    }
    Ok(())
}
