use std::collections::HashMap;

use clap::Parser;
use medal_core::PolicyAction;
use tempfile::tempdir;

use super::*;

#[test]
fn config_precedence_cli_overrides_project_which_overrides_global() {
    let dir = tempdir().unwrap();
    let cli = Cli::parse_from([
        "medal",
        "--trust-project-config",
        "--workspace",
        dir.path().to_str().unwrap(),
        "--model",
        "gpt-6.3-astra",
        "--effort",
        "high",
        "--mode",
        "bypass-approvals",
    ]);

    let global = FileConfig {
        model: Some("claude-sonnet-5-6".to_owned()),
        policy_mode: Some("standard".to_owned()),
        effort: Some("low".to_owned()),
        sandbox: Some(true),
        policy_rules: vec![PolicyRule {
            id: "glob-rule".to_owned(),
            tool_pattern: Some("grep".to_owned()),
            capability: None,
            action: PolicyAction::Allow,
            hard_deny: false,
            reason: None,
        }],
        ..FileConfig::default()
    };

    let project = FileConfig {
        model: Some("deepseek-flash".to_owned()),
        policy_mode: Some("auto-edit".to_owned()),
        sandbox: Some(false),
        policy_rules: vec![PolicyRule {
            id: "proj-rule".to_owned(),
            tool_pattern: Some("shell_exec".to_owned()),
            capability: None,
            action: PolicyAction::Ask,
            hard_deny: false,
            reason: Some("confirm shell".to_owned()),
        }],
        ..FileConfig::default()
    };

    let env_map = HashMap::from([("OPENAI_API_KEY", "sk-openai-test")]);
    let resolved = resolve_config(
        &cli,
        Some(global),
        Some(project),
        &ModelCatalog::builtin(),
        false,
        |k| env_map.get(k).map(|v| (*v).to_owned()),
    )
    .unwrap();

    assert_eq!(resolved.model_id, "gpt-6.3-astra");
    assert_eq!(
        resolved.catalog_entry.protocol,
        WireProtocol::OpenAiResponses
    );
    assert_eq!(resolved.policy_mode, PolicyMode::BypassApprovals);
    assert_eq!(resolved.thinking.effort, Some(ReasoningEffort::High));
    assert!(!resolved.sandbox_enabled);
    assert_eq!(resolved.api_key.as_deref(), Some("sk-openai-test"));
    assert_eq!(resolved.budget.compaction_trigger_tokens(), 240_000);
    assert_eq!(resolved.policy_rules.len(), 2);
    assert_eq!(resolved.policy_rules[0].id, "glob-rule");
    assert_eq!(resolved.policy_rules[1].id, "proj-rule");
}

#[test]
fn parses_toml_custom_models_and_policy_modes() {
    let toml_raw = r#"
            model = "my-local-deepseek"
            policy_mode = "auto-edit"
            effort = "xhigh"

            [models."my-local-deepseek"]
            protocol = "open_ai_chat"
            base_url = "http://127.0.0.1:11434/v1"
            context_window = 128000
            max_output_tokens = 16384
            supports_thinking = true
            preserve_reasoning_content = true
        "#;
    let parsed: FileConfig = toml::from_str(toml_raw).unwrap();
    let cli = Cli::parse_from(["medal", "--trust-project-config"]);
    let resolved = resolve_config(
        &cli,
        None,
        Some(parsed),
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )
    .unwrap();

    assert_eq!(resolved.model_id, "my-local-deepseek");
    assert_eq!(resolved.policy_mode, PolicyMode::AutoEdit);
    assert_eq!(resolved.thinking.effort, Some(ReasoningEffort::XHigh));
    assert_eq!(
        resolved.base_url.as_deref(),
        Some("http://127.0.0.1:11434/v1")
    );
    assert!(resolved.catalog_entry.preserve_reasoning_content);
    assert_eq!(resolved.budget.context_window, 128_000);
}

#[test]
fn full_auto_requires_sandbox_and_model_override_switches_provider_cleanly() {
    let bad_cli = Cli::parse_from(["medal", "--full-auto", "--no-sandbox"]);
    assert!(
        resolve_config(
            &bad_cli,
            None,
            None,
            &ModelCatalog::builtin(),
            false,
            |_| None
        )
        .is_err()
    );

    let auto_cli = Cli::parse_from(["medal", "--full-auto"]);
    let resolved = resolve_config(
        &auto_cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )
    .unwrap();
    assert!(resolved.sandbox_enabled);
    assert_eq!(resolved.policy_mode, PolicyMode::BypassApprovals);
    let disable = FileConfig {
        sandbox: Some(false),
        ..FileConfig::default()
    };
    assert!(resolved.security.sandbox_enabled(&disable, &disable));

    let ro_cli = Cli::parse_from(["medal", "--sandbox", "read-only"]);
    let ro_resolved = resolve_config(&ro_cli, None, None, &ModelCatalog::builtin(), false, |_| {
        None
    })
    .unwrap();
    assert!(ro_resolved.sandbox_enabled);
    assert_eq!(ro_resolved.policy_mode, PolicyMode::Plan);

    let env_map = HashMap::from([("OPENAI_API_KEY", "sk-openai")]);
    let switched = resolve_model_override(
        &ro_resolved,
        None,
        None,
        &ModelCatalog::builtin(),
        "openai/gpt-6.3-astra",
        Some(ReasoningEffort::XHigh),
        |k| env_map.get(k).map(|v| (*v).to_owned()),
    )
    .unwrap();
    assert_eq!(switched.model_id, "gpt-6.3-astra");
    assert_eq!(switched.api_key.as_deref(), Some("sk-openai"));
    assert_eq!(switched.thinking.effort, Some(ReasoningEffort::XHigh));
    assert_eq!(switched.budget.compaction_trigger_tokens(), 240_000);
}

