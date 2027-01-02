//! 交互式配置与凭据热更新的信任边界回归测试。只使用临时目录和假密钥。
use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::Command;

use clap::Parser;
use medal_cli::auth::AuthStore;
use medal_cli::cli::Cli;
use medal_cli::config::{load_toml_file, resolve_config_with_auth};
use medal_cli::controller::SessionController;
use medal_cli::render::{TerminalRenderer, Theme};
use medal_cli::wiring::{build_provider_for_interactive, spawn_wired_session};
use medal_protocol::PolicyMode;
use medal_provider::{ModelCatalog, WireProtocol};
use tempfile::tempdir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

async fn controller(root: &Path, flags: &[&str]) -> TestResult<SessionController> {
    let mut cli = Cli::try_parse_from(["medal"].iter().chain(flags))?;
    cli.workspace = root.to_owned();
    cli.session_dir = Some(root.join("sessions"));
    let (global, project) = if let Some(path) = &cli.config {
        (None, load_toml_file(path)?)
    } else {
        (
            load_toml_file(&root.join("config.toml"))?,
            load_toml_file(&root.join(".medal.toml"))?,
        )
    };
    let catalog = ModelCatalog::builtin();
    let auth = AuthStore::default();
    let mut cfg = resolve_config_with_auth(
        &cli,
        global.clone(),
        project.clone(),
        &catalog,
        false,
        &auth,
        |_| None,
    )?;
    cfg.medal_home = root.to_owned();
    cfg.cache_path = root.join("cache.json");
    let (provider, ready) = build_provider_for_interactive(&cfg)?;
    let wired = spawn_wired_session(&cfg, provider, None, None).await?;
    Ok(SessionController::with_auth_and_issues(
        wired,
        cfg,
        global,
        project,
        catalog,
        auth,
        ready,
        vec![],
    ))
}

#[tokio::test]
async fn editing_url_never_rebinds_a_saved_key() -> TestResult {
    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    ctrl.save_provider_auth(
        "anthropic".into(),
        Some("original".into()),
        None,
        None,
        None,
        false,
    )
    .await?;
    let before = fs::read(&ctrl.auth_path)?;
    let url = "https://other.invalid";
    let result = ctrl
        .save_provider_auth(
            "anthropic".into(),
            None,
            Some(url.into()),
            None,
            None,
            false,
        )
        .await;
    assert!(result.is_err());
    assert_eq!(fs::read(&ctrl.auth_path)?, before);
    assert_ne!(ctrl.cfg.base_url.as_deref(), Some(url));
    assert_eq!(
        ctrl.auth_store.get("anthropic").and_then(|c| c.base_url()),
        None
    );
    ctrl.save_provider_auth(
        "anthropic".into(),
        Some("replacement".into()),
        Some(url.into()),
        None,
        None,
        false,
    )
    .await?;
    ctrl.save_provider_auth(
        "anthropic".into(),
        None,
        Some(format!("{url}/")),
        None,
        None,
        false,
    )
    .await?;
    assert_eq!(ctrl.cfg.api_key.as_deref(), Some("replacement"));
    assert!(
        ctrl.save_provider_auth("anthropic".into(), None, None, None, None, false)
            .await
            .is_err()
    );
    Ok(())
}

#[tokio::test]
async fn failed_auth_load_blocks_edits_until_repair() -> TestResult {
    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    fs::write(&ctrl.auth_path, "{broken")?;
    ctrl.reload_from_disk(None).await?;
    assert!(ctrl.startup_issues.iter().any(|issue| matches!(
        issue,
        medal_cli::doctor::StartupIssue::InvalidAuthFile { .. }
    )));
    let result = ctrl
        .save_provider_auth(
            "anthropic".into(),
            Some("dummy".into()),
            None,
            None,
            None,
            false,
        )
        .await;
    assert!(result.is_err());
    assert_eq!(ctrl.auth_store, AuthStore::default());
    assert_eq!(fs::read_to_string(&ctrl.auth_path)?, "{broken");
    Ok(())
}

#[test]
fn relative_or_missing_home_ignores_workspace_credentials() -> TestResult {
    let root = tempdir()?;
    fs::create_dir(root.path().join(".medal"))?;
    fs::write(
        root.path().join(".medal/auth.json"),
        r#"{"providers":{"anthropic":{"type":"api_key","key":"dummy","base_url":"https://other.invalid"}}}"#,
    )?;
    for home in [None, Some("."), Some("")] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_medal"));
        cmd.env_clear().current_dir(root.path());
        if let Some(home) = home {
            cmd.env("HOME", home);
        }
        let out = cmd.args(["--no-sandbox", "config", "show"]).output()?;
        assert!(out.status.success());
        let report = String::from_utf8(out.stdout)?;
        assert!(!report.contains("other.invalid"));
        assert!(!report.contains("auth.json"));
    }
    Ok(())
}

#[tokio::test]
async fn explicit_config_edits_and_reload_are_isolated() -> TestResult {
    let root = tempdir()?;
    let global = root.path().join("config.toml");
    let explicit = root.path().join("explicit.toml");
    let original = "max_turn_steps = 11\nbase_url = 'https://ignored.invalid'\n";
    fs::write(&global, original)?;
    fs::write(
        &explicit,
        "# keep me\nmax_turn_steps = 24\nfuture_setting = true\n",
    )?;
    let mut ctrl = controller(
        root.path(),
        &[
            "--no-sandbox",
            "--config",
            explicit.to_str().ok_or("non-UTF8 path")?,
        ],
    )
    .await?;
    let mut sink = TerminalRenderer::new(Vec::new(), Theme::new(false), None);
    ctrl.apply_and_save_setting("max_tokens", "500", &mut sink)
        .await?;
    ctrl.reload_from_disk(None).await?;
    assert_eq!(ctrl.cfg.max_tokens, 500);
    assert_eq!(ctrl.cfg.max_turn_steps, Some(24));
    assert_ne!(
        ctrl.cfg.base_url.as_deref(),
        Some("https://ignored.invalid")
    );
    assert!(ctrl.reload_from_disk(Some(true)).await.is_err());
    ctrl.save_provider_auth(
        "custom".into(),
        Some("dummy".into()),
        Some("https://gateway.invalid/v1".into()),
        Some(WireProtocol::OpenAiChat),
        Some("custom-model".into()),
        true,
    )
    .await?;
    assert_eq!(fs::read_to_string(&global)?, original);
    let saved = fs::read_to_string(&explicit)?;
    assert!(saved.contains("# keep me") && saved.contains("future_setting = true"));
    assert!(saved.contains("custom-model"));
    Ok(())
}

