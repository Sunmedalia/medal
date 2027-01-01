use std::path::Path;
use std::time::{Duration, Instant};

use medal_protocol::AgentEvent;
use medal_provider::ModelCatalog;
use medal_tui::TuiEvent;

use super::actions::*;
use super::session_ops::*;
use super::slash::*;
use super::*;
use crate::commands::SlashCommandRegistry;
use crate::render::CommandSink;

use medal_core::{ContextBreakdown, HeuristicTokenEstimator};
use tempfile::tempdir;

#[test]
fn tui_command_sink_collects_notices_diffs_and_context_breakdowns() {
    let mut sink = TuiCommandSink::new(None, "/diff", true);
    sink.write_notice("working tree clean").unwrap();
    sink.write_plain("+++ a/src/lib.rs\n@@ -1 +1 @@\n+ok")
        .unwrap();
    sink.render_context_breakdown(&ContextBreakdown {
        context_window: 200_000,
        checkpoint_id: None,
        effective_input_limit: 191_808,
        compaction_trigger_tokens: 153_446,
        system_prompt_tokens: 500,
        tools_tokens: 1_000,
        compaction_summary_tokens: 0,
        messages_tokens: 2_000,
        total_estimated_tokens: 3_500,
        estimate_source: medal_core::TokenEstimateSource::Heuristic,
        utilization_percent: 2,
        active_entry_count: 4,
        active_message_count: 2,
        total_dag_entries: 4,
        needs_compaction: false,
    })
    .unwrap();

    let (evts, _) = sink.drain();
    assert_eq!(evts.len(), 3);
    assert!(matches!(
        evts[0],
        TuiEvent::Notice {
            is_error: false,
            ..
        }
    ));
    assert!(matches!(
        evts[1],
        TuiEvent::CommandReport { is_diff: true, .. }
    ));
    assert!(matches!(evts[2], TuiEvent::ContextBreakdown(_)));
    let _ = HeuristicTokenEstimator;
}

#[test]
fn history_round_trip_supports_multiline_and_v2_header() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.txt");
    let entries = vec![
        "first line".to_owned(),
        "line a\nline b".to_owned(),
        r#"printf("hi\n"); C:\Users\test\new"#.to_owned(),
        "trailing\\".to_owned(),
    ];
    save_history_lines(&path, &entries).unwrap();
    let loaded = load_history_lines(&path);
    assert_eq!(loaded, entries);
}

#[cfg(unix)]
#[test]
fn history_replaces_existing_file_privately() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.txt");
    std::fs::write(&path, "old").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let old = dir.path().join("old");
    std::fs::hard_link(&path, &old).unwrap();
    save_history_lines(&path, &["private".to_owned()]).unwrap();
    assert_eq!(std::fs::read_to_string(old).unwrap(), "old");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(load_history_lines(&path), ["private"]);
    assert_eq!(
        history_parent_dir(Path::new("bare_history.txt")),
        Path::new(".")
    );
    assert_eq!(
        history_parent_dir(Path::new("sub/bare_history.txt")),
        Path::new("sub")
    );
}

#[test]
fn registry_and_catalog_map_cleanly_for_tui_popups() {
    let reg = SlashCommandRegistry::build(Vec::new());
    let items = collect_slash_items(&reg);
    assert!(items.iter().any(|c| c.name == "model"));
    assert!(items.iter().any(|c| c.name == "rewind"));

    let catalog = ModelCatalog::builtin();
    let models = collect_model_options(&catalog);
    assert!(models.iter().any(|m| m.model_id == "claude-sonnet-5-6"));
}

#[test]
fn frame_pacer_throttles_streaming_deltas_and_allows_immediate_frames() {
    let t0 = Instant::now();
    let mut pacer = FramePacer::new(t0);
    // 16ms 窗口内纯流式事件延后合批，交互/状态边界事件立即渲染
    assert!(!pacer.should_render_now(false, t0 + Duration::from_millis(4)));
    assert!(pacer.should_render_now(true, t0 + Duration::from_millis(4)));
    assert!(pacer.should_render_now(false, t0 + FRAME_INTERVAL));

    pacer.dirty = true;
    pacer.mark_rendered(t0 + FRAME_INTERVAL);
    assert!(!pacer.dirty);

    let tid = medal_protocol::TurnId::new();
    assert!(is_streamable_agent_event(&AgentEvent::ModelTextDelta {
        turn_id: tid,
        delta: "hi".to_owned(),
    }));
    assert!(!is_streamable_agent_event(&AgentEvent::TurnStarted {
        turn_id: tid,
    }));
}