#[test]
fn saved_keyless_gateway_and_changed_endpoints_do_not_inherit_secrets() {
    let mut auth = AuthStore::new();
    let url = "https://gateway.invalid/v1";
    auth.insert(
        "gateway",
        crate::auth::StoredCredential::ApiKey {
            key: String::new(),
            base_url: Some(url.to_owned()),
            protocol: Some(WireProtocol::OpenAiChat),
        },
    );
    let mut entry = ModelCatalog::builtin()
        .lookup(Some("openai"), "gpt-6.3-astra")
        .unwrap()
        .clone();
    entry.provider_id = "gateway".into();
    entry.base_url = Some(url.into());
    entry.env_vars = vec!["GATEWAY_API_KEY".into()];
    let lookup = |name: &str| {
        matches!(name, "GATEWAY_API_KEY" | "MEDAL_API_KEY").then(|| "secret".to_owned())
    };
    assert_eq!(
        resolve_api_key_with_source(None, &entry, Some(url), &auth, &lookup),
        (None, ApiKeySource::KeylessLocalGateway)
    );
    entry.base_url = Some("https://other.invalid/v1".into());
    let (key, _) = resolve_api_key_with_source(None, &entry, Some(url), &auth, &|name| {
        (name == "GATEWAY_API_KEY").then(|| "secret".to_owned())
    });
    assert_eq!(key, None);
}

#[test]
fn auth_store_precedence_scoping_explicit_env_and_toml_roundtrip() {
    let mut auth = AuthStore::new();
    auth.insert(
        "anthropic",
        crate::auth::StoredCredential::ApiKey {
            key: "sk-ant-from-auth-1234".to_owned(),
            base_url: None,
            protocol: None,
        },
    );
    auth.insert(
        "local-ollama",
        crate::auth::StoredCredential::ApiKey {
            key: "ollama-token-9999".to_owned(),
            base_url: Some("http://127.0.0.1:11434/v1".to_owned()),
            protocol: Some(WireProtocol::OpenAiChat),
        },
    );

    let catalog = ModelCatalog::builtin();
    let env_map = HashMap::from([
        ("ANTHROPIC_API_KEY", "sk-ant-from-env-old"),
        ("ALT_KEY", "sk-explicit-env"),
    ]);
    let lookup = |k: &str| env_map.get(k).map(|v| (*v).to_owned());

    // 1. auth.json 优先于环境变量
    let cli = Cli::parse_from(["medal", "--model", "claude-sonnet-5-6"]);
    let resolved =
        resolve_config_with_auth(&cli, None, None, &catalog, false, &auth, lookup).unwrap();
    assert_eq!(resolved.api_key.as_deref(), Some("sk-ant-from-auth-1234"));
    assert!(matches!(
        resolved.api_key_source,
        ApiKeySource::AuthFile { .. }
    ));

    // 2. 官方 auth.json 密钥绝不泄露给第三方 --base-url
    let foreign_cli = Cli::parse_from([
        "medal",
        "--model",
        "claude-sonnet-5-6",
        "--base-url",
        "https://untrusted.example/v1",
    ]);
    let foreign =
        resolve_config_with_auth(&foreign_cli, None, None, &catalog, false, &auth, lookup).unwrap();
    assert!(foreign.api_key.is_none());
    assert_eq!(foreign.api_key_source, ApiKeySource::Missing);

    // 3. 显式 api_key_env 严格只查该环境变量，不回退到 auth.json
    let explicit_glob = FileConfig {
        api_key_env: Some("MISSING_CUSTOM_ENV".to_owned()),
        ..FileConfig::default()
    };
    let explicit = resolve_config_with_auth(
        &cli,
        Some(explicit_glob),
        None,
        &catalog,
        false,
        &auth,
        lookup,
    )
    .unwrap();
    assert!(explicit.api_key.is_none());

    // 4. auth.json 中的自定义网关提供 base_url + protocol + key
    let gw_cli = Cli::parse_from([
        "medal",
        "--provider",
        "local-ollama",
        "--model",
        "qwen3-coder",
    ]);
    let gw = resolve_config_with_auth(&gw_cli, None, None, &catalog, false, &auth, lookup).unwrap();
    assert_eq!(gw.base_url.as_deref(), Some("http://127.0.0.1:11434/v1"));
    assert_eq!(gw.catalog_entry.protocol, WireProtocol::OpenAiChat);
    assert_eq!(gw.api_key.as_deref(), Some("ollama-token-9999"));

    // 5. FileConfig TOML 原子保存与重读往返
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    let starter = default_starter_config();
    save_toml_file(&cfg_path, &starter).unwrap();
    let (reloaded, err) = load_toml_file_lenient(&cfg_path);
    assert!(err.is_none());
    assert_eq!(
        reloaded.unwrap().model.as_deref(),
        Some("claude-sonnet-5-6")
    );
}

