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
    assert!(ctrl.cfg.policy_rules.is_empty());
    assert!(ctrl.cfg.config_warnings.is_empty());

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
    assert!(ctrl.cfg.config_warnings.is_empty());

    Ok(())
}
