use clap::Parser;
use medal_core::ProviderCapabilities;
use medal_provider::{CatalogModelEntry, ModelCatalog, WireProtocol};

use super::*;
use crate::auth::{AuthStore, StoredCredential};
use crate::cli::Cli;
use crate::config::{CustomModelConfig, FileConfig, resolve_config_with_auth};
use crate::controller::SessionController;
use crate::models::collect_model_options_from_parts_with_env;

#[test]
fn collect_model_options_only_marks_authenticated_or_configured_models_ready() {
    let cli = Cli::parse_from(["medal", "--no-sandbox", "--trust-project-config"]);
    let mut auth = AuthStore::new();
    auth.insert(
        "openai",
        StoredCredential::ApiKey {
            key: "sk-openai-123".to_owned(),
            base_url: None,
            protocol: None,
        },
    );
    auth.insert(
        "my-gw",
        StoredCredential::ApiKey {
            key: String::new(),
            base_url: Some("http://127.0.0.1:11434/v1".to_owned()),
            protocol: Some(WireProtocol::OpenAiChat),
        },
    );

    let mut glob = FileConfig::default();
    glob.models.insert(
        "qwen3-local".to_owned(),
        CustomModelConfig {
            provider: Some("my-gw".to_owned()),
            ..Default::default()
        },
    );

    let catalog = ModelCatalog::builtin();
    let cfg = resolve_config_with_auth(
        &cli,
        Some(glob.clone()),
        None,
        &catalog,
        false,
        &auth,
        |_| None,
    )
    .unwrap();

    let opts = collect_model_options_from_parts_with_env(
        &cfg,
        &catalog,
        &auth,
        Some(&glob),
        None,
        &|_| None,
    );
    let ready: Vec<(&str, &str)> = opts
        .iter()
        .filter(|m| m.auth_ready)
        .map(|m| (m.provider_id.as_str(), m.model_id.as_str()))
        .collect();
    assert!(ready.contains(&("openai", "gpt-6.3-astra")), "{ready:?}");
    assert!(ready.contains(&("my-gw", "qwen3-local")), "{ready:?}");
    assert!(
        !ready.contains(&("anthropic", "claude-sonnet-5-6")),
        "{ready:?}"
    );
    assert!(
        !ready.contains(&("deepseek", "deepseek-flash")),
        "{ready:?}"
    );

    // 通用 MEDAL_API_KEY 或全局 base_url 不得把无关目录提供商错误标为 auth_ready
    let fallback_cli = Cli::parse_from(["medal", "--no-sandbox"]);
    let fallback_cfg = resolve_config_with_auth(
        &fallback_cli,
        None,
        None,
        &catalog,
        false,
        &AuthStore::new(),
        |k| (k == "MEDAL_API_KEY").then(|| "sk-generic".to_owned()),
    )
    .unwrap();
    let fallback_opts = collect_model_options_from_parts_with_env(
        &fallback_cfg,
        &catalog,
        &AuthStore::new(),
        None,
        None,
        &|k| (k == "MEDAL_API_KEY").then(|| "sk-generic".to_owned()),
    );
    let fallback_ready: Vec<(&str, &str)> = fallback_opts
        .iter()
        .filter(|m| m.auth_ready)
        .map(|m| (m.provider_id.as_str(), m.model_id.as_str()))
        .collect();
    assert!(
        fallback_ready.iter().all(|(p, _)| *p == "anthropic"),
        "{fallback_ready:?}"
    );
}

fn test_catalog_entry(
    provider_id: &str,
    model_id: &str,
    protocol: WireProtocol,
    base_url: &str,
    env_var: &str,
) -> CatalogModelEntry {
    CatalogModelEntry {
        provider_id: provider_id.to_owned(),
        model_id: model_id.to_owned(),
        display_name: model_id.to_owned(),
        protocol,
        base_url: Some(base_url.to_owned()),
        env_vars: vec![env_var.to_owned()],
        capabilities: ProviderCapabilities::default(),
        preserve_reasoning_content: false,
        supports_temperature: true,
        pricing: None,
        max_compaction_trigger_tokens: None,
    }
}