#[test]
fn tui_and_statusbar_toml_roundtrip_comment_preservation_and_cli_precedence() {
    use medal_tui::{
        ContextChartStyle, EffortChartStyle, StatusBarConfig, StatusBarLayout, StatusBarPreset,
        TokenChartStyle,
    };

    let dir = tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "# keep my header comment\nmodel = \"claude-sonnet-5-6\"\n",
    )
    .unwrap();

    let mut sb = StatusBarConfig::from_preset(StatusBarPreset::Rich);
    sb.context_style = ContextChartStyle::Ring;
    sb.effort_style = EffortChartStyle::Bars;
    sb.tokens_style = TokenChartStyle::Bar;

    let next = FileConfig {
        model: Some("claude-sonnet-5-6".to_owned()),
        tui: Some(TuiFileConfig {
            fullscreen: Some(true),
            mouse_scroll: Some(false),
            markdown_line_numbers: Some(false),
            status_bar: Some(sb.clone()),
            ..TuiFileConfig::default()
        }),
        ..FileConfig::default()
    };
    let saved = edit_config_field(&path, "tui", None, &next).unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("# keep my header comment"));
    let tui = saved.tui.as_ref().unwrap();
    assert_eq!(tui.fullscreen, Some(true));
    assert_eq!(tui.mouse_scroll, Some(false));
    assert_eq!(tui.markdown_line_numbers, Some(false));
    assert_eq!(tui.status_bar.as_ref(), Some(&sb));

    // Partial [tui.status_bar] loads cleanly using serde defaults
    let partial_path = dir.path().join("partial.toml");
    std::fs::write(
        &partial_path,
        "[tui.status_bar]\nlayout = \"two_line\"\ncontext_style = \"dots\"\n",
    )
    .unwrap();
    let partial = load_toml_file(&partial_path).unwrap().unwrap();
    let p_sb = partial.tui.as_ref().unwrap().status_bar.as_ref().unwrap();
    assert_eq!(p_sb.layout, StatusBarLayout::TwoLine);
    assert_eq!(p_sb.context_style, ContextChartStyle::Dots);
    assert!(p_sb.enabled);

    // Legacy [tui.status_bar] containing "help" deserializes cleanly and strips Help
    let legacy_path = dir.path().join("legacy_help.toml");
    std::fs::write(
        &legacy_path,
        "[tui.status_bar]\nright = [\"model\", \"effort\", \"context\", \"tokens\", \"cost\", \"help\"]\n",
    )
    .unwrap();
    let legacy = load_toml_file(&legacy_path).unwrap().unwrap();
    let legacy_sb = legacy.tui.as_ref().unwrap().status_bar.as_ref().unwrap();
    assert_eq!(legacy_sb.matching_preset(), Some(StatusBarPreset::Balanced));
    assert!(!legacy_sb.right.contains(&medal_tui::StatusItemKind::Help));

    // CLI `--fullscreen` overrides global `fullscreen = false`
    let auth = AuthStore::new();
    let catalog = ModelCatalog::builtin();
    let glob_off = FileConfig {
        tui: Some(TuiFileConfig {
            fullscreen: Some(false),
            ..TuiFileConfig::default()
        }),
        ..FileConfig::default()
    };
    let cli_fs = Cli::parse_from(["medal", "--fullscreen"]);
    let resolved = resolve_config_with_auth(
        &cli_fs,
        Some(glob_off),
        None,
        &catalog,
        false,
        &auth,
        |_| None,
    )
    .unwrap();
    assert!(resolved.tui.fullscreen);
}

#[test]
fn resolves_saved_auth_provider_on_cold_start_and_isolates_cli_model_provider() {
    let mut auth = AuthStore::new();
    auth.insert(
        "deepseek",
        crate::auth::StoredCredential::ApiKey {
            key: "sk-deepseek-saved".to_owned(),
            base_url: None,
            protocol: None,
        },
    );
    let catalog = ModelCatalog::builtin();

    // Empty config + saved deepseek key reuses deepseek automatically on cold startup
    let bare_cli = Cli::parse_from(["medal"]);
    let cold =
        resolve_config_with_auth(&bare_cli, None, None, &catalog, false, &auth, |_| None).unwrap();
    assert_eq!(cold.catalog_entry.provider_id, "deepseek");
    assert_eq!(cold.model_id, "deepseek-flash");
    assert_eq!(cold.api_key.as_deref(), Some("sk-deepseek-saved"));
    assert!(matches!(cold.api_key_source, ApiKeySource::AuthFile { .. }));

    // CLI `--model` without `--provider` must not inherit a stale `glob.provider`
    let glob_ds = FileConfig {
        provider: Some("deepseek".to_owned()),
        model: Some("deepseek-flash".to_owned()),
        ..FileConfig::default()
    };
    let cli_openai = Cli::parse_from(["medal", "--model", "gpt-6.3-astra"]);
    let env_map = HashMap::from([("OPENAI_API_KEY", "sk-openai-env")]);
    let switched = resolve_config_with_auth(
        &cli_openai,
        Some(glob_ds),
        None,
        &catalog,
        false,
        &auth,
        |k| env_map.get(k).map(|v| (*v).to_owned()),
    )
    .unwrap();
    assert_eq!(switched.catalog_entry.provider_id, "openai");
    assert_eq!(switched.api_key.as_deref(), Some("sk-openai-env"));
}

