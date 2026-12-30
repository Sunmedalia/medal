//! 无密钥启动交互运行时、~/.medal/auth.json 热重载、/settings 持久化、/doctor 修复与纯净环境烟雾测试。

use std::error::Error;
use std::process::Command;

use clap::Parser;
use medal_cli::auth::{
    AuthPermStatus, AuthStore, StoredCredential, check_auth_permissions, load_auth_store_lenient,
    save_auth_store,
};
use medal_cli::cli::Cli;
use medal_cli::config::{
    ApiKeySource, FileConfig, load_toml_file_lenient, resolve_config_with_auth, save_toml_file,
};
use medal_cli::controller::SessionController;
use medal_cli::doctor::{
    RepairActionKind, StartupIssue, collect_diagnostics, execute_local_repair,
    format_diagnostics_report,
};
use medal_cli::render::{TerminalRenderer, Theme};
use medal_cli::wiring::{build_provider, build_provider_for_interactive, spawn_wired_session};
use medal_core::{CacheTtl, ModelRequest, ProviderError, ReasoningEffort, ThinkingConfig};
use medal_provider::ModelCatalog;
use tempfile::tempdir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

#[tokio::test]
async fn keyless_interactive_provider_allows_startup_while_strict_provider_fails() -> TestResult {
    let dir = tempdir()?;
    let cli = Cli::parse_from([
        "medal",
        "--no-sandbox",
        "-C",
        dir.path().to_str().ok_or("non-utf8 tempdir")?,
    ]);
    let cfg = resolve_config_with_auth(
        &cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        &AuthStore::default(),
        |_| None,
    )?;
    assert_eq!(cfg.api_key, None);
    assert_eq!(cfg.api_key_source, ApiKeySource::Missing);

    // 严格模式（headless / REPL 回退）仍然立即报错拦截。
    assert!(build_provider(&cfg).is_err());

    // TUI 交互模式降级为 UnconfiguredProvider 且可携带清晰 /login 指引。
    let (provider, ready) = build_provider_for_interactive(&cfg)?;
    assert!(!ready);

    let req = ModelRequest {
        model: cfg.model_id.clone(),
        system_prompt: cfg.system_prompt.clone(),
        messages: Vec::new(),
        tools: Vec::new(),
        max_tokens: cfg.max_tokens,
        temperature: None,
        thinking: ThinkingConfig::adaptive(ReasoningEffort::Medium),
        enable_prompt_cache: true,
        cache_ttl: CacheTtl::Standard,
        cache_key: None,
    };
    let stream_res = provider.stream(req).await;
    let Err(ProviderError::Authentication { message }) = stream_res else {
        return Err("expected Authentication error from UnconfiguredProvider".into());
    };
    assert!(message.contains("/login"), "unexpected message: {message}");
    Ok(())
}