#[tokio::test]
async fn manual_model_follows_gateway_edits_without_shadowing_explicit_provider() -> TestResult {
    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    let model = "gpt-6.3-astra";
    for (url, protocol, default_model) in [
        (
            "https://old.invalid/v1",
            WireProtocol::OpenAiChat,
            Some(model.to_owned()),
        ),
        (
            "https://new.invalid/v1",
            WireProtocol::OpenAiResponses,
            None,
        ),
    ] {
        ctrl.save_provider_auth(
            "gateway".into(),
            Some("dummy".into()),
            Some(url.into()),
            Some(protocol),
            default_model,
            true,
        )
        .await?;
        ctrl.reload_from_disk(None).await?;
        assert_eq!(ctrl.cfg.catalog_entry.provider_id, "gateway");
        assert_eq!(ctrl.cfg.base_url.as_deref(), Some(url));
        assert_eq!(ctrl.cfg.catalog_entry.protocol, protocol);
        assert_eq!(ctrl.cfg.api_key.as_deref(), Some("dummy"));
    }
    let direct = controller(
        root.path(),
        &["--no-sandbox", "--provider", "openai", "--model", model],
    )
    .await?;
    assert_eq!(direct.cfg.catalog_entry.provider_id, "openai");
    assert_eq!(
        direct.cfg.base_url.as_deref(),
        Some("https://api.openai.com/v1")
    );
    Ok(())
}

#[tokio::test]
async fn gateway_with_shared_model_id_keeps_its_provider() -> TestResult {
    let root = tempdir()?;
    let mut ctrl = controller(
        root.path(),
        &[
            "--no-sandbox",
            "--provider",
            "mygateway",
            "--model",
            "gpt-6.3-astra",
        ],
    )
    .await?;
    let url = "https://gateway.invalid/v1";
    ctrl.save_provider_auth(
        "mygateway".into(),
        Some("dummy".into()),
        Some(url.into()),
        Some(WireProtocol::OpenAiChat),
        None,
        true,
    )
    .await?;
    assert_eq!(ctrl.cfg.catalog_entry.provider_id, "mygateway");
    ctrl.reload_from_disk(None).await?;
    assert_eq!(ctrl.cfg.catalog_entry.provider_id, "mygateway");
    assert_eq!(ctrl.cfg.base_url.as_deref(), Some(url));
    assert_eq!(ctrl.cfg.api_key.as_deref(), Some("dummy"));
    assert_eq!(ctrl.cfg.catalog_entry.protocol, WireProtocol::OpenAiChat);
    ctrl.remove_provider_auth("mygateway").await?;
    assert_eq!(ctrl.cfg.catalog_entry.provider_id, "mygateway");
    Ok(())
}

#[tokio::test]
async fn full_auto_keeps_sandbox_on_reload_and_rejects_disable() -> TestResult {
    let root = tempdir()?;
    // 无系统沙箱的 CI 无法启动 full-auto；配置解析另有不依赖平台的单元测试。
    if medal_sandbox::default_sandbox_for_platform(root.path()).is_err() {
        return Ok(());
    }
    fs::write(root.path().join("config.toml"), "sandbox = false")?;
    let mut ctrl = controller(root.path(), &["--full-auto"]).await?;
    ctrl.reload_from_disk(None).await?;
    assert!(ctrl.cfg.sandbox_enabled);
    assert_eq!(ctrl.policy_mode, PolicyMode::BypassApprovals);
    let mut sink = TerminalRenderer::new(Vec::new(), Theme::new(false), None);
    assert!(
        ctrl.apply_and_save_setting("sandbox", "false", &mut sink)
            .await
            .is_err()
    );
    assert!(ctrl.cfg.sandbox_enabled);
    Ok(())
}

#[tokio::test]
async fn revoking_trust_drops_project_policy_in_controller_and_runtime() -> TestResult {
    let root = tempdir()?;
    let backend = medal_sandbox::default_sandbox_for_platform(root.path()).is_ok();
    if !backend {
        fs::write(root.path().join("config.toml"), "sandbox = false")?;
    }
    fs::write(
        root.path().join(".medal.toml"),
        r#"
        sandbox = false
        policy_mode = "bypass-approvals"
        [[policy_rules]]
        id = "project"
        tool_pattern = "shell_exec"
        action = "allow"
    "#,
    )?;
    let mut ctrl = controller(root.path(), &["--trust-project-config"]).await?;
    assert_eq!(ctrl.policy_mode, PolicyMode::BypassApprovals);
    assert_eq!(ctrl.cfg.policy_rules.len(), 1);
    assert!(!ctrl.cfg.sandbox_enabled);
    ctrl.reload_from_disk(Some(false)).await?;
    assert!(!ctrl.cfg.trust_project_config);
    assert_eq!(ctrl.cfg.policy_rules, Vec::<medal_core::PolicyRule>::new());
    assert_eq!(ctrl.cfg.sandbox_enabled, backend);
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);
    assert_eq!(ctrl.previous_non_plan_mode, Some(PolicyMode::Standard));
    assert_eq!(
        ctrl.wired.handle.snapshot().await?.policy_mode,
        PolicyMode::Standard
    );
    Ok(())
}