#[test]
fn resolves_cli_model_env_provider_auth_skip_and_preserves_tui_comments() {
    let mut auth = AuthStore::new();
    auth.insert(
        "anthropic",
        crate::auth::StoredCredential::ApiKey {
            key: "   ".to_owned(),
            base_url: Some("https://proxy.example/anthropic".to_owned()),
            protocol: Some(WireProtocol::AnthropicMessages),
        },
    );
    let catalog = ModelCatalog::builtin();
    assert_eq!(
        pick_configured_auth_default(
            &auth,
            &catalog,
            &FileConfig::default(),
            &FileConfig::default()
        ),
        None
    );

    let mut custom_glob = FileConfig {
        provider: Some("my-gw".to_owned()),
        model: Some("custom-chat".to_owned()),
        ..FileConfig::default()
    };
    custom_glob.models.insert(
        "custom-chat".to_owned(),
        CustomModelConfig {
            provider: Some("my-gw".to_owned()),
            protocol: Some(WireProtocol::OpenAiChat),
            base_url: Some("https://gw.example/v1".to_owned()),
            ..CustomModelConfig::default()
        },
    );
    let cli_model = Cli::parse_from(["medal", "--model", "custom-chat"]);
    let resolved_custom = resolve_config_with_auth(
        &cli_model,
        Some(custom_glob),
        None,
        &catalog,
        false,
        &auth,
        |_| None,
    )
    .unwrap();
    assert_eq!(resolved_custom.catalog_entry.provider_id, "my-gw");
    assert_eq!(resolved_custom.model_id, "custom-chat");

    let glob_ds = FileConfig {
        provider: Some("deepseek".to_owned()),
        model: Some("deepseek-reasoner".to_owned()),
        ..FileConfig::default()
    };
    let env_map = HashMap::from([
        ("MEDAL_PROVIDER", "deepseek"),
        ("DEEPSEEK_API_KEY", "sk-ds-env"),
    ]);
    let bare_cli = Cli::parse_from(["medal"]);
    let env_ds = resolve_config_with_auth(
        &bare_cli,
        Some(glob_ds),
        None,
        &catalog,
        false,
        &AuthStore::default(),
        |k| env_map.get(k).map(|v| (*v).to_owned()),
    )
    .unwrap();
    assert_eq!(env_ds.catalog_entry.provider_id, "deepseek");
    assert_eq!(env_ds.model_id, "deepseek-reasoner");

    let dir = tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "[tui]\n# keep sibling tui comment\nmouse_scroll = true\n",
    )
    .unwrap();
    let next = FileConfig {
        tui: Some(TuiFileConfig {
            fullscreen: Some(true),
            ..TuiFileConfig::default()
        }),
        ..FileConfig::default()
    };
    edit_config_field(&path, "tui", Some("fullscreen"), &next).unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(raw.contains("# keep sibling tui comment"));
    assert!(raw.contains("mouse_scroll = true"));
    assert!(raw.contains("fullscreen = true"));
}

#[test]
fn keyless_lan_gateway_builds_provider_while_keyless_openrouter_default_is_rejected() {
    let catalog = ModelCatalog::builtin();
    let cli_lan = Cli::parse_from([
        "medal",
        "--provider",
        "openai",
        "--model",
        "gpt-6.3-astra",
        "--base-url",
        "http://192.168.1.50:11434/v1",
    ]);
    let resolved_lan = resolve_config_with_auth(
        &cli_lan,
        None,
        None,
        &catalog,
        false,
        &AuthStore::default(),
        |_| None,
    )
    .unwrap();
    assert_eq!(
        resolved_lan.api_key_source,
        ApiKeySource::KeylessLocalGateway
    );
    assert!(
        crate::wiring::build_provider(&resolved_lan).is_ok(),
        "keyless custom LAN gateway must build provider"
    );

    let cli_spoofed = Cli::parse_from([
        "medal",
        "--provider",
        "openai",
        "--model",
        "gpt-6.3-astra",
        "--base-url",
        "https://api.openai.com/v1",
    ]);
    let resolved_official = resolve_config_with_auth(
        &cli_spoofed,
        None,
        None,
        &catalog,
        false,
        &AuthStore::default(),
        |_| None,
    )
    .unwrap();
    assert_eq!(resolved_official.api_key_source, ApiKeySource::Missing);
    assert!(
        crate::wiring::build_provider(&resolved_official).is_err(),
        "official endpoint without API key must fail to build provider"
    );
}