#[test]
fn parse_editor_command_splits_flags_and_quoted_paths() {
    assert_eq!(
        parse_editor_command("code --wait"),
        Some(("code".to_owned(), vec!["--wait".to_owned()]))
    );
    assert_eq!(
        parse_editor_command("\"/Applications/Sublime Text.app/subl\" -w"),
        Some((
            "/Applications/Sublime Text.app/subl".to_owned(),
            vec!["-w".to_owned()]
        ))
    );
    assert_eq!(parse_editor_command("   "), None);
}

#[tokio::test]
async fn clipboard_candidates_fallback_and_mouse_burst_classify() {
    assert_eq!(
        clipboard_candidates_for_env("linux", Some(""), Some(" "), false),
        Vec::new()
    );
    let linux_all = clipboard_candidates_for_env("linux", Some("wayland-0"), Some(":0"), true);
    assert_eq!(
        linux_all.iter().map(|c| c.bin.as_str()).collect::<Vec<_>>(),
        vec!["wl-copy", "xclip", "xsel", "clip.exe"]
    );
    assert_eq!(
        encode_clipboard_payload("hi", &ClipboardEncoding::Utf16LeWithBom),
        vec![0xFF, 0xFE, b'h', 0, b'i', 0]
    );
    assert!(!should_attempt_os_clipboard(None, None, Some("1.2.3.4")));
    assert!(should_attempt_os_clipboard(None, Some(""), None));

    assert_eq!(
        classify_mouse_burst(&CrosstermEvent::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Moved,
            column: 0,
            row: 0,
            modifiers: crossterm::event::KeyModifiers::NONE,
        })),
        MouseBurstKind::Moved
    );
    assert_eq!(
        classify_mouse_burst(&CrosstermEvent::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 1,
            row: 2,
            modifiers: crossterm::event::KeyModifiers::NONE,
        })),
        MouseBurstKind::LeftDrag
    );

    let fallback = vec![
        ClipboardCmd {
            bin: "false".to_owned(),
            args: Vec::new(),
            encoding: ClipboardEncoding::Utf8,
        },
        ClipboardCmd {
            bin: "cat".to_owned(),
            args: Vec::new(),
            encoding: ClipboardEncoding::Utf8,
        },
    ];
    assert!(run_clipboard_candidates(&fallback, "copied").await);
    assert!(!run_clipboard_candidates(&fallback[..1], "copied").await);
}

#[test]
fn read_confined_spill_file_enforces_directory_boundary_and_2mib_cap() {
    let spill = tempdir().unwrap();
    let outside = tempdir().unwrap();

    let allowed_file = spill.path().join("tool-out.txt");
    std::fs::write(&allowed_file, "hello spill output").unwrap();
    let loaded = read_confined_spill_file(Some(spill.path()), allowed_file.to_str().unwrap());
    assert_eq!(loaded.as_deref(), Ok("hello spill output"));

    // Reject file outside spill_dir (including /etc/passwd and sibling tempdir)
    let outside_file = outside.path().join("secret.txt");
    std::fs::write(&outside_file, "secret").unwrap();
    let err_outside =
        read_confined_spill_file(Some(spill.path()), outside_file.to_str().unwrap()).unwrap_err();
    assert!(
        err_outside.contains("access denied"),
        "expected access denied, got: {err_outside}"
    );
    if Path::new("/etc/passwd").is_file() {
        let err_passwd = read_confined_spill_file(Some(spill.path()), "/etc/passwd").unwrap_err();
        assert!(
            err_passwd.contains("access denied"),
            "expected access denied for /etc/passwd, got: {err_passwd}"
        );
    }

    // Reject traversal path escaping spill_dir
    let traversal = spill
        .path()
        .join("..")
        .join(outside.path().file_name().unwrap())
        .join("secret.txt");
    let err_traversal =
        read_confined_spill_file(Some(spill.path()), traversal.to_str().unwrap()).unwrap_err();
    assert!(err_traversal.contains("access denied"));

    // Reject symlink inside spill_dir pointing outside
    #[cfg(unix)]
    {
        let link_path = spill.path().join("escape-link.txt");
        std::os::unix::fs::symlink(&outside_file, &link_path).unwrap();
        let err_link =
            read_confined_spill_file(Some(spill.path()), link_path.to_str().unwrap()).unwrap_err();
        assert!(err_link.contains("access denied"));
    }

    // Reject directory inside spill_dir (must be a regular file)
    let sub_dir = spill.path().join("subdir");
    std::fs::create_dir(&sub_dir).unwrap();
    let err_dir =
        read_confined_spill_file(Some(spill.path()), sub_dir.to_str().unwrap()).unwrap_err();
    assert!(
        err_dir.contains("access denied"),
        "expected access denied for directory, got: {err_dir}"
    );

    // Reject when spill_dir is None
    assert!(read_confined_spill_file(None, allowed_file.to_str().unwrap()).is_err());

    // Bounded read caps output at 2 MiB with truncation suffix
    let big_file = spill.path().join("huge.txt");
    let big_payload = vec![b'x'; (2 * 1024 * 1024) + 512];
    std::fs::write(&big_file, &big_payload).unwrap();
    let big_loaded =
        read_confined_spill_file(Some(spill.path()), big_file.to_str().unwrap()).unwrap();
    assert!(big_loaded.contains("truncated spill preview at 2 MiB"));
}