#[tokio::test]
async fn controller_live_auth_save_remove_and_settings_persist_without_restart() -> TestResult {
    let root = tempdir()?;
    let ws = root.path().join("workspace");
    let home = root.path().join("home");
    let sess_dir = home.join("sessions");
    std::fs::create_dir_all(&ws)?;
    std::fs::create_dir_all(&home)?;

    let cli = Cli::parse_from([
        "medal",
        "--no-sandbox",
        "-C",
        ws.to_str().ok_or("non-utf8 workspace")?,
        "--session-dir",
        sess_dir.to_str().ok_or("non-utf8 session dir")?,
    ]);
    let mut cfg = resolve_config_with_auth(
        &cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        &AuthStore::default(),
        |_| None,
    )?;
    cfg.medal_home = home.clone();
    cfg.cache_path = home.join("cache").join("models.dev.json");

    let (provider, ready) = build_provider_for_interactive(&cfg)?;
    assert!(!ready);
    let wired = spawn_wired_session(&cfg, provider, None, None).await?;
    let original_sid = wired.session_id;

    let mut ctrl = SessionController::with_auth_and_issues(
        wired,
        cfg,
        None,
        None,
        ModelCatalog::builtin(),
        AuthStore::default(),
        ready,
        Vec::new(),
    );
    ctrl.auth_path = home.join("auth.json");
    ctrl.global_config_path = home.join("config.toml");

    assert!(!ctrl.provider_ready);

    // 1. /login 保存密钥：不重启会话，热重载为 provider_ready = true 且权限 0600。
    let save_msg = ctrl
        .save_provider_auth(
            "anthropic".to_owned(),
            Some("sk-ant-live-key-9999".to_owned()),
            None,
            None,
            None,
            false,
        )
        .await?;
    assert!(save_msg.contains("anthropic"));
    assert!(ctrl.provider_ready);
    assert_eq!(ctrl.wired.session_id, original_sid);
    assert_eq!(
        check_auth_permissions(&ctrl.auth_path),
        AuthPermStatus::Secure
    );

    let (loaded_auth, load_err) = load_auth_store_lenient(&ctrl.auth_path);
    assert!(load_err.is_none());
    let cred = loaded_auth
        .get("anthropic")
        .ok_or("missing saved anthropic credential")?;
    assert_eq!(cred.key(), "sk-ant-live-key-9999");

    // 2. /settings 修改推理强度与最大步数，持久化到 config.toml。
    let mut buf = Vec::new();
    let mut sink = TerminalRenderer::new(&mut buf, Theme::new(false), None);
    let effort_msg = ctrl
        .apply_and_save_setting("effort", "high", &mut sink)
        .await?;
    assert!(effort_msg.contains("high"));
    let steps_msg = ctrl
        .apply_and_save_setting("max_turn_steps", "48", &mut sink)
        .await?;
    assert!(steps_msg.contains("48"));
    assert_eq!(ctrl.cfg.max_turn_steps, Some(48));

    let (saved_cfg, cfg_err) = load_toml_file_lenient(&ctrl.global_config_path);
    assert!(cfg_err.is_none());
    let parsed_glob = saved_cfg.ok_or("missing saved config.toml")?;
    assert_eq!(parsed_glob.effort.as_deref(), Some("high"));
    assert_eq!(parsed_glob.max_turn_steps, Some(48));

    // 3. --sandbox read-only 锁定时拒绝修改策略与沙箱开关。
    ctrl.cfg.read_only = true;
    assert!(
        ctrl.apply_and_save_setting("policy_mode", "auto-edit", &mut sink)
            .await
            .is_err()
    );
    assert!(
        ctrl.apply_and_save_setting("sandbox", "false", &mut sink)
            .await
            .is_err()
    );

    // 4. 移除已保存凭据后平滑回退未配置状态。
    let removed = ctrl.remove_provider_auth("anthropic").await?;
    assert!(removed);
    assert!(!ctrl.provider_ready);
    assert_eq!(ctrl.wired.session_id, original_sid);

    let _ = ctrl.wired.handle.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn controller_persists_tui_preferences_and_statusbar_without_restart() -> TestResult {
    let root = tempdir()?;
    let ws = root.path().join("workspace");
    let home = root.path().join("home");
    let sess_dir = home.join("sessions");
    std::fs::create_dir_all(&ws)?;
    std::fs::create_dir_all(&home)?;

    let cli = Cli::parse_from([
        "medal",
        "--no-sandbox",
        "-C",
        ws.to_str().ok_or("non-utf8 workspace")?,
        "--session-dir",
        sess_dir.to_str().ok_or("non-utf8 session dir")?,
    ]);
    let mut cfg = resolve_config_with_auth(
        &cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        &AuthStore::default(),
        |_| None,
    )?;
    cfg.medal_home = home.clone();
    cfg.cache_path = home.join("cache").join("models.dev.json");

    let (provider, ready) = build_provider_for_interactive(&cfg)?;
    let wired = spawn_wired_session(&cfg, provider, None, None).await?;
    let mut ctrl = SessionController::with_auth_and_issues(
        wired,
        cfg,
        None,
        None,
        ModelCatalog::builtin(),
        AuthStore::default(),
        ready,
        Vec::new(),
    );
    ctrl.auth_path = home.join("auth.json");
    ctrl.global_config_path = home.join("config.toml");

    let mut buf = Vec::new();
    let mut sink = TerminalRenderer::new(&mut buf, Theme::new(false), None);
    assert!(
        ctrl.apply_and_save_setting("fullscreen", "true", &mut sink)
            .await?
            .contains("fullscreen")
    );
    assert!(
        ctrl.apply_and_save_setting("mouse_scroll", "false", &mut sink)
            .await?
            .contains("mouse_scroll")
    );
    assert!(
        ctrl.apply_and_save_setting("markdown_line_numbers", "false", &mut sink)
            .await?
            .contains("markdown_line_numbers")
    );
    assert!(ctrl.cfg.tui.fullscreen);
    assert!(!ctrl.cfg.tui.mouse_scroll);
    assert!(!ctrl.cfg.tui.markdown_line_numbers);

    let mut sb_cfg = medal_tui::StatusBarConfig::from_preset(medal_tui::StatusBarPreset::Rich);
    sb_cfg.context_style = medal_tui::ContextChartStyle::Ring;
    ctrl.save_status_bar_config(sb_cfg.clone())?;
    assert_eq!(ctrl.cfg.tui.status_bar, sb_cfg);

    let (reloaded_tui_cfg, tui_err) = load_toml_file_lenient(&ctrl.global_config_path);
    assert!(tui_err.is_none());
    let tui_file = reloaded_tui_cfg
        .and_then(|c| c.tui)
        .ok_or("missing [tui] section in saved config.toml")?;
    assert_eq!(tui_file.fullscreen, Some(true));
    assert_eq!(tui_file.mouse_scroll, Some(false));
    assert_eq!(tui_file.markdown_line_numbers, Some(false));
    assert_eq!(tui_file.status_bar.as_ref(), Some(&sb_cfg));

    let _ = ctrl.wired.handle.shutdown().await;
    Ok(())
}

#[test]
fn doctor_repairs_broken_files_and_never_auto_trusts_project_config() -> TestResult {
    let root = tempdir()?;
    let home = root.path().join("home");
    let ws = root.path().join("ws");
    let sess_dir = home.join("sessions");
    let cache_dir = home.join("cache");
    std::fs::create_dir_all(&ws)?;
    std::fs::create_dir_all(&sess_dir)?;
    std::fs::create_dir_all(&cache_dir)?;

    let global_cfg_path = home.join("config.toml");
    let auth_path = home.join("auth.json");
    let cache_path = cache_dir.join("models.dev.json");
    std::fs::write(&global_cfg_path, "model = [broken")?;
    std::fs::write(&auth_path, "{broken-auth")?;
    std::fs::write(&cache_path, "{broken-cache")?;
    std::fs::write(ws.join(".medal.toml"), "model = \"gpt-6.3-astra\"\n")?;

    let bad_sid = medal_protocol::SessionId::new();
    std::fs::write(sess_dir.join(format!("{bad_sid}.jsonl")), "{\"bad\":\n")?;

    let cli = Cli::parse_from([
        "medal",
        "--no-sandbox",
        "-C",
        ws.to_str().ok_or("non-utf8 ws")?,
        "--session-dir",
        sess_dir.to_str().ok_or("non-utf8 sess_dir")?,
    ]);
    let mut cfg = resolve_config_with_auth(
        &cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        &AuthStore::default(),
        |_| None,
    )?;
    cfg.medal_home = home.clone();
    cfg.cache_path = cache_path.clone();

    let issues = vec![
        StartupIssue::InvalidGlobalConfig {
            path: global_cfg_path.clone(),
            error: "syntax error".to_owned(),
        },
        StartupIssue::InvalidAuthFile {
            path: auth_path.clone(),
            error: "syntax error".to_owned(),
        },
        StartupIssue::CorruptedCatalogCache {
            path: cache_path.clone(),
            error: "syntax error".to_owned(),
        },
    ];
    let checks = collect_diagnostics(&cfg, &auth_path, &global_cfg_path, 0, &issues);
    let trust_chk = checks
        .iter()
        .find(|c| c.id == "project_config")
        .ok_or("missing project_config check")?;
    assert_eq!(trust_chk.repair, Some(RepairActionKind::TrustProjectConfig));
    assert!(!trust_chk.safe_auto_fix);

    let creds_chk = checks
        .iter()
        .find(|c| c.id == "credentials")
        .ok_or("missing credentials check")?;
    assert!(!creds_chk.safe_auto_fix);

    for check in &checks {
        if check.safe_auto_fix
            && let Some(action) = &check.repair
        {
            execute_local_repair(action, &cfg, &global_cfg_path, &auth_path)?;
        }
    }

    assert!(load_toml_file_lenient(&global_cfg_path).1.is_none());
    assert!(load_auth_store_lenient(&auth_path).1.is_none());
    assert_eq!(check_auth_permissions(&auth_path), AuthPermStatus::Secure);
    assert!(!cache_path.exists());
    assert!(
        sess_dir
            .join("corrupted")
            .join(format!("{bad_sid}.jsonl"))
            .exists()
    );
    let has_cfg_backup = std::fs::read_dir(&home)?
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains("config.toml.bak."));
    let has_auth_backup = std::fs::read_dir(&home)?
        .filter_map(Result::ok)
        .any(|e| e.file_name().to_string_lossy().contains("auth.json.bak."));
    assert!(has_cfg_backup);
    assert!(has_auth_backup);
    assert!(!cfg.trust_project_config);

    let report = format_diagnostics_report(&checks);
    assert!(report.contains("medal doctor diagnostics:"));
    Ok(())
}