#[test]
fn resolves_native_gemini_ollama_and_bedrock_credentials() {
    let catalog = ModelCatalog::builtin();

    // 1. Gemini 模型自动推断 google 提供商与 GEMINI_API_KEY
    let cli_gem = Cli::parse_from(["medal", "--model", "gemini-2.5-pro"]);
    let resolved_gem = resolve_config_with_auth(
        &cli_gem,
        None,
        None,
        &catalog,
        false,
        &AuthStore::default(),
        |name| (name == "GEMINI_API_KEY").then(|| "AIza-test-gemini-key-12345".to_owned()),
    )
    .unwrap();
    assert_eq!(
        resolved_gem.catalog_entry.protocol,
        WireProtocol::GoogleGemini
    );
    assert!(matches!(
        resolved_gem.api_key_source,
        ApiKeySource::EnvVar { ref var_name, .. } if var_name == "GEMINI_API_KEY"
    ));

    // 2. 原生 Ollama 默认无需 API Key 即可构建
    let cli_ollama = Cli::parse_from(["medal", "--provider", "ollama", "--model", "qwen3:32b"]);
    let resolved_ollama = resolve_config_with_auth(
        &cli_ollama,
        None,
        None,
        &catalog,
        false,
        &AuthStore::default(),
        |_| None,
    )
    .unwrap();
    assert_eq!(
        resolved_ollama.catalog_entry.protocol,
        WireProtocol::OllamaNative
    );
    assert_eq!(
        resolved_ollama.api_key_source,
        ApiKeySource::KeylessLocalGateway
    );
    assert!(crate::wiring::build_provider(&resolved_ollama).is_ok());

    // 3. AWS Bedrock 识别 AWS_ACCESS_KEY_ID + AWS_SECRET_ACCESS_KEY
    let cli_br = Cli::parse_from([
        "medal",
        "--provider",
        "bedrock",
        "--model",
        "anthropic.claude-3-7-sonnet-20250219-v1:0",
    ]);
    let resolved_br = resolve_config_with_auth(
        &cli_br,
        None,
        None,
        &catalog,
        false,
        &AuthStore::default(),
        |name| match name {
            "AWS_ACCESS_KEY_ID" => Some("AKIAIOSFODNN7EXAMPLE".to_owned()),
            "AWS_SECRET_ACCESS_KEY" => Some("wJalrXUtnFEMI/K7MDENG/bPxRfiCY".to_owned()),
            _ => None,
        },
    )
    .unwrap();
    assert_eq!(resolved_br.catalog_entry.protocol, WireProtocol::AwsBedrock);
    assert!(matches!(
        resolved_br.api_key_source,
        ApiKeySource::EnvVar { ref var_name, .. } if var_name == "AWS_ACCESS_KEY_ID"
    ));
}

#[test]
fn debug_impl_redacts_api_key_sensitive_headers_and_proxy_credentials() {
    let cli = Cli::parse_from(["medal", "--model", "claude-sonnet-5-6"]);
    let mut glob = FileConfig {
        proxy_url: Some("http://alice:super-secret-proxy-pass@proxy.corp.local:8080".to_owned()),
        ..FileConfig::default()
    };
    glob.extra_headers.insert(
        "Authorization".to_owned(),
        "Bearer top-secret-header-token".to_owned(),
    );
    glob.extra_headers
        .insert("X-Tenant-Id".to_owned(), "team-platform".to_owned());

    let env_map = HashMap::from([("ANTHROPIC_API_KEY", "sk-ant-live-secret-999999")]);
    let resolved = resolve_config(
        &cli,
        Some(glob.clone()),
        None,
        &ModelCatalog::builtin(),
        false,
        |k| env_map.get(k).map(|v| (*v).to_owned()),
    )
    .unwrap();

    let dbg_resolved = format!("{resolved:?}");
    assert!(!dbg_resolved.contains("sk-ant-live-secret-999999"));
    assert!(!dbg_resolved.contains("top-secret-header-token"));
    assert!(!dbg_resolved.contains("super-secret-proxy-pass"));
    assert!(dbg_resolved.contains("<redacted>"));
    assert!(dbg_resolved.contains("team-platform"));

    let dbg_file = format!("{glob:?}");
    assert!(!dbg_file.contains("top-secret-header-token"));
    assert!(!dbg_file.contains("super-secret-proxy-pass"));

    // When api_key is absent, Debug prints None (not <redacted>)
    let keyless =
        resolve_config(&cli, None, None, &ModelCatalog::builtin(), false, |_| None).unwrap();
    let dbg_keyless = format!("{keyless:?}");
    assert!(dbg_keyless.contains("api_key: None"));
}

#[test]
fn detects_unknown_config_keys_and_surfaces_in_resolved_config() {
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(
        &cfg_path,
        r##"
model = "claude-sonnet-5-6"
max_turns = 20

[tui]
live_thinking = true

[tui.theme]
preset = "dark"
bogus_color = "#ff00ff"

[sandbox_policy]
unknown_sbx_opt = true

[models."my-model"]
protocol = "open_ai_chat"
extra_bad_field = 123
"##,
    )
    .unwrap();

    let loaded = load_toml_file(&cfg_path).unwrap().unwrap();
    assert!(
        loaded
            .unknown_key_warnings
            .iter()
            .any(|w| w.contains("max_turns") && w.contains("max_turn_steps"))
    );
    assert!(
        loaded
            .unknown_key_warnings
            .iter()
            .any(|w| w.contains("tui.live_thinking"))
    );
    assert!(
        loaded
            .unknown_key_warnings
            .iter()
            .any(|w| w.contains("tui.theme.bogus_color"))
    );
    assert!(
        loaded
            .unknown_key_warnings
            .iter()
            .any(|w| w.contains("sandbox_policy.unknown_sbx_opt"))
    );
    assert!(
        loaded
            .unknown_key_warnings
            .iter()
            .any(|w| w.contains("models.my-model.extra_bad_field"))
    );

    let cli = Cli::parse_from(["medal"]);
    let resolved = resolve_config(
        &cli,
        Some(loaded),
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )
    .unwrap();
    assert_eq!(resolved.config_warnings.len(), 5);
}