#[test]
fn collect_model_options_scopes_env_custom_models_base_url_and_protocol() {
    let mut catalog = ModelCatalog::builtin();
    catalog.insert(test_catalog_entry(
        "openrouter",
        "gpt-6.3-astra",
        WireProtocol::OpenAiChat,
        "https://openrouter.ai/api/v1",
        "OPENROUTER_API_KEY",
    ));

    let cli = Cli::parse_from(["medal", "--no-sandbox", "--trust-project-config"]);
    let mut glob = FileConfig {
        provider: Some("openai".to_owned()),
        model: Some("gpt-6.3-astra".to_owned()),
        api_key_env: Some("MY_OAI_KEY".to_owned()),
        ..FileConfig::default()
    };
    glob.models.insert(
        "gpt-6.3-astra".to_owned(),
        CustomModelConfig {
            provider: None,
            api_key_env: Some("ASTRA_SPECIAL".to_owned()),
            ..Default::default()
        },
    );
    glob.models.insert(
        "qwen3".to_owned(),
        CustomModelConfig {
            provider: Some("gw-a".to_owned()),
            base_url: Some("http://127.0.0.1:8001/v1".to_owned()),
            ..Default::default()
        },
    );
    glob.models.insert(
        "pub-no-key".to_owned(),
        CustomModelConfig {
            provider: Some("pub-gw".to_owned()),
            base_url: Some("https://public.example/v1".to_owned()),
            ..Default::default()
        },
    );
    glob.models.insert(
        "no-base".to_owned(),
        CustomModelConfig {
            provider: Some("no-base-gw".to_owned()),
            api_key_env: Some("MY_OAI_KEY".to_owned()),
            ..Default::default()
        },
    );
    let mut proj = FileConfig::default();
    proj.models.insert(
        "qwen3".to_owned(),
        CustomModelConfig {
            provider: Some("gw-b".to_owned()),
            base_url: Some("http://127.0.0.1:8002/v1".to_owned()),
            ..Default::default()
        },
    );

    let mut auth = AuthStore::new();
    auth.insert(
        "openrouter",
        StoredCredential::ApiKey {
            key: String::new(),
            base_url: Some("https://gateway.invalid/v1".to_owned()),
            protocol: Some(WireProtocol::OpenAiResponses),
        },
    );

    let lookup = |k: &str| match k {
        "MY_OAI_KEY" => Some("sk-oai".to_owned()),
        "ASTRA_SPECIAL" => Some("sk-special".to_owned()),
        _ => None,
    };
    let cfg = resolve_config_with_auth(
        &cli,
        Some(glob.clone()),
        Some(proj.clone()),
        &catalog,
        false,
        &auth,
        lookup,
    )
    .unwrap();
    let opts = collect_model_options_from_parts_with_env(
        &cfg,
        &catalog,
        &auth,
        Some(&glob),
        Some(&proj),
        &lookup,
    );

    let find = |p: &str, m: &str| opts.iter().find(|o| o.provider_id == p && o.model_id == m);
    let oai = find("openai", "gpt-6.3-astra").unwrap();
    assert!(oai.auth_ready);
    assert_eq!(oai.auth_tag.as_deref(), Some("env:ASTRA_SPECIAL"));

    let or_opt = find("openrouter", "gpt-6.3-astra").unwrap();
    assert!(or_opt.auth_ready);
    assert_eq!(or_opt.protocol, WireProtocol::OpenAiResponses);

    assert!(find("gw-a", "qwen3").unwrap().auth_ready);
    assert!(find("gw-b", "qwen3").unwrap().auth_ready);
    assert!(!find("pub-gw", "pub-no-key").unwrap().auth_ready);
    assert!(!find("no-base-gw", "no-base").unwrap().auth_ready);
    assert!(!find("deepseek", "deepseek-flash").unwrap().auth_ready);
}

#[test]
fn collect_model_options_handles_unscoped_local_cli_base_url_without_provider() {
    let catalog = ModelCatalog::builtin();
    let local_cli = Cli::parse_from([
        "medal",
        "--no-sandbox",
        "--base-url",
        "http://127.0.0.1:11434/v1",
    ]);
    let local_cfg = resolve_config_with_auth(
        &local_cli,
        None,
        None,
        &catalog,
        false,
        &AuthStore::new(),
        |_| None,
    )
    .unwrap();
    let local_opts = collect_model_options_from_parts_with_env(
        &local_cfg,
        &catalog,
        &AuthStore::new(),
        None,
        None,
        &|_| None,
    );
    assert!(
        local_opts
            .iter()
            .find(|o| o.provider_id == "openai" && o.model_id == "gpt-6.3-astra")
            .unwrap()
            .auth_ready
    );
    assert!(
        !local_opts
            .iter()
            .find(|o| o.provider_id == "anthropic" && o.model_id == "claude-sonnet-5-6")
            .unwrap()
            .auth_ready
    );
}