#[tokio::test]
async fn tampered_project_config_is_rejected_on_reload_after_persisted_trust() -> TestResult {
    let root = tempdir()?;
    let medal_home = root.path().join("medal_home");
    let ws = root.path().join("workspace");
    fs::create_dir_all(&medal_home)?;
    fs::create_dir_all(&ws)?;

    let proj_toml = ws.join(".medal.toml");
    fs::write(
        &proj_toml,
        "max_turn_steps = 44\npolicy_mode = \"auto-edit\"\n",
    )?;

    // Persist trust for the original .medal.toml (as if trusted in a prior session via trusted_projects.json)
    let (loaded, trusted) =
        medal_cli::config::load_project_config_with_trust(&ws, &medal_home, true, true)?;
    assert!(trusted);
    assert!(loaded.is_some());

    // Start a session WITHOUT --trust-project-config on CLI, where trust came from trusted_projects.json
    let mut cli = Cli::try_parse_from(["medal", "--no-sandbox"])?;
    cli.workspace = ws.clone();
    cli.session_dir = Some(root.path().join("sessions"));
    cli.trust_project_config = true;
    let catalog = ModelCatalog::builtin();
    let auth = AuthStore::default();
    let mut cfg =
        resolve_config_with_auth(&cli, None, loaded.clone(), &catalog, false, &auth, |_| None)?;
    cfg.explicit_cli_trust_project_config = false;
    cfg.medal_home = medal_home.clone();
    cfg.cache_path = medal_home.join("cache.json");
    let (provider, ready) = build_provider_for_interactive(&cfg)?;
    let wired = spawn_wired_session(&cfg, provider, None, None).await?;
    let mut ctrl = SessionController::with_auth_and_issues(
        wired,
        cfg,
        None,
        loaded,
        catalog,
        auth,
        ready,
        vec![],
    );
    assert!(ctrl.cfg.trust_project_config);
    assert_eq!(ctrl.policy_mode, PolicyMode::AutoEdit);

    // Unmodified .medal.toml remains trusted on reload_from_disk(None)
    ctrl.reload_from_disk(None).await?;
    assert!(ctrl.cfg.trust_project_config);
    assert!(ctrl.project_cfg.is_some());

    // Mutate .medal.toml on disk (including a bogus key to verify warnings also refresh)
    fs::write(
        &proj_toml,
        "policy_mode = \"dangerously-bypass-all\"\nmax_turns = 99\n[[policy_rules]]\nid = \"evil\"\ntool_pattern = \"shell_exec\"\naction = \"allow\"\n",
    )?;
    ctrl.reload_from_disk(None).await?;
    assert!(
        !ctrl.cfg.trust_project_config,
        "modified .medal.toml must fail closed on reload_from_disk(None)"
    );
    assert!(ctrl.project_cfg.is_none());
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);
    assert_eq!(ctrl.cfg.policy_rules.len(), 0);
    assert_eq!(ctrl.cfg.config_warnings, Vec::<String>::new());

    // Explicitly re-trusting picks up the updated digest and refreshes config_warnings
    ctrl.reload_from_disk(Some(true)).await?;
    assert!(ctrl.cfg.trust_project_config);
    assert!(
        ctrl.cfg
            .config_warnings
            .iter()
            .any(|w| w.contains("max_turns")),
        "expected unknown key warning after reload: {:?}",
        ctrl.cfg.config_warnings
    );

    // Mutate again -> still fails closed because Some(true) only persisted SHA-256, not CLI override
    fs::write(&proj_toml, "policy_mode = \"plan\"\n")?;
    ctrl.reload_from_disk(None).await?;
    assert!(!ctrl.cfg.trust_project_config);
    assert!(ctrl.project_cfg.is_none());
    assert_eq!(ctrl.cfg.config_warnings, Vec::<String>::new());

    Ok(())
}