#[test]
fn merges_enterprise_network_config_and_builds_http_client_config() {
    let raw = r#"
model = "corp-llm"
api_version = "2023-06-01"
ca_cert_path = "/etc/ssl/corp-ca.pem"
proxy_url = "http://proxy.internal:3128"
connect_timeout_secs = 30
idle_timeout_secs = 300
request_timeout_secs = 900

[extra_headers]
X-Corp-Env = "prod"
X-Override = "from-global"

[models."corp-llm"]
protocol = "open_ai_chat"
base_url = "https://llm.internal/v1"
idle_timeout_secs = 600

[models."corp-llm".extra_headers]
X-Override = "from-model"
X-Model-Tag = "v2"
"#;
    let parsed: FileConfig = toml::from_str(raw).unwrap();
    let cli = Cli::parse_from(["medal"]);
    let resolved = resolve_config(
        &cli,
        Some(parsed),
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )
    .unwrap();

    let http = resolved.http_client_config();
    assert_eq!(http.connect_timeout, Duration::from_secs(30));
    assert_eq!(http.idle_timeout, Duration::from_secs(600));
    assert_eq!(http.request_timeout, Some(Duration::from_secs(900)));
    assert_eq!(http.api_version.as_deref(), Some("2023-06-01"));
    assert_eq!(
        http.ca_cert_path.as_deref(),
        Some(Path::new("/etc/ssl/corp-ca.pem"))
    );
    assert_eq!(
        http.proxy_url.as_deref(),
        Some("http://proxy.internal:3128")
    );
    assert_eq!(
        http.extra_headers.get("X-Corp-Env").map(String::as_str),
        Some("prod")
    );
    assert_eq!(
        http.extra_headers.get("X-Override").map(String::as_str),
        Some("from-model")
    );
    assert_eq!(
        http.extra_headers.get("X-Model-Tag").map(String::as_str),
        Some("v2")
    );
}

#[test]
fn tui_theme_and_show_live_thinking_parse_and_persist_preserving_comments() {
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("config.toml");
    std::fs::write(
            &cfg_path,
            "# user comment\n[tui]\nfullscreen = false\n[tui.theme]\npreset = \"light\"\naccent = \"#112233\"\n",
        )
        .unwrap();

    let loaded = load_toml_file(&cfg_path).unwrap().unwrap();
    assert_eq!(loaded.unknown_key_warnings, Vec::<String>::new());
    let cli = Cli::parse_from(["medal"]);
    let resolved = resolve_config(
        &cli,
        Some(loaded),
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )
    .unwrap();
    assert_eq!(resolved.tui_theme.preset, medal_tui::ThemePreset::Light);
    assert_eq!(resolved.tui_theme.accent.as_deref(), Some("#112233"));
    assert!(!resolved.show_live_thinking);

    let updated = persist_tui_setting_show_live_thinking(&cfg_path, true).unwrap();
    assert_eq!(
        updated.tui.as_ref().and_then(|t| t.show_live_thinking),
        Some(true)
    );
    let raw_after = std::fs::read_to_string(&cfg_path).unwrap();
    assert!(raw_after.contains("# user comment"));
    assert!(raw_after.contains("show_live_thinking = true"));
    assert!(raw_after.contains("preset = \"light\""));
}

#[test]
fn project_config_trust_loader_persists_digest_and_invalidates_on_edit() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let proj_path = ws.join(".medal.toml");
    std::fs::write(&proj_path, "model = \"deepseek-flash\"\n").unwrap();

    // Untrusted initially
    let (cfg0, trusted0) = load_project_config_with_trust(&ws, &home, false, true).unwrap();
    assert!(cfg0.is_none());
    assert!(!trusted0);

    // Explicit trust records SHA-256 digest
    let (cfg1, trusted1) = load_project_config_with_trust(&ws, &home, true, true).unwrap();
    assert!(trusted1);
    assert_eq!(cfg1.unwrap().model.as_deref(), Some("deepseek-flash"));

    // Subsequent run without flag auto-trusts while SHA-256 matches
    let (cfg2, trusted2) = load_project_config_with_trust(&ws, &home, false, true).unwrap();
    assert!(trusted2);
    assert_eq!(cfg2.unwrap().model.as_deref(), Some("deepseek-flash"));

    // Editing .medal.toml invalidates trust immediately
    std::fs::write(&proj_path, "model = \"deepseek-flash\"\nsandbox = false\n").unwrap();
    let (cfg3, trusted3) = load_project_config_with_trust(&ws, &home, false, true).unwrap();
    assert!(cfg3.is_none());
    assert!(!trusted3);
}