#[tokio::test]
async fn discovery_targets_cover_env_keyless_and_catalog_defaults_with_protocol_guard() {
    let mut catalog = ModelCatalog::builtin();
    catalog.insert(test_catalog_entry(
        "openrouter",
        "qwen3",
        WireProtocol::OpenAiChat,
        "https://openrouter.ai/api/v1",
        "OPENROUTER_API_KEY",
    ));
    let mut auth = AuthStore::new();
    auth.insert(
        "openrouter",
        StoredCredential::ApiKey {
            key: "sk-or-1".to_owned(),
            base_url: None,
            protocol: Some(WireProtocol::OpenAiChat),
        },
    );
    auth.insert(
        "gw",
        StoredCredential::ApiKey {
            key: String::new(),
            base_url: Some("https://gateway.invalid/v1".to_owned()),
            protocol: Some(WireProtocol::OpenAiResponses),
        },
    );
    let cli = Cli::parse_from([
        "medal",
        "--no-sandbox",
        "--ephemeral",
        "--provider",
        "openai",
        "--base-url",
        "http://127.0.0.1:11434/v1",
    ]);
    let cfg = resolve_config_with_auth(&cli, None, None, &catalog, false, &auth, |_| None).unwrap();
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
    let ctrl = SessionController::with_auth_and_issues(
        wired,
        cfg,
        None,
        None,
        catalog,
        auth,
        true,
        Vec::new(),
    );
    let targets = collect_discovery_targets_with_env(&ctrl, &|k| {
        (k == "DEEPSEEK_API_KEY").then(|| "sk-ds".to_owned())
    });
    assert!(
        targets
            .iter()
            .any(|t| t.provider_id == "openai" && t.base_url == "http://127.0.0.1:11434/v1")
    );
    assert!(
        targets
            .iter()
            .any(|t| t.provider_id == "openrouter" && t.base_url == "https://openrouter.ai/api/v1")
    );
    assert!(
        targets
            .iter()
            .any(|t| t.provider_id == "gw" && t.protocol == WireProtocol::OpenAiResponses)
    );
    assert!(targets.iter().any(|t| t.provider_id == "deepseek"));
    assert!(is_discovery_target_bound_with_env(
        &ctrl,
        "openrouter",
        "https://openrouter.ai/api/v1",
        WireProtocol::OpenAiChat,
        &|_| None,
    ));
    assert!(!is_discovery_target_bound_with_env(
        &ctrl,
        "openrouter",
        "https://openrouter.ai/api/v1",
        WireProtocol::OpenAiResponses,
        &|_| None,
    ));
}

#[tokio::test]
async fn apply_theme_setting_preserves_custom_overrides_blocks_project_leak_and_respects_ephemeral()
{
    use crate::tui_bridge::TuiCommandSink;
    use medal_tui::ThemePreset;

    let tmp = tempfile::tempdir().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        "# keep comment\n[tui]\nfullscreen = false\n[tui.theme]\npreset = \"dark\"\naccent = \"#123456\"\n",
    )
    .unwrap();

    let catalog = ModelCatalog::builtin();
    let auth = AuthStore::new();
    let cli = Cli::parse_from([
        "medal",
        "--no-sandbox",
        "--config",
        cfg_path.to_str().unwrap(),
    ]);
    let loaded = crate::config::load_toml_file(&cfg_path).unwrap().unwrap();
    let mut cfg = resolve_config_with_auth(
        &cli,
        None,
        Some(loaded.clone()),
        &catalog,
        false,
        &auth,
        |_| None,
    )
    .unwrap();
    // Simulate a runtime/project override that should NOT leak into the persisted config file
    cfg.tui_theme.brand = Some("#abcdef".to_owned());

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
        None,
        Some(loaded),
        catalog,
        auth,
        true,
        Vec::new(),
    );
    let mut sink = TuiCommandSink::new(None, "settings", false);

    // Invalid preset is rejected
    assert!(
        ctrl.apply_and_save_setting("theme", "neon_rainbow", &mut sink)
            .await
            .is_err()
    );

    // Valid preset persists losslessly without leaking runtime brand override
    let msg = ctrl
        .apply_and_save_setting("theme", "light", &mut sink)
        .await
        .unwrap();
    assert!(msg.contains("Light"), "{msg}");
    assert_eq!(ctrl.cfg.tui_theme.preset, ThemePreset::Light);
    let disk_raw = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(disk_raw.contains("# keep comment"), "{disk_raw}");
    assert!(disk_raw.contains("preset = \"light\""), "{disk_raw}");
    assert!(disk_raw.contains("accent = \"#123456\""), "{disk_raw}");
    assert!(!disk_raw.contains("#abcdef"), "{disk_raw}");

    // Ephemeral mode updates in-memory preset even when global config has syntax errors
    ctrl.cfg.ephemeral = true;
    ctrl.startup_issues
        .push(crate::doctor::StartupIssue::InvalidGlobalConfig {
            path: cfg_path.clone(),
            error: "broken toml".to_owned(),
        });
    let eph_msg = ctrl
        .apply_and_save_setting("theme", "truecolor", &mut sink)
        .await
        .unwrap();
    assert!(eph_msg.contains("--ephemeral"), "{eph_msg}");
    assert_eq!(ctrl.cfg.tui_theme.preset, ThemePreset::Truecolor);
    let eph_fs_msg = ctrl
        .apply_and_save_setting("fullscreen", "true", &mut sink)
        .await
        .unwrap();
    assert!(eph_fs_msg.contains("--ephemeral"), "{eph_fs_msg}");
    assert!(ctrl.cfg.tui.fullscreen);
    let disk_after_eph = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(
        disk_after_eph.contains("preset = \"light\""),
        "{disk_after_eph}"
    );
    assert!(
        disk_after_eph.contains("fullscreen = false"),
        "{disk_after_eph}"
    );
}