#[test]
fn binary_clean_env_allows_doctor_config_and_rejects_keyless_headless_run() -> TestResult {
    let bin = env!("CARGO_BIN_EXE_medal");
    let root = tempdir()?;
    let home = root.path().join("home");
    let ws = root.path().join("ws");
    let medal_dir = home.join(".medal");
    std::fs::create_dir_all(&medal_dir)?;
    std::fs::create_dir_all(&ws)?;

    // 1. 即使 ~/.medal/config.toml 损坏，medal doctor 仍可正常执行并报告错误。
    std::fs::write(medal_dir.join("config.toml"), "model = [invalid")?;
    let broken_doc = Command::new(bin)
        .env_clear()
        .env("HOME", &home)
        .current_dir(&ws)
        .args(["--no-sandbox", "doctor"])
        .output()?;
    let broken_out = String::from_utf8(broken_doc.stdout)?;
    assert!(
        broken_doc.status.success(),
        "doctor should tolerate invalid global config: {}",
        String::from_utf8_lossy(&broken_doc.stderr)
    );
    assert!(broken_out.contains("medal doctor diagnostics:"));
    assert!(broken_out.contains("[err]"));

    // 2. 写入干净配置后，config show / config path / models list 均成功。
    save_toml_file(&medal_dir.join("config.toml"), &FileConfig::default())?;
    for args in [
        vec!["--no-sandbox", "config", "show"],
        vec!["--no-sandbox", "config", "path"],
        vec!["--no-sandbox", "models", "list"],
    ] {
        let out = Command::new(bin)
            .env_clear()
            .env("HOME", &home)
            .current_dir(&ws)
            .args(&args)
            .output()?;
        assert!(
            out.status.success(),
            "{args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        if args.ends_with(&["path"]) {
            let txt = String::from_utf8(out.stdout)?;
            assert!(txt.contains("auth_file:"), "missing auth_file in:\n{txt}");
        }
    }

    // 3. 无密钥无头执行 medal run 保持快速失败语义。
    let headless = Command::new(bin)
        .env_clear()
        .env("HOME", &home)
        .current_dir(&ws)
        .args(["--no-sandbox", "run", "hello"])
        .output()?;
    assert!(!headless.status.success());

    // 4. 在 ~/.medal/auth.json 保存密钥后，config show 脱敏展示且不泄露原文。
    let mut store = AuthStore::new();
    store.insert(
        "anthropic",
        StoredCredential::ApiKey {
            key: "sk-ant-secret-token-4321".to_owned(),
            base_url: None,
            protocol: None,
        },
    );
    save_auth_store(&medal_dir.join("auth.json"), &store)?;
    let cfg_show = Command::new(bin)
        .env_clear()
        .env("HOME", &home)
        .current_dir(&ws)
        .args(["--no-sandbox", "config", "show"])
        .output()?;
    assert!(cfg_show.status.success());
    let cfg_stdout = String::from_utf8(cfg_show.stdout)?;
    assert!(!cfg_stdout.contains("sk-ant-secret-token-4321"));
    Ok(())
}