#[test]
#[allow(clippy::too_many_lines)]
fn resume_guardrail_and_tui_expand_config_parse_with_zero_unknown_key_warnings() {
    let raw = r"
max_turn_steps = 0
max_subagent_steps = 0
max_turn_duration_secs = 0
subagent_timeout_secs = 0
max_provider_retries = 7
max_token_continuations = 4
max_todo_closure_nudges = 3
doom_loop_warn_threshold = 2
doom_loop_break_threshold = 6
max_consecutive_error_steps = 10
synthesize_on_max_steps = false
strict_read_before_edit = false

[resume]
restore_model = true
restore_effort = false
restore_mode = true
restore_bypass_modes = false

[tui.expand]
peek_command_lines = 12
peek_output_lines = 30
peek_output_step = 40
peek_output_max_lines = 160
";
    let warnings = detect_unknown_config_keys(raw, "config.toml");
    assert!(
        warnings.is_empty(),
        "expected zero unknown-key warnings, got: {warnings:?}"
    );

    let parsed: FileConfig = toml::from_str(raw).unwrap();
    let cli = Cli::parse_from(["medal"]);
    let resolved = resolve_config(
        &cli,
        Some(parsed),
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )
    .unwrap();

    assert_eq!(resolved.max_turn_steps, None);
    assert_eq!(resolved.max_subagent_steps, None);
    assert_eq!(resolved.max_turn_duration_secs, None);
    assert_eq!(resolved.subagent_timeout_secs, None);
    assert_eq!(resolved.max_provider_retries, 7);
    assert_eq!(resolved.max_token_continuations, 4);
    assert_eq!(resolved.max_todo_closure_nudges, 3);
    assert_eq!(resolved.doom_loop_warn_threshold, 2);
    assert_eq!(resolved.doom_loop_break_threshold, 6);
    assert_eq!(resolved.max_consecutive_error_steps, 10);
    assert!(!resolved.synthesize_on_max_steps);
    assert!(!resolved.strict_read_before_edit);
    assert!(resolved.resume.restore_model);
    assert!(!resolved.resume.restore_effort);
    assert!(resolved.resume.restore_mode);
    assert!(!resolved.resume.restore_bypass_modes);
    assert_eq!(resolved.tui_expand.peek_command_lines, 12);
    assert_eq!(resolved.tui_expand.peek_output_lines, 30);
    assert_eq!(resolved.tui_expand.peek_output_step, 40);
    assert_eq!(resolved.tui_expand.peek_output_max_lines, 160);

    // Verify defaults when omitted + CLI --max-turn-steps 0 override + --effort off
    let default_cli = Cli::parse_from(["medal", "--effort", "off"]);
    let default_resolved = resolve_config(
        &default_cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )
    .unwrap();
    assert_eq!(default_resolved.max_turn_steps, None);
    assert_eq!(default_resolved.max_subagent_steps, None);
    assert_eq!(default_resolved.max_turn_duration_secs, None);
    assert_eq!(default_resolved.subagent_timeout_secs, Some(600));
    assert_eq!(default_resolved.max_provider_retries, 5);
    assert_eq!(default_resolved.max_token_continuations, 3);
    assert_eq!(default_resolved.max_todo_closure_nudges, 2);
    assert_eq!(default_resolved.doom_loop_warn_threshold, 3);
    assert_eq!(default_resolved.doom_loop_break_threshold, 5);
    assert_eq!(default_resolved.max_consecutive_error_steps, 8);
    assert!(default_resolved.synthesize_on_max_steps);
    assert!(default_resolved.strict_read_before_edit);
    assert_eq!(default_resolved.resume, ResumeConfig::default());
    assert_eq!(default_resolved.thinking, ThinkingConfig::disabled());
    assert!(default_resolved.explicit_cli_effort);
    assert_eq!(default_resolved.max_tokens, 32_768);

    // CLI --max-turn-steps 0 overrides positive file config to unlimited (None)
    let cli_zero = Cli::parse_from(["medal", "--max-turn-steps", "0"]);
    let glob_capped = FileConfig {
        max_turn_steps: Some(15),
        ..FileConfig::default()
    };
    let zero_resolved = resolve_config(
        &cli_zero,
        Some(glob_capped),
        None,
        &ModelCatalog::builtin(),
        false,
        |_| None,
    )
    .unwrap();
    assert_eq!(zero_resolved.max_turn_steps, None);
}

