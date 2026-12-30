use std::ffi::OsStr;

use clap::Parser;
use medal_core::{ReasoningEffort, SessionStore, ThinkingConfig};
use medal_protocol::{EntryPayload, SessionEntry, SessionId};
use medal_provider::ModelCatalog;
use medal_store::JsonlSessionStore;

use crate::auth::AuthStore;
use crate::cli::Cli;
use crate::config::{self, resolve_config_with_auth};
use crate::resume::apply_startup_resume_settings_with_env;
use crate::wiring::build_provider;
use crate::{run_cli, should_enable_interactive_tools, should_use_color};

#[test]
fn no_color_empty_string_does_not_disable_color() {
    assert!(should_use_color(false, None, true));
    assert!(should_use_color(false, Some(OsStr::new("")), true));
    assert!(!should_use_color(false, Some(OsStr::new("1")), true));
    assert!(!should_use_color(false, Some(OsStr::new("true")), true));
    assert!(!should_use_color(true, None, true));
    assert!(!should_use_color(false, None, false));
}

#[test]
fn non_tty_stdin_disables_interactive_tools_even_without_print_flag() {
    assert!(should_enable_interactive_tools(false, true));
    assert!(!should_enable_interactive_tools(false, false));
    assert!(!should_enable_interactive_tools(true, true));
    assert!(!should_enable_interactive_tools(true, false));
}