fn reload_cold_from_disk(
    ws_str: &str,
    ctrl: &SessionController,
) -> TestResult<medal_cli::config::ResolvedConfig> {
    let (glob, g_err) = load_toml_file_lenient(&ctrl.global_config_path);
    let (auth, a_err) = load_auth_store_lenient(&ctrl.auth_path);
    assert!(g_err.is_none() && a_err.is_none());
    Ok(resolve_config_with_auth(
        &Cli::parse_from(["medal", "-C", ws_str]),
        glob,
        None,
        &ModelCatalog::builtin(),
        false,
        &auth,
        |_| None,
    )?)
}

#[tokio::test]
async fn login_persists_provider_and_model_for_cold_restart_reuse() -> TestResult {
    let root = tempdir()?;
    let ws = root.path().join("workspace");
    let home = root.path().join("home");
    std::fs::create_dir_all(&ws)?;
    std::fs::create_dir_all(&home)?;
    let ws_str = ws.to_str().ok_or("non-utf8 workspace")?;
    let sess_dir = home.join("sessions");
    let sess_str = sess_dir.to_str().ok_or("non-utf8 session dir")?;
    let cli = Cli::parse_from([
        "medal",
        "--no-sandbox",
        "-C",
        ws_str,
        "--session-dir",
        sess_str,
    ]);
    let mut cfg = resolve_config_with_auth(
        &cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        &AuthStore::default(),
        |_| None,
    )?;
    cfg.medal_home = home.clone();
    cfg.cache_path = home.join("cache").join("models.dev.json");
    let (provider, ready) = build_provider_for_interactive(&cfg)?;
    let wired = spawn_wired_session(&cfg, provider, None, None).await?;
    let mut ctrl = SessionController::with_auth_and_issues(
        wired,
        cfg,
        None,
        None,
        ModelCatalog::builtin(),
        AuthStore::default(),
        ready,
        Vec::new(),
    );
    ctrl.auth_path = home.join("auth.json");
    ctrl.global_config_path = home.join("config.toml");

    ctrl.save_provider_auth(
        "deepseek".to_owned(),
        Some("sk-deepseek-reused".to_owned()),
        None,
        None,
        None,
        false,
    )
    .await?;
    assert!(ctrl.provider_ready);
    assert_eq!(ctrl.cfg.model_id, "deepseek-flash");

    let cold_1 = reload_cold_from_disk(ws_str, &ctrl)?;
    assert_eq!(cold_1.catalog_entry.provider_id, "deepseek");
    assert_eq!(cold_1.model_id, "deepseek-flash");
    assert_eq!(cold_1.api_key.as_deref(), Some("sk-deepseek-reused"));

    let mut buf = Vec::new();
    let mut sink = TerminalRenderer::new(&mut buf, Theme::new(false), None);
    ctrl.save_provider_auth(
        "my-gateway".to_owned(),
        Some("sk-gw-reused".to_owned()),
        Some("https://gateway.invalid/v1".to_owned()),
        Some(medal_provider::WireProtocol::OpenAiChat),
        None,
        true,
    )
    .await?;
    assert!(
        ctrl.switch_model_interactive("my-gateway/qwen3-coder", &mut sink)
            .await?
    );

    let cold_2 = reload_cold_from_disk(ws_str, &ctrl)?;
    assert_eq!(cold_2.catalog_entry.provider_id, "my-gateway");
    assert_eq!(cold_2.model_id, "qwen3-coder");
    assert_eq!(
        cold_2.base_url.as_deref(),
        Some("https://gateway.invalid/v1")
    );
    assert_eq!(cold_2.api_key.as_deref(), Some("sk-gw-reused"));

    ctrl.execute_slash("model", "deepseek-flash", &mut sink)
        .await?;
    let selected = reload_cold_from_disk(ws_str, &ctrl)?;
    assert_eq!(selected.catalog_entry.provider_id, "deepseek");
    assert_eq!(selected.model_id, "deepseek-flash");

    ctrl.switch_model("qwen3-coder", &mut sink).await?;
    assert_eq!(ctrl.cfg.model_id, "qwen3-coder");
    assert_eq!(
        reload_cold_from_disk(ws_str, &ctrl)?.model_id,
        "deepseek-flash"
    );

    Box::pin(verify_gateway_isolation_logout_parse_and_ephemeral(
        ws_str, &mut ctrl, &mut sink,
    ))
    .await?;
    let _ = ctrl.wired.handle.shutdown().await;
    Ok(())
}