#[test]
fn tui_reset_session_before_flush_preserves_resume_and_fallback_notices() {
    use medal_core::ThinkingMode;
    use medal_protocol::{PolicyMode, SessionId, TokenUsage};
    use medal_provider::WireProtocol;
    use medal_tui::{BannerInfo, StatusBarConfig, TranscriptEntry, TuiConfig, TuiSessionInfo};

    let sid = SessionId::new();
    let session_info = TuiSessionInfo {
        approver: None,
        session_id: sid,
        model_id: "claude-sonnet-5-6".to_owned(),
        provider_id: "anthropic".to_owned(),
        provider_ready: true,
        api_key_status: "env:ANTHROPIC_API_KEY".to_owned(),
        protocol: WireProtocol::AnthropicMessages,
        thinking: ThinkingMode::Disabled,
        effort: None,
        policy_mode: PolicyMode::Standard,
        context_utilization_percent: 0,
        context_estimated_tokens: 0,
        context_window: 200_000,
        cumulative_usage: TokenUsage::default(),
        estimated_cost_usd: None,
        pricing: None,
        git_branch: None,
    };
    let tui_cfg = TuiConfig {
        version: "0.0.4".to_owned(),
        workspace_name: "ws".to_owned(),
        workspace_path: "/tmp/ws".to_owned(),
        sandbox_enabled: true,
        read_only: false,
        use_color: false,
        initial_fullscreen: false,
        mouse_scroll: true,
        markdown_line_numbers: true,
        status_bar: StatusBarConfig::default(),
        memory_count: 0,
        builtin_command_count: 1,
        custom_command_count: 0,
        skill_count: 0,
    };
    let mut state = TuiState::new(tui_cfg, session_info.clone(), Vec::new(), Vec::new(), 100);
    let mut sink = TuiCommandSink::new(None, "resume", false);
    sink.write_notice("resumed session demo").unwrap();
    sink.write_notice("fallback warning: missing credentials")
        .unwrap();

    let banner = BannerInfo {
        version: "0.0.4".to_owned(),
        model_id: "claude-sonnet-5-6".to_owned(),
        provider_id: "anthropic".to_owned(),
        provider_ready: true,
        api_key_status: "env:ANTHROPIC_API_KEY".to_owned(),
        protocol: WireProtocol::AnthropicMessages,
        thinking: ThinkingMode::Disabled,
        effort: None,
        policy_mode: PolicyMode::Standard,
        sandbox_enabled: true,
        workspace: "/tmp/ws".to_owned(),
        git_branch: None,
        session_id: sid,
        memory_count: 0,
        builtin_command_count: 1,
        custom_command_count: 0,
        skill_count: 0,
    };
    state.apply_tui_event(
        TuiEvent::ResetSession {
            session: Box::new(session_info),
            banner: Box::new(banner),
            history: Vec::new(),
        },
        100,
    );
    let (tui_evts, _) = sink.drain();
    for evt in tui_evts {
        state.apply_tui_event(evt, 100);
    }

    let notices: Vec<&str> = state
        .transcript
        .entries()
        .iter()
        .filter_map(|e| match e {
            TranscriptEntry::Notice { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(notices.iter().any(|n| n.contains("resumed session demo")));
    assert!(
        notices
            .iter()
            .any(|n| n.contains("fallback warning: missing credentials"))
    );
}

#[test]
fn adjacent_delta_merging_preserves_turn_approval_and_lifecycle_boundaries() {
    use medal_protocol::{CapabilityKind, StopReason, TokenUsage, ToolCallId, TurnId};
    let turn_id = TurnId::new();
    let text = |turn_id, delta: &str| AgentEvent::ModelTextDelta {
        turn_id,
        delta: delta.into(),
    };
    let thought = |delta: &str| AgentEvent::ModelThinkingDelta {
        turn_id,
        delta: delta.into(),
    };
    let approval = AgentEvent::ApprovalRequested {
        turn_id,
        call_id: ToolCallId::new("call_1").unwrap(),
        tool_name: "shell".into(),
        input: serde_json::json!({}),
        capability: CapabilityKind::ProcessExec,
        reason: "ask".into(),
        options: medal_protocol::ApprovalOptions::default(),
    };
    let done = AgentEvent::TurnCompleted {
        turn_id,
        usage: TokenUsage::default(),
        stop_reason: StopReason::EndTurn,
    };
    let other = TurnId::new();
    let mut batch = Vec::new();
    for event in [
        thought("a"),
        thought("b"),
        text(turn_id, "中"),
        text(turn_id, "文"),
        approval.clone(),
        text(turn_id, "c"),
        text(other, "d"),
        done.clone(),
    ] {
        push_batch_event(&mut batch, event);
    }
    assert_eq!(
        batch,
        [
            thought("ab"),
            text(turn_id, "中文"),
            approval,
            text(turn_id, "c"),
            text(other, "d"),
            done
        ]
    );
}

fn build_fullscreen_test_session<'a>(
    cfg_path: &'a Path,
    args: &'a [&'a str],
    initial_global: Option<crate::config::FileConfig>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = (SessionController, TuiState)> + 'a>> {
    Box::pin(async move {
        use clap::Parser;

        use crate::auth::AuthStore;
        use crate::cli::Cli;
        use crate::config::resolve_config_with_auth;

        let cli = Cli::parse_from(args);
        let catalog = ModelCatalog::builtin();
        let auth = AuthStore::new();
        let cfg = resolve_config_with_auth(
            &cli,
            initial_global.clone(),
            None,
            &catalog,
            false,
            &auth,
            |_| None,
        )
        .unwrap();
        let wired = crate::wiring::spawn_wired_session_with_options(
            &cfg,
            crate::wiring::build_provider_for_interactive(&cfg)
                .unwrap()
                .0,
            None,
            None,
            &crate::wiring::SessionWiringOptions::default(),
        )
        .await
        .unwrap();
        let mut ctrl = SessionController::with_auth_and_issues(
            wired,
            cfg,
            initial_global,
            None,
            catalog,
            auth,
            true,
            Vec::new(),
        );
        ctrl.global_config_path = cfg_path.to_path_buf();
        let snap = ctrl.wired.handle.status().await.unwrap();
        let state = TuiState::new(
            build_tui_config(&ctrl),
            build_session_info(&ctrl, &snap).await,
            Vec::new(),
            Vec::new(),
            100,
        );
        (ctrl, state)
    })
}

#[tokio::test]
async fn fullscreen_slash_persists_across_restarts() {
    use crate::config::load_toml_file;

    let tmp = tempdir().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    std::fs::write(&cfg_path, "# user comment\n[tui]\nmouse_scroll = true\n").unwrap();

    // 1. Initial launch starts inline; `/fullscreen` enters fullscreen and saves to config.toml
    let initial_global = load_toml_file(&cfg_path).unwrap();
    let (mut ctrl, mut state) =
        build_fullscreen_test_session(&cfg_path, &["medal", "--no-sandbox"], initial_global).await;
    assert!(!state.is_fullscreen());
    assert!(!ctrl.cfg.tui.fullscreen);

    let (acts, notice, is_error) = apply_fullscreen_slash_command("", &mut ctrl, &mut state, 100);
    assert!(!is_error, "{notice}");
    assert!(notice.contains("saved"), "{notice}");
    assert_eq!(
        acts,
        vec![TuiAction::EnterFullscreen {
            mouse_capture: true
        }]
    );
    assert!(state.is_fullscreen());
    assert!(ctrl.cfg.tui.fullscreen);
    let raw = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(raw.contains("# user comment"), "{raw}");
    assert!(raw.contains("fullscreen = true"), "{raw}");
    assert!(raw.contains("mouse_scroll = true"), "{raw}");
    ctrl.wired.shutdown().await;

    // 2. Subsequent launch without `--fullscreen` automatically starts in fullscreen
    let reloaded = load_toml_file(&cfg_path).unwrap();
    let (mut ctrl2, mut state2) =
        build_fullscreen_test_session(&cfg_path, &["medal", "--no-sandbox"], reloaded).await;
    assert!(ctrl2.cfg.tui.fullscreen);
    assert!(state2.is_fullscreen());

    // 3. `/fullscreen off` leaves fullscreen and persists `fullscreen = false`
    let (acts, notice, is_error) =
        apply_fullscreen_slash_command("off", &mut ctrl2, &mut state2, 100);
    assert!(!is_error, "{notice}");
    assert_eq!(acts, vec![TuiAction::LeaveFullscreen]);
    assert!(!state2.is_fullscreen());
    assert!(!ctrl2.cfg.tui.fullscreen);
    let raw_off = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(raw_off.contains("fullscreen = false"), "{raw_off}");
    ctrl2.wired.shutdown().await;

    // 4. Subsequent launch after `/fullscreen off` starts inline again
    let reloaded_off = load_toml_file(&cfg_path).unwrap();
    let (ctrl3, state3) =
        build_fullscreen_test_session(&cfg_path, &["medal", "--no-sandbox"], reloaded_off.clone())
            .await;
    assert!(!ctrl3.cfg.tui.fullscreen);
    assert!(!state3.is_fullscreen());
    ctrl3.wired.shutdown().await;

    // 5. Started via CLI `--fullscreen` while disk has `fullscreen = false`: explicit `/fs on` saves
    let (mut ctrl4, mut state4) = build_fullscreen_test_session(
        &cfg_path,
        &["medal", "--no-sandbox", "--fullscreen"],
        reloaded_off,
    )
    .await;
    assert!(state4.is_fullscreen());
    let (acts, notice, is_error) =
        apply_fullscreen_slash_command("on", &mut ctrl4, &mut state4, 100);
    assert!(!is_error, "{notice}");
    assert_eq!(acts, [] as [TuiAction; 0]);
    assert!(notice.contains("saved"), "{notice}");
    assert!(
        std::fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("fullscreen = true")
    );
    ctrl4.wired.shutdown().await;
}

#[tokio::test]
async fn fullscreen_slash_respects_ephemeral_and_invalid_config_errors() {
    use crate::config::load_toml_file;
    use crate::doctor::StartupIssue;

    let tmp = tempdir().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    std::fs::write(&cfg_path, "[tui]\nfullscreen = true\n").unwrap();

    // 1. `--ephemeral` toggles live without modifying config.toml
    let reloaded_on = load_toml_file(&cfg_path).unwrap();
    let (mut ctrl, mut state) = build_fullscreen_test_session(
        &cfg_path,
        &["medal", "--no-sandbox", "--ephemeral"],
        reloaded_on,
    )
    .await;
    assert!(state.is_fullscreen());
    let (acts, notice, is_error) =
        apply_fullscreen_slash_command("off", &mut ctrl, &mut state, 100);
    assert!(!is_error, "{notice}");
    assert!(notice.contains("--ephemeral"), "{notice}");
    assert_eq!(acts, vec![TuiAction::LeaveFullscreen]);
    assert!(!state.is_fullscreen());
    assert!(!ctrl.cfg.tui.fullscreen);
    assert!(
        std::fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("fullscreen = true")
    );
    ctrl.wired.shutdown().await;

    // 2. Invalid global config still switches fullscreen live and reports save failure
    let reloaded_for_err = load_toml_file(&cfg_path).unwrap();
    let (mut ctrl2, mut state2) =
        build_fullscreen_test_session(&cfg_path, &["medal", "--no-sandbox"], reloaded_for_err)
            .await;
    ctrl2
        .startup_issues
        .push(StartupIssue::InvalidGlobalConfig {
            path: cfg_path.clone(),
            error: "broken toml".to_owned(),
        });
    let (acts, notice, is_error) =
        apply_fullscreen_slash_command("off", &mut ctrl2, &mut state2, 100);
    assert!(is_error, "{notice}");
    assert!(notice.contains("not saved"), "{notice}");
    assert_eq!(acts, vec![TuiAction::LeaveFullscreen]);
    assert!(!state2.is_fullscreen());
    assert!(!ctrl2.cfg.tui.fullscreen);
    assert!(
        std::fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("fullscreen = true")
    );
    ctrl2.wired.shutdown().await;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn selecting_cli_approvers_preserves_worker_and_other_approval_profiles() {
    use crate::config::load_toml_file;
    use crate::reviewer::Reviewer;
    let root = tempdir().unwrap();
    let path = root.path().join("config.toml");
    std::fs::write(&path,"[approval]\ntimeout_secs = 25\n# keep my command\n[approval.providers.external]\ntype = 'command'\ncommand = '/usr/bin/false'\n").unwrap();
    let args = [
        "medal",
        "--no-skills",
        "--no-memory",
        "--workspace",
        root.path().to_str().unwrap(),
    ];
    let (mut ctrl, _state) =
        build_fullscreen_test_session(&path, &args, load_toml_file(&path).unwrap()).await;
    let original = ctrl.cfg.model_id.clone();
    let cli_one = Reviewer::Cli {
        command: "/usr/bin/false".into(),
        args: vec![
            "--print".into(),
            "--system-prompt".into(),
            "{system_prompt}".into(),
        ],
        pass_env: vec![],
        instructions_file: None,
    };
    ctrl.set_default_approver("my-cli", Some(cli_one))
        .await
        .unwrap();
    assert_eq!(ctrl.wired.handle.status().await.unwrap().model, original);
    let saved = load_toml_file(&path).unwrap().unwrap().approval.unwrap();
    assert_eq!(saved.provider, "my-cli");
    assert_eq!(saved.timeout_secs, 25);
    assert!(matches!(
        &saved.providers["my-cli"],
        Reviewer::Cli { command, .. } if command == std::path::Path::new("/usr/bin/false")
    ));
    assert!(saved.providers.contains_key("external"));
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .contains("# keep my command")
    );
    let cli_two = Reviewer::Cli {
        command: "/usr/bin/false".into(),
        args: vec!["exec".into(), "-".into()],
        pass_env: vec!["CUSTOM_HOME".into()],
        instructions_file: None,
    };
    ctrl.set_default_approver("other-cli", Some(cli_two))
        .await
        .unwrap();
    assert_eq!(ctrl.wired.handle.status().await.unwrap().model, original);
    let saved = load_toml_file(&path).unwrap().unwrap().approval.unwrap();
    assert_eq!(saved.provider, "other-cli");
    assert_eq!(saved.timeout_secs, 25);
    assert!(saved.providers.contains_key("my-cli"));
    assert!(saved.providers.contains_key("external"));
    ctrl.cfg.ephemeral = true;
    ctrl.set_default_approver("human", None).await.unwrap();
    assert_eq!(ctrl.cfg.approval.provider, "human");
    assert_eq!(
        load_toml_file(&path)
            .unwrap()
            .unwrap()
            .approval
            .unwrap()
            .provider,
        "other-cli"
    );
    ctrl.wired.handle.shutdown().await.unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn seed_bypass_session_with_approvals(
    sessions_dir: &std::path::Path,
    workspace_root: &std::path::Path,
    model: &str,
    provider: &str,
) -> medal_protocol::SessionId {
    use medal_core::SessionStore;
    use medal_protocol::{
        ApprovalDecision, EntryPayload, PolicyMode, SessionEntry, SessionId, ToolCallId, TurnId,
    };

    let store = medal_store::JsonlSessionStore::new(sessions_dir);
    let sid = SessionId::new();
    let e1 = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: model.to_owned(),
            provider: Some(provider.to_owned()),
            system_prompt: String::new(),
            workspace_root: Some(workspace_root.display().to_string()),
            policy_mode: Some(PolicyMode::Standard),
            thinking: None,
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        2_000,
        EntryPayload::PolicyModeChanged {
            previous: PolicyMode::Standard,
            current: PolicyMode::BypassApprovals,
        },
    );
    let e3 = SessionEntry::new(
        Some(e2.id),
        3_000,
        EntryPayload::ApprovalRecorded {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("c1").unwrap(),
            tool_name: "shell_exec".into(),
            decision: ApprovalDecision::ApproveOnce,
            review: None,
        },
    );
    let e4 = SessionEntry::new(
        Some(e3.id),
        4_000,
        EntryPayload::ApprovalRecorded {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("c2").unwrap(),
            tool_name: "write_file".into(),
            decision: ApprovalDecision::Deny { reason: None },
            review: None,
        },
    );
    for entry in [&e1, &e2, &e3, &e4] {
        store.append(&sid, entry).await.unwrap();
    }
    sid
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn approver_blocks_yolo_confirmation_reloads_from_disk_and_clamps_bypass_resume() {
    use crate::config::load_toml_file;
    use crate::reviewer::Reviewer;
    use medal_protocol::PolicyMode;

    let root = tempdir().unwrap();
    let cfg_path = root.path().join("config.toml");
    let sessions_dir = root.path().join("sessions");
    std::fs::write(
        &cfg_path,
        "[approval]\ntimeout_secs = 20\n[approval.providers.ext]\ntype = 'command'\ncommand = '/usr/bin/false'\n",
    )
    .unwrap();
    let args = [
        "medal",
        "--no-skills",
        "--no-memory",
        "--workspace",
        root.path().to_str().unwrap(),
        "--session-dir",
        sessions_dir.to_str().unwrap(),
    ];
    let (mut ctrl, _state) =
        build_fullscreen_test_session(&cfg_path, &args, load_toml_file(&cfg_path).unwrap()).await;

    // 1. Activating an approver blocks YOLO before yolo_confirmed can be flipped.
    ctrl.set_default_approver("ext", None).await.unwrap();
    assert!(ctrl.validate_can_enable_yolo().is_err());
    let mut sink = TuiCommandSink::new(None, "/yolo", false);
    assert!(ctrl.enable_yolo_live(&mut sink).await.is_err());
    assert!(!ctrl.yolo_confirmed);

    // 2. Editing [approval] on disk and calling reload_from_disk refreshes active approval settings.
    std::fs::write(
        &cfg_path,
        "[approval]\nprovider = 'ext'\ntimeout_secs = 45\n[approval.providers.ext]\ntype = 'command'\ncommand = '/usr/bin/false'\n[approval.providers.ext2]\ntype = 'command'\ncommand = '/usr/bin/true'\n",
    )
    .unwrap();
    ctrl.reload_from_disk(None).await.unwrap();
    assert_eq!(ctrl.cfg.approval.timeout_secs, 45);
    assert!(ctrl.cfg.approval.providers.contains_key("ext2"));

    // 3. Resuming a session that saved BypassApprovals clamps to Standard instead of failing set_reviewer.
    let sid = seed_bypass_session_with_approvals(
        &sessions_dir,
        root.path(),
        &ctrl.cfg.model_id,
        &ctrl.cfg.catalog_entry.provider_id,
    )
    .await;
    let mut resume_sink = TuiCommandSink::new(None, "/resume", false);
    ctrl.switch_session(sid, None, &mut resume_sink)
        .await
        .unwrap();
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);

    // 4. /approvals emits a single CommandReport card rather than one per approval record.
    let mut approvals_sink = TuiCommandSink::new(None, "/approvals", false);
    ctrl.execute_slash("approvals", "", &mut approvals_sink)
        .await
        .unwrap();
    let (tui_evts, _) = approvals_sink.drain();
    let reports: Vec<&str> = tui_evts
        .iter()
        .filter_map(|e| match e {
            TuiEvent::CommandReport { body, .. } => Some(body.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].contains("shell_exec") && reports[0].contains("write_file"));
    assert!(matches!(
        ctrl.cfg.approval.providers.get("ext"),
        Some(Reviewer::Command { .. })
    ));
    ctrl.wired.shutdown().await;
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn reload_and_sandbox_hardening_protect_active_reviewer_and_session_dir() {
    use crate::commands::SandboxPolicyUpdate;
    use crate::config::load_toml_file;
    use medal_protocol::PolicyMode;
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().unwrap();
    let ws = root.path().join("ws");
    let cfg_path = root.path().join("config.toml");
    let sessions_dir = root.path().join("sessions");
    let bin_dir = root.path().join("safe-bin");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&sessions_dir).unwrap();
    std::fs::create_dir_all(&bin_dir).unwrap();
    let hook_bin = bin_dir.join("rev-hook");
    std::fs::write(&hook_bin, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&hook_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    // Start in read-only mode so tempdir is not writable, allowing hook_bin to be trusted,
    // or use /usr/bin/false which is always outside /tmp.
    std::fs::write(
        &cfg_path,
        "[approval]\nprovider = 'ext'\n[approval.providers.ext]\ntype = 'command'\ncommand = '/usr/bin/false'\n",
    )
    .unwrap();
    let args = [
        "medal",
        "--no-skills",
        "--no-memory",
        "--workspace",
        ws.to_str().unwrap(),
        "--session-dir",
        sessions_dir.to_str().unwrap(),
    ];
    let (mut ctrl, _state) =
        build_fullscreen_test_session(&cfg_path, &args, load_toml_file(&cfg_path).unwrap()).await;
    assert_eq!(ctrl.cfg.approval.provider, "ext");

    // 1. Widening extra_writable_paths via reload over the active reviewer's directory is rejected.
    std::fs::write(
        &cfg_path,
        "[sandbox_policy]\nextra_writable_paths = ['/usr/bin']\n[approval]\nprovider = 'ext'\n[approval.providers.ext]\ntype = 'command'\ncommand = '/usr/bin/false'\n",
    )
    .unwrap();
    let widen_err = ctrl.reload_from_disk(None).await.unwrap_err();
    assert!(
        widen_err.to_string().contains("outside writable"),
        "expected writable-root rejection, got: {widen_err}"
    );
    assert_eq!(ctrl.cfg.approval.provider, "ext");

    // 2. Malformed config.toml on reload must NOT silently uninstall the active approver.
    std::fs::write(&cfg_path, "this is = [broken toml\n").unwrap();
    ctrl.reload_from_disk(None).await.unwrap();
    assert_eq!(ctrl.cfg.approval.provider, "ext");
    assert!(
        ctrl.cfg
            .config_warnings
            .iter()
            .any(|w| w.contains("kept active approval configuration"))
    );

    // 3. /sandbox allow-write targeting session_dir must be rejected.
    let sess_err = ctrl
        .apply_sandbox_policy_update(SandboxPolicyUpdate::AllowWrite(sessions_dir.clone()))
        .await
        .unwrap_err();
    assert!(
        sess_err.to_string().contains("session storage"),
        "expected session storage rejection, got: {sess_err}"
    );

    // 4. Simultaneously setting approval.provider = "human" and sandbox = false succeeds atomically.
    std::fs::write(
        &cfg_path,
        "sandbox = false\n[approval]\nprovider = 'human'\n[approval.providers.ext]\ntype = 'command'\ncommand = '/usr/bin/false'\n",
    )
    .unwrap();
    ctrl.reload_from_disk(None).await.unwrap();
    assert_eq!(ctrl.cfg.approval.provider, "human");
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);
    assert!(!ctrl.cfg.sandbox_enabled);

    ctrl.wired.shutdown().await;

    // 5. Explicit CLI --approver override is preserved across /config reload.
    std::fs::write(
        &cfg_path,
        "[approval]\nprovider = 'ext'\n[approval.providers.ext]\ntype = 'command'\ncommand = '/usr/bin/false'\n",
    )
    .unwrap();
    let cli_override_args = [
        "medal",
        "--no-skills",
        "--no-memory",
        "--approver",
        "human",
        "--workspace",
        ws.to_str().unwrap(),
        "--session-dir",
        sessions_dir.to_str().unwrap(),
    ];
    let (mut ctrl2, _) = build_fullscreen_test_session(
        &cfg_path,
        &cli_override_args,
        load_toml_file(&cfg_path).unwrap(),
    )
    .await;
    assert_eq!(ctrl2.cfg.approval.provider, "human");
    ctrl2.reload_from_disk(None).await.unwrap();
    assert_eq!(ctrl2.cfg.approval.provider, "human");
    ctrl2.wired.shutdown().await;
}