#[test]
#[allow(clippy::too_many_lines)]
fn resolve_resumed_session_settings_precedence_fork_and_bypass_modes() {
    use medal_protocol::{EntryPayload, TodoStatus};

    let sid = SessionId::new();
    let e1 = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: "claude-sonnet-5-6".to_owned(),
            provider: Some("anthropic".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: Some("/tmp/ws".to_owned()),
            thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::High)),
            policy_mode: Some(PolicyMode::AutoEdit),
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        2_000,
        EntryPayload::TodoListUpdated {
            items: vec![TodoItem {
                id: "t1".to_owned(),
                content: "early task".to_owned(),
                status: TodoStatus::InProgress,
            }],
        },
    );
    let e3 = SessionEntry::new(
        Some(e2.id),
        3_000,
        EntryPayload::ModelChanged {
            previous: "claude-sonnet-5-6".to_owned(),
            current: "gpt-6.3-astra".to_owned(),
            provider: Some("openai".to_owned()),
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
            current: PolicyMode::BypassApprovals,
        },
    );
    let entries = vec![e1.clone(), e2.clone(), e3, e4, e5];

    // 1. Default [resume] auto-restores model, provider, disabled thinking, and BypassApprovals
    let full = resolve_resumed_session_settings(
        sid,
        entries.clone(),
        None,
        &ResumeConfig::default(),
        ResumeCliOverrides::default(),
    )
    .unwrap();
    assert_eq!(full.provider.as_deref(), Some("openai"));
    assert_eq!(full.model.as_deref(), Some("gpt-6.3-astra"));
    assert_eq!(full.thinking, Some(ThinkingConfig::disabled()));
    assert_eq!(full.policy_mode, Some(PolicyMode::BypassApprovals));
    assert_eq!(full.todos.len(), 1);
    assert_eq!(full.warnings, Vec::<String>::new());

    // 2. restore_bypass_modes = false clamps BypassApprovals -> Standard with warning
    let clamped_cfg = ResumeConfig {
        restore_bypass_modes: false,
        ..ResumeConfig::default()
    };
    let clamped = resolve_resumed_session_settings(
        sid,
        entries.clone(),
        None,
        &clamped_cfg,
        ResumeCliOverrides::default(),
    )
    .unwrap();
    assert_eq!(clamped.policy_mode, Some(PolicyMode::Standard));
    assert_eq!(clamped.warnings.len(), 1);
    assert!(clamped.warnings[0].contains("clamped"));

    // 3. --sandbox read-only forces Plan regardless of saved mode
    let ro = resolve_resumed_session_settings(
        sid,
        entries.clone(),
        None,
        &ResumeConfig::default(),
        ResumeCliOverrides {
            read_only: true,
            ..ResumeCliOverrides::default()
        },
    )
    .unwrap();
    assert_eq!(ro.policy_mode, Some(PolicyMode::Plan));

    // 4. Explicit CLI overrides suppress restored model/effort/mode
    let explicit = resolve_resumed_session_settings(
        sid,
        entries.clone(),
        None,
        &ResumeConfig::default(),
        ResumeCliOverrides {
            read_only: false,
            sandbox_enabled: true,
            explicit_model: true,
            explicit_provider: false,
            explicit_effort: true,
            explicit_mode: true,
        },
    )
    .unwrap();
    assert_eq!(explicit.provider, None);
    assert_eq!(explicit.model, None);
    assert_eq!(explicit.thinking, None);
    assert_eq!(explicit.policy_mode, None);

    // 5. H1: BypassApprovals clamps to Standard when sandbox_enabled == false, restores when true
    let no_sandbox = resolve_resumed_session_settings(
        sid,
        entries.clone(),
        None,
        &ResumeConfig::default(),
        ResumeCliOverrides {
            sandbox_enabled: false,
            ..ResumeCliOverrides::default()
        },
    )
    .unwrap();
    assert_eq!(no_sandbox.policy_mode, Some(PolicyMode::Standard));
    assert_eq!(no_sandbox.warnings.len(), 1);
    assert!(no_sandbox.warnings[0].contains("OS sandbox"));

    // 6. Forking to e2 reads pre-e3 model/provider/thinking/policy_mode
    let forked = resolve_resumed_session_settings(
        sid,
        entries,
        Some(e2.id),
        &ResumeConfig::default(),
        ResumeCliOverrides::default(),
    )
    .unwrap();
    assert_eq!(forked.provider.as_deref(), Some("anthropic"));
    assert_eq!(forked.model.as_deref(), Some("claude-sonnet-5-6"));
    assert_eq!(
        forked.thinking,
        Some(ThinkingConfig::adaptive(ReasoningEffort::High))
    );
    assert_eq!(forked.policy_mode, Some(PolicyMode::AutoEdit));
    assert_eq!(forked.todos.len(), 1);
}

#[test]
fn env_model_and_provider_set_new_session_defaults_without_blocking_resume() {
    let catalog = ModelCatalog::builtin();
    let cli = Cli::parse_from(["medal", "--no-sandbox"]);
    let glob = FileConfig {
        provider: Some("anthropic".to_owned()),
        model: Some("claude-sonnet-5-6".to_owned()),
        ..FileConfig::default()
    };
    let env_map = HashMap::from([
        ("MEDAL_PROVIDER", "deepseek"),
        ("MEDAL_MODEL", "deepseek-flash"),
        ("DEEPSEEK_API_KEY", "sk-ds-env"),
    ]);
    let resolved = resolve_config_with_auth(
        &cli,
        Some(glob),
        None,
        &catalog,
        false,
        &AuthStore::default(),
        |k| env_map.get(k).map(|v| (*v).to_owned()),
    )
    .unwrap();

    // MEDAL_PROVIDER / MEDAL_MODEL override config.toml for new sessions
    assert_eq!(resolved.catalog_entry.provider_id, "deepseek");
    assert_eq!(resolved.model_id, "deepseek-flash");
    // But they do NOT set explicit_cli_model / explicit_cli_provider, so --resume still restores saved session model/provider!
    assert!(!resolved.explicit_cli_model);
    assert!(!resolved.explicit_cli_provider);

    let sid = SessionId::new();
    let root = SessionEntry::new(
        None,
        1_000,
        medal_protocol::EntryPayload::SessionCreated {
            model: "gpt-6.3-astra".to_owned(),
            provider: Some("openai".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let resumed = resolve_resumed_session_settings(
        sid,
        vec![root],
        None,
        &resolved.resume,
        ResumeCliOverrides {
            read_only: resolved.read_only,
            sandbox_enabled: resolved.sandbox_enabled,
            explicit_model: resolved.explicit_cli_model,
            explicit_provider: resolved.explicit_cli_provider,
            explicit_effort: resolved.explicit_cli_effort,
            explicit_mode: resolved.explicit_cli_mode,
        },
    )
    .unwrap();
    assert_eq!(resumed.provider.as_deref(), Some("openai"));
    assert_eq!(resumed.model.as_deref(), Some("gpt-6.3-astra"));
}