async fn verify_gateway_isolation_logout_parse_and_ephemeral<S: medal_cli::render::CommandSink>(
    ws_str: &str,
    ctrl: &mut SessionController,
    sink: &mut S,
) -> TestResult {
    // Passing <provider>/<model> to `/model` works and never hijacks builtin bare `deepseek-flash`
    ctrl.execute_slash("model", "my-gateway/qwen3-coder", sink)
        .await?;
    assert_eq!(ctrl.cfg.catalog_entry.provider_id, "my-gateway");
    assert_eq!(ctrl.cfg.model_id, "qwen3-coder");
    ctrl.execute_slash("model", "my-gateway/deepseek-flash", sink)
        .await?;
    assert_eq!(ctrl.cfg.catalog_entry.provider_id, "my-gateway");
    let after_gw_ds = reload_cold_from_disk(ws_str, ctrl)?;
    assert_eq!(after_gw_ds.catalog_entry.provider_id, "my-gateway");
    assert!(
        after_gw_ds
            .catalog_entry
            .base_url
            .as_deref()
            .is_some_and(|u| u.contains("gateway.invalid"))
    );

    // Switching bare builtin `deepseek-flash` still routes to builtin `deepseek`
    ctrl.execute_slash("model", "deepseek-flash", sink).await?;
    assert_eq!(ctrl.cfg.catalog_entry.provider_id, "deepseek");

    // `/logout` clears persisted default when logging out active provider
    assert!(ctrl.remove_provider_auth("deepseek").await?);
    let after_logout = reload_cold_from_disk(ws_str, ctrl)?;
    assert_ne!(after_logout.catalog_entry.provider_id, "deepseek");

    // Invalid `/statusbar` subcommand returns Parse error
    let sb_err = ctrl.execute_slash("statusbar", "bogus", sink).await;
    assert!(matches!(sb_err, Err(medal_cli::error::CliError::Parse(_))));

    // `--fullscreen` conflicts with `--no-tui`
    assert!(Cli::try_parse_from(["medal", "--fullscreen", "--no-tui"]).is_err());

    // `--ephemeral` must not persist default model changes to global config.toml
    save_toml_file(
        &ctrl.global_config_path,
        &FileConfig {
            provider: Some("my-gateway".to_owned()),
            model: Some("qwen3-coder".to_owned()),
            ..FileConfig::default()
        },
    )?;
    ctrl.cfg.ephemeral = true;
    ctrl.execute_slash("model", "my-gateway/deepseek-flash", sink)
        .await?;
    assert_eq!(ctrl.cfg.model_id, "deepseek-flash");
    let (saved_after_eph, _) = load_toml_file_lenient(&ctrl.global_config_path);
    assert_eq!(
        saved_after_eph.and_then(|c| c.model).as_deref(),
        Some("qwen3-coder")
    );

    // Non-TUI `/model` lists only authenticated models and REPL completion matches ready models
    ctrl.save_provider_auth(
        "openai".to_owned(),
        Some("sk-openai-ready".to_owned()),
        None,
        None,
        None,
        false,
    )
    .await?;
    let mut model_buf = Vec::new();
    let mut model_sink = TerminalRenderer::new(&mut model_buf, Theme::new(false), None);
    ctrl.execute_slash("model", "openai/gpt-6.3-astra", &mut model_sink)
        .await?;
    ctrl.execute_slash("model", "", &mut model_sink).await?;
    let model_out = String::from_utf8(model_buf)?;
    assert!(model_out.contains("openai/gpt-6.3-astra"), "{model_out}");
    assert!(model_out.contains("my-gateway/qwen3-coder"), "{model_out}");
    assert!(
        !model_out.contains("deepseek/deepseek-flash"),
        "{model_out}"
    );
    let ready_specs = ctrl.ready_model_specs();
    assert!(ready_specs.iter().any(|s| s == "openai/gpt-6.3-astra"));
    assert!(ready_specs.iter().any(|s| s == "my-gateway/qwen3-coder"));
    assert!(!ready_specs.iter().any(|s| s == "deepseek/deepseek-flash"));
    let comp_models = ctrl
        .completion_state()
        .read()
        .map_err(|_| "poisoned completion lock")?
        .model_ids
        .clone();
    assert!(comp_models.contains(&"gpt-6.3-astra".to_owned()));
    assert!(!comp_models.contains(&"deepseek-flash".to_owned()));
    Ok(())
}