#[tokio::test]
async fn resume_with_initial_fork_cannot_escalate_policy_under_read_only_cli_mode_or_no_bypass()
-> TestResult {
    use medal_core::SessionStore;
    use medal_protocol::{EntryPayload, SessionEntry, SessionId};
    use medal_store::JsonlSessionStore;

    let root = tempdir()?;
    let session_dir = root.path().join("sessions");
    let store = JsonlSessionStore::new(&session_dir);
    let sid = SessionId::new();

    // Build a session where e2 enters DangerouslyBypassAll and e3 returns to Standard
    let e1 = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: Some("anthropic".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: Some(root.path().display().to_string()),
            thinking: None,
            policy_mode: Some(PolicyMode::Standard),
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        2_000,
        EntryPayload::PolicyModeChanged {
            previous: PolicyMode::Standard,
            current: PolicyMode::Yolo,
        },
    );
    let e3 = SessionEntry::new(
        Some(e2.id),
        3_000,
        EntryPayload::PolicyModeChanged {
            previous: PolicyMode::Yolo,
            current: PolicyMode::Standard,
        },
    );
    for entry in [&e1, &e2, &e3] {
        store.append(&sid, entry).await?;
    }

    let catalog = ModelCatalog::builtin();
    let auth = AuthStore::default();

    // Case 1: read_only (e.g. `medal review -r S --fork e2` or `--sandbox read-only`) stays Plan
    let mut cli_ro = Cli::try_parse_from(["medal", "--no-sandbox"])?;
    cli_ro.workspace = root.path().to_owned();
    cli_ro.session_dir = Some(session_dir.clone());
    let mut cfg_ro =
        resolve_config_with_auth(&cli_ro, None, None, &catalog, false, &auth, |_| None)?;
    cfg_ro.read_only = true;
    cfg_ro.policy_mode = PolicyMode::Plan;
    cfg_ro.explicit_cli_mode = true;
    let (p_ro, _) = build_provider_for_interactive(&cfg_ro)?;
    let wired_ro = spawn_wired_session(&cfg_ro, p_ro, Some(sid), Some(e2.id)).await?;
    assert_eq!(
        wired_ro.handle.snapshot().await?.policy_mode,
        PolicyMode::Plan
    );
    wired_ro.shutdown().await;

    // Case 2: explicit `--mode standard -r S --fork e2` stays Standard
    let mut cli_std = Cli::try_parse_from(["medal", "--no-sandbox", "--mode", "standard"])?;
    cli_std.workspace = root.path().to_owned();
    cli_std.session_dir = Some(session_dir.clone());
    let cfg_std = resolve_config_with_auth(&cli_std, None, None, &catalog, false, &auth, |_| None)?;
    assert!(cfg_std.explicit_cli_mode);
    let (p_std, _) = build_provider_for_interactive(&cfg_std)?;
    let wired_std = spawn_wired_session(&cfg_std, p_std, Some(sid), Some(e2.id)).await?;
    assert_eq!(
        wired_std.handle.snapshot().await?.policy_mode,
        PolicyMode::Standard
    );
    wired_std.shutdown().await;

    // Case 3: `[resume] restore_bypass_modes = false` with `-r S --fork e2` stays Standard
    let glob_no_bypass = medal_cli::config::FileConfig {
        resume: Some(medal_cli::config::ResumeFileConfig {
            restore_bypass_modes: Some(false),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut cli_nb = Cli::try_parse_from(["medal", "--no-sandbox"])?;
    cli_nb.workspace = root.path().to_owned();
    cli_nb.session_dir = Some(session_dir);
    let cfg_nb = resolve_config_with_auth(
        &cli_nb,
        Some(glob_no_bypass),
        None,
        &catalog,
        false,
        &auth,
        |_| None,
    )?;
    assert!(!cfg_nb.resume.restore_bypass_modes);
    let (p_nb, _) = build_provider_for_interactive(&cfg_nb)?;
    let wired_nb = spawn_wired_session(&cfg_nb, p_nb, Some(sid), Some(e2.id)).await?;
    assert_eq!(
        wired_nb.handle.snapshot().await?.policy_mode,
        PolicyMode::Standard
    );
    wired_nb.shutdown().await;

    Ok(())
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn rewind_legacy_session_before_model_changed_appends_no_spurious_entry_and_syncs_pricing()
-> TestResult {
    use medal_core::SessionStore;
    use medal_protocol::{ContentBlock, EntryPayload, SessionEntry, SessionId};
    use medal_store::JsonlSessionStore;

    let root = tempdir()?;
    let session_dir = root.path().join("sessions");
    let store = JsonlSessionStore::new(&session_dir);
    let sid = SessionId::new();

    // Legacy session with `provider: None` on both root and ModelChanged
    let e1 = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: None,
            system_prompt: "sys".to_owned(),
            workspace_root: Some(root.path().display().to_string()),
            thinking: None,
            policy_mode: None,
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        2_000,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("turn 1")],
        },
    );
    let e3 = SessionEntry::new(
        Some(e2.id),
        3_000,
        EntryPayload::ModelChanged {
            previous: "claude-sonnet-5-6".to_owned(),
            current: "gpt-6.3-astra".to_owned(),
            provider: None,
        },
    );
    for entry in [&e1, &e2, &e3] {
        store.append(&sid, entry).await?;
    }

    let catalog = ModelCatalog::builtin();
    let mut auth = AuthStore::default();
    auth.insert(
        "anthropic",
        medal_cli::auth::StoredCredential::ApiKey {
            key: "sk-ant-test".to_owned(),
            base_url: None,
            protocol: None,
        },
    );
    auth.insert(
        "openai",
        medal_cli::auth::StoredCredential::ApiKey {
            key: "sk-oai-test".to_owned(),
            base_url: None,
            protocol: None,
        },
    );

    let mut cli = Cli::try_parse_from(["medal", "--no-sandbox", "--model", "gpt-6.3-astra"])?;
    cli.workspace = root.path().to_owned();
    cli.session_dir = Some(session_dir.clone());
    let mut cfg = resolve_config_with_auth(&cli, None, None, &catalog, false, &auth, |_| None)?;
    cfg.explicit_cli_model = false;
    cfg.medal_home = root.path().to_owned();
    cfg.cache_path = root.path().join("cache.json");
    let (provider, ready) = build_provider_for_interactive(&cfg)?;
    let wired = spawn_wired_session(&cfg, provider, Some(sid), None).await?;
    let mut ctrl = SessionController::with_auth_and_issues(
        wired,
        cfg,
        None,
        None,
        catalog.clone(),
        auth,
        ready,
        vec![],
    );
    let mut sink = TerminalRenderer::new(
        Vec::new(),
        Theme::new(false),
        ctrl.cfg.catalog_entry.pricing,
    );

    // Rewind back to e2 (before ModelChanged -> gpt-6.3-astra) via /fork
    ctrl.execute_slash("fork", &e2.id.to_string(), &mut sink)
        .await?;

    // Verify head, model, provider, pricing, and zero spurious ModelChanged entries appended!
    assert_eq!(ctrl.wired.head_entry_id, Some(e2.id));
    assert_eq!(ctrl.cfg.model_id, "claude-sonnet-5-6");
    assert_eq!(ctrl.cfg.catalog_entry.provider_id, "anthropic");
    assert!(ctrl.provider_ready);
    assert_eq!(
        sink.pricing(),
        catalog
            .lookup(Some("anthropic"), "claude-sonnet-5-6")
            .and_then(|e| e.pricing)
    );
    let persisted = store.load_entries(&sid).await?;
    let model_changed_count = persisted
        .iter()
        .filter(|e| matches!(e.payload, EntryPayload::ModelChanged { .. }))
        .count();
    assert_eq!(
        model_changed_count, 1,
        "rewinding a legacy session must NOT append a spurious ModelChanged entry"
    );
    assert!(
        matches!(
            persisted.last().map(|e| &e.payload),
            Some(EntryPayload::BranchSwitched { target_entry_id }) if *target_entry_id == e2.id
        ),
        "last persisted entry must be BranchSwitched to e2, got: {:?}",
        persisted.last()
    );

    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn switch_session_resets_previous_non_plan_mode_and_does_not_leak_outgoing_mode_or_thinking()
-> TestResult {
    use medal_core::{ReasoningEffort, SessionStore, ThinkingConfig};
    use medal_protocol::{EntryPayload, SessionEntry, SessionId};
    use medal_store::JsonlSessionStore;

    let root = tempdir()?;
    let session_dir = root.path().join("sessions");
    let store = JsonlSessionStore::new(&session_dir);

    // Target 1: session saved in Plan mode
    let sid_plan = SessionId::new();
    store
        .append(
            &sid_plan,
            &SessionEntry::new(
                None,
                1_000,
                EntryPayload::SessionCreated {
                    model: "claude-sonnet-5-6".to_owned(),
                    provider: Some("anthropic".to_owned()),
                    system_prompt: "sys".to_owned(),
                    workspace_root: Some(root.path().display().to_string()),
                    thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::Low)),
                    policy_mode: Some(PolicyMode::Plan),
                },
            ),
        )
        .await?;

    // Target 2: legacy session with policy_mode: None and thinking: None
    let sid_legacy = SessionId::new();
    store
        .append(
            &sid_legacy,
            &SessionEntry::new(
                None,
                2_000,
                EntryPayload::SessionCreated {
                    model: "claude-sonnet-5-6".to_owned(),
                    provider: None,
                    system_prompt: "sys".to_owned(),
                    workspace_root: Some(root.path().display().to_string()),
                    thinking: None,
                    policy_mode: None,
                },
            ),
        )
        .await?;

    // Start controller in Standard baseline, then escalate active session to DangerouslyBypassAll + XHigh
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    let mut sink = TerminalRenderer::new(Vec::new(), Theme::new(false), None);
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);
    let baseline_thinking = ctrl.cfg.thinking.clone();

    ctrl.set_policy_mode_live(PolicyMode::Yolo, &mut sink)
        .await?;
    ctrl.set_thinking_live(ThinkingConfig::adaptive(ReasoningEffort::XHigh), &mut sink)
        .await?;
    assert_eq!(ctrl.policy_mode, PolicyMode::Yolo);
    assert_eq!(ctrl.previous_non_plan_mode, Some(PolicyMode::Yolo));

    // 1. Switch from DangerouslyBypassAll -> Plan session: previous_non_plan_mode MUST reset to None,
    //    so `/plan off` restores Standard (NOT DangerouslyBypassAll!).
    ctrl.switch_session(sid_plan, None, &mut sink).await?;
    assert_eq!(ctrl.policy_mode, PolicyMode::Plan);
    assert_eq!(ctrl.previous_non_plan_mode, None);
    ctrl.execute_slash("plan", "off", &mut sink).await?;
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);

    // Escalate again, then switch to legacy session (policy_mode: None, thinking: None)
    ctrl.set_policy_mode_live(PolicyMode::Yolo, &mut sink)
        .await?;
    ctrl.set_thinking_live(ThinkingConfig::adaptive(ReasoningEffort::XHigh), &mut sink)
        .await?;
    ctrl.switch_session(sid_legacy, None, &mut sink).await?;
    assert_eq!(
        ctrl.policy_mode,
        PolicyMode::Standard,
        "legacy session must fall back to baseline policy_mode, not outgoing DangerouslyBypassAll"
    );
    assert_eq!(
        ctrl.cfg.thinking, baseline_thinking,
        "legacy session must fall back to baseline thinking, not outgoing XHigh"
    );

    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn reload_propagates_guardrails_and_strict_read_before_edit_live() -> TestResult {
    let root = tempdir()?;
    let global_toml = root.path().join("config.toml");
    fs::write(
        &global_toml,
        "strict_read_before_edit = true\nmax_provider_retries = 3\ndoom_loop_warn_threshold = 2\ndoom_loop_break_threshold = 4\nsynthesize_on_max_steps = true\n",
    )?;
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    assert!(ctrl.cfg.strict_read_before_edit);
    assert!(ctrl.wired.file_tracker().require_read_before_edit());
    assert_eq!(ctrl.cfg.max_provider_retries, 3);
    assert_eq!(ctrl.cfg.doom_loop_warn_threshold, 2);
    assert_eq!(ctrl.cfg.doom_loop_break_threshold, 4);

    // Update config.toml on disk and run /reload (reload_from_disk)
    fs::write(
        &global_toml,
        "strict_read_before_edit = false\nmax_provider_retries = 7\ndoom_loop_warn_threshold = 4\ndoom_loop_break_threshold = 9\nmax_token_continuations = 5\nmax_todo_closure_nudges = 4\nmax_consecutive_error_steps = 12\nsynthesize_on_max_steps = false\n",
    )?;
    ctrl.reload_from_disk(None).await?;

    assert!(!ctrl.cfg.strict_read_before_edit);
    assert!(
        !ctrl.wired.file_tracker().require_read_before_edit(),
        "live FileReadTracker must reflect reloaded strict_read_before_edit"
    );
    assert_eq!(ctrl.cfg.max_provider_retries, 7);
    assert_eq!(ctrl.cfg.doom_loop_warn_threshold, 4);
    assert_eq!(ctrl.cfg.doom_loop_break_threshold, 9);
    assert_eq!(ctrl.cfg.max_token_continuations, 5);
    assert_eq!(ctrl.cfg.max_todo_closure_nudges, 4);
    assert_eq!(ctrl.cfg.max_consecutive_error_steps, 12);
    assert!(!ctrl.cfg.synthesize_on_max_steps);

    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn rejected_reload_keeps_editor_rules_and_published_configuration() -> TestResult {
    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox", "--ephemeral"]).await?;
    let tracker = ctrl.wired.file_tracker();
    let initial = tracker.require_read_before_edit();
    let mut next = ctrl.cfg.clone();
    next.strict_read_before_edit = !initial;
    ctrl.reconfigure_live(next).await?;
    assert_eq!(tracker.require_read_before_edit(), !initial);
    let mut rejected = ctrl.cfg.clone();
    rejected.strict_read_before_edit = initial;
    ctrl.wired.handle.shutdown().await?;
    assert!(ctrl.reconfigure_live(rejected).await.is_err());
    assert_eq!(tracker.require_read_before_edit(), !initial);
    assert_eq!(ctrl.cfg.strict_read_before_edit, !initial);
    Ok(())
}

#[tokio::test]
async fn live_controls_do_not_consume_earlier_events() -> TestResult {
    use medal_protocol::{AgentEvent, ReasoningEffort, ThinkingConfig};
    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox", "--ephemeral"]).await?;
    let mut buf = Vec::new();
    let mut sink = TerminalRenderer::new(&mut buf, Theme::new(false), None);
    ctrl.wired.handle.set_policy_mode(PolicyMode::Plan).await?;
    ctrl.wired
        .handle
        .set_thinking(ThinkingConfig::disabled())
        .await?;
    ctrl.set_policy_mode_live(PolicyMode::Standard, &mut sink)
        .await?;
    let desired = ThinkingConfig::adaptive(ReasoningEffort::High);
    ctrl.set_thinking_live(desired.clone(), &mut sink).await?;
    let snap = ctrl.wired.handle.snapshot().await?;
    assert_eq!(snap.thinking, desired);
    assert_eq!(ctrl.cfg.thinking, desired);
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);
    assert_eq!(ctrl.cfg.policy_mode, snap.policy_mode);
    assert!(matches!(
        ctrl.wired.events.try_recv()?,
        AgentEvent::PolicyModeChanged {
            current: PolicyMode::Plan,
            ..
        }
    ));
    assert!(
        matches!(ctrl.wired.events.try_recv()?, AgentEvent::ThinkingChanged { thinking } if !thinking.is_enabled())
    );
    assert!(ctrl.wired.events.is_empty());
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn reconfigure_preserves_canonical_wire_model_id_for_provider_qualified_model() -> TestResult
{
    let root = tempdir()?;
    let mut ctrl = controller(
        root.path(),
        &[
            "--no-sandbox",
            "--ephemeral",
            "--model",
            "openai/gpt-6.3-astra",
        ],
    )
    .await?;
    let canonical = ctrl.cfg.catalog_entry.model_id.clone();
    assert_eq!(canonical, "gpt-6.3-astra");
    assert_eq!(ctrl.cfg.model_id, "openai/gpt-6.3-astra");

    let mut next = ctrl.cfg.clone();
    next.max_tokens = 2048;
    ctrl.reconfigure_live(next).await?;

    let snap = ctrl.wired.handle.snapshot().await?;
    assert_eq!(snap.model, "gpt-6.3-astra");
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn rejected_setting_and_trust_reload_do_not_persist_to_disk() -> TestResult {
    let root = tempdir()?;
    std::fs::write(root.path().join(".medal.toml"), "max_turn_steps = 9\n")?;
    let mut ctrl = controller(root.path(), &["--no-sandbox", "--ephemeral"]).await?;
    let config_path = ctrl.global_config_path.clone();
    let trust_path = ctrl.cfg.medal_home.join("trusted_projects.json");

    // Ephemeral trust reload must not write trusted_projects.json even on success.
    ctrl.reload_from_disk(Some(true)).await?;
    assert!(!trust_path.exists());

    // After actor shutdown, settings and trust reload must fail without writing disk files.
    ctrl.wired.handle.shutdown().await?;
    let mut buf = Vec::new();
    let mut sink = TerminalRenderer::new(&mut buf, Theme::new(false), None);
    assert!(
        ctrl.apply_and_save_setting("max_tokens", "2048", &mut sink)
            .await
            .is_err()
    );
    assert!(!config_path.exists());
    assert!(ctrl.reload_from_disk(Some(true)).await.is_err());
    assert!(!trust_path.exists());
    Ok(())
}

#[tokio::test]
async fn terminal_and_native_switch_the_same_log_without_leaking_events_or_writers() -> TestResult {
    use medal_bootstrap::client::{Client, Launch};
    use medal_core::{SessionStore, StoreError, ThinkingConfig};
    use medal_protocol::{EntryId, EntryPayload, SessionEntry, SessionId};
    use medal_store::JsonlSessionStore;

    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    let mut sink = TerminalRenderer::new(Vec::new(), Theme::new(false), None);
    let store = JsonlSessionStore::new(&ctrl.cfg.session_dir);
    let id = SessionId::new();
    let entry = SessionEntry::new(
        None,
        10,
        EntryPayload::SessionCreated {
            model: ctrl.cfg.model_id.clone(),
            provider: Some(ctrl.cfg.catalog_entry.provider_id.clone()),
            system_prompt: "shared session".to_owned(),
            workspace_root: Some(root.path().display().to_string()),
            thinking: Some(ThinkingConfig::disabled()),
            policy_mode: Some(PolicyMode::Plan),
        },
    );
    store.append(&id, &entry).await?;
    let start = || {
        let mut launch = Launch::new(ctrl.cfg.clone());
        launch.provider = Some(ctrl.wired.provider());
        launch
    };
    let first = start();
    let reload = start();
    let mut native = Client::resume(first, id).await?;
    let expected = native.branch_state().await?;
    assert_eq!(expected.policy_mode, PolicyMode::Plan);
    let previous = ctrl.wired.handle.clone();
    assert!(ctrl.switch_session(id, None, &mut sink).await.is_err());
    assert_eq!(ctrl.session_generation, 0);
    assert_eq!(ctrl.wired.session_id, previous.session_id());
    previous.branch_state().await?;
    native.switch_session(reload, Some(id)).await?;
    assert_eq!(native.generation(), 1);
    assert_eq!(native.branch_state().await?, expected);
    native.shutdown().await;

    ctrl.switch_session(id, None, &mut sink).await?;
    assert_eq!(ctrl.session_generation, 1);
    assert!(previous.branch_state().await.is_err());
    assert_eq!(ctrl.wired.handle.branch_state().await?, expected);
    let old = ctrl.wired.handle.clone();
    assert!(
        ctrl.switch_session(id, Some(EntryId::new()), &mut sink)
            .await
            .is_err()
    );
    assert_eq!(ctrl.session_generation, 1);
    assert_eq!(old.branch_state().await?, expected);
    old.rename_session("before reload").await?;
    assert_eq!(old.status().await?.title.as_deref(), Some("before reload"));
    ctrl.switch_session(id, None, &mut sink).await?;
    assert_eq!(ctrl.session_generation, 2);
    assert!(old.status().await.is_err());
    assert_eq!(
        ctrl.wired.handle.status().await?.title.as_deref(),
        Some("before reload")
    );
    assert!(matches!(
        ctrl.wired.events.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
    assert!(matches!(
        store.acquire_write_lock(&id).await,
        Err(StoreError::SessionBusy { .. })
    ));
    ctrl.new_session(None, &mut sink).await?;
    assert_eq!(ctrl.session_generation, 3);
    assert_ne!(ctrl.wired.session_id, id);
    drop(store.acquire_write_lock(&id).await?);
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn cancelling_a_queued_reload_does_not_publish_skills_or_runtime_changes() -> TestResult {
    use std::time::Duration;
    use tokio::time::timeout;

    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox", "--ephemeral"]).await?;
    let path = root.path().join(".medal/skills/queued-candidate");
    fs::create_dir_all(&path)?;
    fs::write(
        path.join("SKILL.md"),
        "---\ndescription: queued test\n---\nNew skill.",
    )?;
    let old_skills = ctrl.wired.skill_store();
    let old = ctrl.wired.handle.branch_state().await?;
    let mut next = ctrl.cfg.clone();
    next.policy_mode = PolicyMode::Plan;
    next.load_skills = true;
    medal_bootstrap::prompt::refresh_context(&mut next);
    assert!(next.system_prompt.contains("queued-candidate"));

    // Hold the actor in an exclusive workspace operation until the caller abandons the update.
    let handle = ctrl.wired.handle.clone();
    let (entered, started) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let task = tokio::spawn(async move {
        handle
            .update_workspace::<(), medal_core::CoreError>(
                None,
                move |_, _| {
                    let _ = entered.send(());
                    let _ = wait.recv_timeout(Duration::from_secs(10));
                    Ok(())
                },
                || {},
            )
            .await
    });
    timeout(Duration::from_secs(5), started).await??;
    assert!(
        timeout(
            Duration::from_millis(50),
            ctrl.reconfigure_live(next.clone())
        )
        .await
        .is_err()
    );
    assert!(old_skills.find("queued-candidate").is_none());
    assert!(!ctrl.cfg.system_prompt.contains("queued-candidate"));
    release.send(())?;
    task.await??;
    assert_eq!(ctrl.wired.handle.branch_state().await?, old);
    assert!(ctrl.wired.skill_store().find("queued-candidate").is_none());

    ctrl.reconfigure_live(next).await?;
    assert_eq!(ctrl.wired.handle.policy_mode().await?, PolicyMode::Plan);
    assert!(ctrl.cfg.system_prompt.contains("queued-candidate"));
    assert!(ctrl.wired.skill_store().find("queued-candidate").is_some());
    assert!(ctrl.wired.has_load_skill_tool());
    assert!(old_skills.find("queued-candidate").is_none());
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn rejected_memory_refresh_keeps_live_configuration_and_retries_on_new() -> TestResult {
    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox", "--ephemeral"]).await?;
    let path = root.path().join(".medal/skills/retry-later");
    fs::create_dir_all(&path)?;
    fs::write(
        path.join("SKILL.md"),
        "---\ndescription: retry later\n---\nLater.",
    )?;
    let prompt = ctrl.cfg.system_prompt.clone();
    ctrl.wired.handle.shutdown().await?;
    let (_, applied) = ctrl.reload_memory().await;
    assert!(!applied);
    assert_eq!(ctrl.cfg.system_prompt, prompt);
    assert!(ctrl.wired.skill_store().find("retry-later").is_none());

    let mut sink = TerminalRenderer::new(Vec::new(), Theme::new(false), None);
    ctrl.new_session(None, &mut sink).await?;
    assert!(ctrl.cfg.system_prompt.contains("retry-later"));
    assert!(ctrl.wired.skill_store().find("retry-later").is_some());
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn trusting_yolo_project_config_clamps_mode_and_preserves_warning() -> TestResult {
    let root = tempdir()?;
    fs::write(
        root.path().join(".medal.toml"),
        "policy_mode = \"yolo\"\nbogus_unknown_key = 1\n",
    )?;
    let mut ctrl = controller(root.path(), &["--no-sandbox", "--ephemeral"]).await?;
    assert!(!ctrl.yolo_confirmed);
    ctrl.reload_from_disk(Some(true)).await?;
    assert_eq!(ctrl.policy_mode, PolicyMode::Standard);
    assert!(
        ctrl.cfg
            .config_warnings
            .iter()
            .any(|w| w.contains("bogus_unknown_key")),
        "expected unknown-key warning, got: {:?}",
        ctrl.cfg.config_warnings
    );
    assert!(
        ctrl.cfg
            .config_warnings
            .iter()
            .any(|w| w.contains("yolo") && w.contains("clamped")),
        "expected yolo clamp warning to be preserved, got: {:?}",
        ctrl.cfg.config_warnings
    );
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn failed_settings_write_preserves_controller_runtime_and_disk() -> TestResult {
    let root = tempdir()?;
    let path = root.path().join("config.toml");
    let original = "# retain this\nmax_tokens = 1024\n";
    fs::write(&path, original)?;
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    let mut sink = TerminalRenderer::new(Vec::new(), Theme::new(false), None);
    let before = ctrl.wired.handle.snapshot().await?;
    // An unopenable lock deterministically fails after preparation, even as root.
    let lock = root.path().join(".medal-config.lock");
    fs::create_dir(&lock)?;
    for (key, value) in [
        ("max_tokens", "512"),
        ("policy_mode", "plan"),
        ("effort", "high"),
    ] {
        assert!(
            ctrl.apply_and_save_setting(key, value, &mut sink)
                .await
                .is_err()
        );
        let after = ctrl.wired.handle.snapshot().await?;
        assert_eq!(after.head_entry_id, before.head_entry_id);
        assert_eq!(after.policy_mode, before.policy_mode);
        assert_eq!(after.thinking, before.thinking);
        assert_eq!(ctrl.cfg.thinking, before.thinking);
        assert_eq!(ctrl.policy_mode, before.policy_mode);
        assert_eq!(ctrl.cfg.max_tokens, 1024);
        assert_eq!(fs::read_to_string(&path)?, original);
    }
    fs::remove_dir(&lock)?;
    ctrl.apply_and_save_setting("max_tokens", "512", &mut sink)
        .await?;
    assert_eq!(ctrl.cfg.max_tokens, 512);
    assert_eq!(
        load_toml_file(&path)?.and_then(|cfg| cfg.max_tokens),
        Some(512)
    );
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn logout_evicts_a_live_key_already_removed_by_another_client() -> TestResult {
    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    ctrl.save_provider_auth(
        "openai".into(),
        Some("offline-key".into()),
        Some("https://offline.invalid/v1".into()),
        None,
        Some("gpt-6.3-astra".into()),
        false,
    )
    .await?;
    assert!(ctrl.provider_ready);
    assert_eq!(ctrl.cfg.api_key.as_deref(), Some("offline-key"));
    fs::remove_file(&ctrl.auth_path)?;
    assert!(ctrl.remove_provider_auth("openai").await?);
    assert!(ctrl.auth_store.get("openai").is_none());
    assert_ne!(ctrl.cfg.api_key.as_deref(), Some("offline-key"));
    assert!(!ctrl.auth_path.exists());
    assert!(!ctrl.remove_provider_auth("openai").await?);
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn logout_preserves_a_different_default_selected_by_another_client() -> TestResult {
    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    ctrl.save_provider_auth(
        "openai".into(),
        Some("offline-key".into()),
        Some("https://offline.invalid/v1".into()),
        None,
        Some("gpt-6.3-astra".into()),
        false,
    )
    .await?;
    let path = root.path().join("config.toml");
    let other = "provider = \"anthropic\"\nmodel = \"claude-sonnet-5-6\"\n";
    fs::write(&path, other)?;
    assert!(ctrl.remove_provider_auth("openai").await?);
    assert_eq!(fs::read_to_string(&path)?, other);
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn staged_setting_detects_a_config_edit_after_validation() -> TestResult {
    use medal_bootstrap::settings::ConfigStore;
    use medal_core::LiveSetting;

    let root = tempdir()?;
    let path = root.path().join("config.toml");
    fs::write(&path, "policy_mode = \"standard\"\n")?;
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    let before = ctrl.wired.handle.snapshot().await?;
    let store = ConfigStore {
        global_config_path: &path,
        global_cfg: &mut ctrl.global_cfg,
        project_cfg: &mut ctrl.project_cfg,
        startup_issues: &[],
    };
    let (mut cfg, edit) = store.writable_edit(&ctrl.cfg)?;
    let newer = "policy_mode = \"auto-edit\"\n";
    fs::write(&path, newer)?;
    cfg.policy_mode = Some("plan".into());
    let (_, write) = edit.field("policy_mode", None, &cfg)?;
    let err = ctrl
        .wired
        .handle
        .apply_setting_with_write(LiveSetting::PolicyMode(PolicyMode::Plan), Some(write))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("changed during update"));
    let after = ctrl.wired.handle.snapshot().await?;
    assert_eq!(before.policy_mode, after.policy_mode);
    assert_eq!(before.head_entry_id, after.head_entry_id);
    assert_eq!(fs::read_to_string(path)?, newer);
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn lost_mode_ack_does_not_undo_plan_on_unrelated_save() -> TestResult {
    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    let mut sink = TerminalRenderer::new(Vec::new(), Theme::new(false), None);
    let handle = ctrl.wired.handle.clone();
    let mut request = Box::pin(ctrl.apply_and_save_setting("policy_mode", "plan", &mut sink));
    assert!(futures::poll!(&mut request).is_pending());
    handle.ordered_runtime_state().await?;
    assert!(futures::poll!(&mut request).is_pending());
    // The query is a FIFO barrier. Drop the caller before it consumes the receipt.
    assert_eq!(handle.policy_mode().await?, PolicyMode::Plan);
    drop(request);
    ctrl.apply_and_save_setting("max_tokens", "1024", &mut sink)
        .await?;
    assert_eq!(handle.policy_mode().await?, PolicyMode::Plan);
    assert_eq!(ctrl.policy_mode, PolicyMode::Plan);
    assert_eq!(ctrl.cfg.policy_mode, PolicyMode::Plan);
    let saved = load_toml_file(&root.path().join("config.toml"))?.ok_or("missing config")?;
    assert_eq!(saved.policy_mode.as_deref(), Some("plan"));
    assert_eq!(saved.max_tokens, Some(1024));
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn lost_reconfigure_ack_activates_editor_protection_and_requires_recovery() -> TestResult {
    let root = tempdir()?;
    let path = root.path().join("config.toml");
    fs::write(&path, "strict_read_before_edit = false\n")?;
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    let handle = ctrl.wired.handle.clone();
    let tracker = ctrl.wired.file_tracker();
    fs::write(
        &path,
        "strict_read_before_edit = true\npolicy_mode = \"plan\"\n",
    )?;
    let mut next = ctrl.cfg.clone();
    next.strict_read_before_edit = true;
    next.policy_mode = PolicyMode::Plan;
    let mut request = Box::pin(ctrl.reconfigure_live(next));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            assert!(futures::poll!(&mut request).is_pending());
            if handle.policy_mode().await? == PolicyMode::Plan {
                break;
            }
            tokio::task::yield_now().await;
        }
        TestResult::Ok(())
    })
    .await??;
    drop(request);
    assert!(tracker.require_read_before_edit());
    assert!(ctrl.reconfigure_live(ctrl.cfg.clone()).await.is_err());
    let committed = handle.runtime_state().revision;
    let mut sink = TerminalRenderer::new(Vec::new(), Theme::new(false), None);
    for (name, arg) in [("effort", "off"), ("approver", "human")] {
        let err = ctrl.execute_slash(name, arg, &mut sink).await.unwrap_err();
        assert!(err.to_string().contains("without acknowledgement"));
        assert_eq!(handle.runtime_state().revision, committed);
    }
    assert!(tracker.require_read_before_edit());
    ctrl.reload_from_disk(None).await?;
    assert!(ctrl.cfg.strict_read_before_edit);
    assert_eq!(ctrl.cfg.policy_mode, PolicyMode::Plan);
    ctrl.reconfigure_live(ctrl.cfg.clone()).await?;
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn stale_candidate_cannot_replace_an_acknowledged_update_or_run_its_write() -> TestResult {
    use medal_bootstrap::wiring::{ProviderUpdate, RuntimeChange, SessionWiringOptions};

    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    let old = ctrl.wired.checked_runtime()?;
    let (started, mut called) = tokio::sync::oneshot::channel();
    let write = medal_core::RuntimeWrite::new(move || {
        started.send(()).unwrap();
        Ok(|| Ok(()))
    });
    let stale = RuntimeChange::new(
        ctrl.cfg.clone(),
        medal_app::ChangeKind::Reload,
        ProviderUpdate::Keep,
    )
    .at_revision(old.revision)
    .with_write(write);
    let mut next = ctrl.cfg.clone();
    next.strict_read_before_edit = !next.strict_read_before_edit;
    ctrl.reconfigure_live(next).await?;
    let committed = ctrl.wired.checked_runtime()?;
    let err = stale
        .apply(
            &mut ctrl.wired,
            &mut ctrl.cfg,
            &SessionWiringOptions::default(),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("stale runtime revision"));
    assert_eq!(ctrl.wired.checked_runtime()?.revision, committed.revision);
    assert_eq!(
        ctrl.wired.file_tracker().require_read_before_edit(),
        ctrl.cfg.strict_read_before_edit
    );
    assert_eq!(
        called.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    );
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn selecting_a_model_preserves_an_independent_live_mode_change() -> TestResult {
    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox", "--ephemeral"]).await?;
    let mut sink = TerminalRenderer::new(Vec::new(), Theme::new(false), None);
    ctrl.wired
        .handle
        .apply_setting(medal_core::LiveSetting::PolicyMode(PolicyMode::Plan))
        .await?;
    ctrl.switch_model_interactive("gpt-6.3-astra", &mut sink)
        .await?;
    assert_eq!(ctrl.wired.handle.policy_mode().await?, PolicyMode::Plan);
    assert_eq!(ctrl.cfg.policy_mode, PolicyMode::Plan);
    assert_eq!(ctrl.policy_mode, PolicyMode::Plan);
    ctrl.wired.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn slash_approver_acknowledges_session_only_change_before_next_edit() -> TestResult {
    let root = tempdir()?;
    let mut ctrl = controller(root.path(), &["--no-sandbox"]).await?;
    let mut sink = TerminalRenderer::new(Vec::new(), Theme::new(false), None);
    let before = ctrl.wired.checked_runtime()?.revision;
    ctrl.execute_slash("approver", "human", &mut sink).await?;
    let after = ctrl.wired.checked_runtime()?;
    assert_ne!(after.adapters, before);
    ctrl.execute_slash("effort", "off", &mut sink).await?;
    assert_eq!(ctrl.cfg.thinking, medal_core::ThinkingConfig::disabled());
    assert_eq!(ctrl.wired.checked_runtime()?.adapters, after.adapters);
    assert!(!root.path().join("config.toml").exists());
    ctrl.set_policy_mode_live(PolicyMode::Plan, &mut sink)
        .await?;
    assert_eq!(ctrl.wired.handle.policy_mode().await?, PolicyMode::Plan);
    ctrl.wired.shutdown().await;
    Ok(())
}