#[tokio::test]
async fn run_cli_rejects_conflicting_resume_flag_and_subcommand() {
    let cli = Cli::parse_from(["medal", "-r", "sess-a", "resume", "sess-b"]);
    let err = Box::pin(run_cli(cli)).await.unwrap_err();
    assert!(
        err.to_string().contains("cannot combine --resume/-c"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn startup_resume_enforces_endpoint_isolation_and_keyless_local_gateway() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());

    // Session 1: OpenAI gpt-6.3-astra
    let sid_oai = SessionId::new();
    let root_oai = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: "gpt-6.3-astra".to_owned(),
            provider: Some("openai".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    store.append(&sid_oai, &root_oai).await.unwrap();

    // Resuming an openai session with a third-party --base-url MUST NOT attach OPENAI_API_KEY
    // or copy ANTHROPIC_API_KEY from base_cfg.
    let cli_third_party = Cli::parse_from([
        "medal",
        "--no-sandbox",
        "--session-dir",
        dir.path().to_str().unwrap(),
        "--base-url",
        "https://third-party.example/v1",
    ]);
    let mut catalog = ModelCatalog::builtin();
    let auth = AuthStore::default();
    let env_lookup = |k: &str| match k {
        "OPENAI_API_KEY" => Some("sk-openai-secret".to_owned()),
        "ANTHROPIC_API_KEY" => Some("sk-anthropic-secret".to_owned()),
        _ => None,
    };
    let base_cfg = resolve_config_with_auth(
        &cli_third_party,
        None,
        None,
        &catalog,
        false,
        &auth,
        env_lookup,
    )
    .unwrap();
    let (resumed_oai, _, _) = apply_startup_resume_settings_with_env(
        &base_cfg,
        cli_third_party.base_url.as_deref(),
        None,
        None,
        &mut catalog,
        &auth,
        sid_oai,
        None,
        false,
        env_lookup,
    )
    .await
    .unwrap();
    assert_eq!(resumed_oai.catalog_entry.provider_id, "openai");
    assert_eq!(
        resumed_oai.base_url.as_deref(),
        Some("https://third-party.example/v1")
    );
    assert!(
        resumed_oai.api_key.is_none(),
        "OPENAI_API_KEY or base_cfg key must never leak to third-party --base-url"
    );
    assert_eq!(resumed_oai.api_key_source, config::ApiKeySource::Missing);

    // Session 2: DeepSeek deepseek-flash resumed against a keyless local gateway
    let sid_ds = SessionId::new();
    let root_ds = SessionEntry::new(
        None,
        2_000,
        EntryPayload::SessionCreated {
            model: "deepseek-flash".to_owned(),
            provider: Some("deepseek".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    store.append(&sid_ds, &root_ds).await.unwrap();

    let cli_local = Cli::parse_from([
        "medal",
        "--no-sandbox",
        "--session-dir",
        dir.path().to_str().unwrap(),
        "--base-url",
        "http://127.0.0.1:11434/v1",
    ]);
    let base_local =
        resolve_config_with_auth(&cli_local, None, None, &catalog, false, &auth, |_| None).unwrap();
    let (resumed_ds, _, _) = apply_startup_resume_settings_with_env(
        &base_local,
        cli_local.base_url.as_deref(),
        None,
        None,
        &mut catalog,
        &auth,
        sid_ds,
        None,
        false,
        |_| None,
    )
    .await
    .unwrap();
    assert_eq!(resumed_ds.catalog_entry.provider_id, "deepseek");
    assert_eq!(resumed_ds.model_id, "deepseek-flash");
    assert_eq!(
        resumed_ds.base_url.as_deref(),
        Some("http://127.0.0.1:11434/v1")
    );
    assert_eq!(
        resumed_ds.api_key_source,
        config::ApiKeySource::KeylessLocalGateway
    );
    assert!(build_provider(&resumed_ds).is_ok());
}

#[tokio::test]
async fn startup_resume_preserves_cli_effort_off_and_file_effort_when_restore_effort_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let store = JsonlSessionStore::new(dir.path());
    let sid = SessionId::new();
    let root = SessionEntry::new(
        None,
        1_000,
        EntryPayload::SessionCreated {
            model: "gpt-6.3-astra".to_owned(),
            provider: Some("openai".to_owned()),
            system_prompt: "sys".to_owned(),
            workspace_root: None,
            thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::Low)),
            policy_mode: None,
        },
    );
    store.append(&sid, &root).await.unwrap();

    let mut catalog = ModelCatalog::builtin();
    let auth = AuthStore::default();
    let env_lookup = |k: &str| (k == "OPENAI_API_KEY").then(|| "sk-oai".to_owned());

    // Case 1: `--resume <id> --effort off` must NOT be overwritten with model default Medium
    let cli_off = Cli::parse_from([
        "medal",
        "--no-sandbox",
        "--session-dir",
        dir.path().to_str().unwrap(),
        "--effort",
        "off",
    ]);
    let base_off =
        resolve_config_with_auth(&cli_off, None, None, &catalog, false, &auth, env_lookup).unwrap();
    assert_eq!(base_off.thinking, ThinkingConfig::disabled());
    let (resumed_off, _, _) = apply_startup_resume_settings_with_env(
        &base_off,
        None,
        None,
        None,
        &mut catalog,
        &auth,
        sid,
        None,
        false,
        env_lookup,
    )
    .await
    .unwrap();
    assert_eq!(resumed_off.model_id, "gpt-6.3-astra");
    assert_eq!(resumed_off.thinking, ThinkingConfig::disabled());

    // Case 2: config.toml `effort = "high"` with `[resume] restore_effort = false` must keep High
    let glob = config::FileConfig {
        effort: Some("high".to_owned()),
        resume: Some(config::ResumeFileConfig {
            restore_effort: Some(false),
            ..config::ResumeFileConfig::default()
        }),
        ..config::FileConfig::default()
    };
    let cli_cfg = Cli::parse_from([
        "medal",
        "--no-sandbox",
        "--session-dir",
        dir.path().to_str().unwrap(),
    ]);
    let base_cfg = resolve_config_with_auth(
        &cli_cfg,
        Some(glob.clone()),
        None,
        &catalog,
        false,
        &auth,
        env_lookup,
    )
    .unwrap();
    assert_eq!(
        base_cfg.thinking,
        ThinkingConfig::adaptive(ReasoningEffort::High)
    );
    let (resumed_cfg, _, _) = apply_startup_resume_settings_with_env(
        &base_cfg,
        None,
        Some(&glob),
        None,
        &mut catalog,
        &auth,
        sid,
        None,
        false,
        env_lookup,
    )
    .await
    .unwrap();
    assert_eq!(resumed_cfg.model_id, "gpt-6.3-astra");
    assert_eq!(
        resumed_cfg.thinking,
        ThinkingConfig::adaptive(ReasoningEffort::High)
    );
}
