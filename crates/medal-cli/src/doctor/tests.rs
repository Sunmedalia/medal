use std::path::PathBuf;

use clap::Parser;
use medal_protocol::SessionId;
use medal_provider::ModelCatalog;
use tempfile::tempdir;

use super::checks::check_sandbox_diagnostic;
use super::*;
use crate::auth::{AuthPermStatus, AuthStore, check_auth_permissions};
use crate::cli::Cli;
use crate::config::{load_toml_file_lenient, resolve_config_with_auth};

#[test]
fn diagnoses_and_repairs_broken_configs_permissions_and_corrupted_sessions() {
    let root = tempdir().unwrap();
    let ws = root.path().join("repo");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join(".medal.toml"), "model = 'claude-sonnet-5-6'\n").unwrap();

    let global_cfg_path = root.path().join("config.toml");
    let auth_path = root.path().join("auth.json");
    let sess_dir = root.path().join("sessions");
    let cache_path = root.path().join("models.dev.json");
    std::fs::create_dir_all(&sess_dir).unwrap();

    // 制造损坏配置、损坏密钥文件、坏缓存与坏会话日志
    std::fs::write(&global_cfg_path, "not valid toml === [").unwrap();
    std::fs::write(&auth_path, "{broken json").unwrap();
    std::fs::write(&cache_path, "bad cache").unwrap();
    let bad_sid = SessionId::new();
    std::fs::write(sess_dir.join(format!("{bad_sid}.jsonl")), "{broken line\n").unwrap();

    let cli = Cli::parse_from([
        "medal",
        "-C",
        ws.to_str().unwrap(),
        "--session-dir",
        sess_dir.to_str().unwrap(),
    ]);
    let mut cfg = resolve_config_with_auth(
        &cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        &AuthStore::default(),
        |_| None,
    )
    .unwrap();
    cfg.medal_home = root.path().to_path_buf();
    cfg.cache_path = cache_path.clone();

    let issues = vec![
        StartupIssue::InvalidGlobalConfig {
            path: global_cfg_path.clone(),
            error: "bad toml".to_owned(),
        },
        StartupIssue::InvalidAuthFile {
            path: auth_path.clone(),
            error: "bad json".to_owned(),
        },
        StartupIssue::CorruptedCatalogCache {
            path: cache_path.clone(),
            error: "bad cache".to_owned(),
        },
    ];

    let checks = collect_diagnostics(&cfg, &auth_path, &global_cfg_path, 0, &issues);
    let trust_check = checks
        .iter()
        .find(|c| c.id == "project_config")
        .expect("project_config check");
    assert_eq!(
        trust_check.repair,
        Some(RepairActionKind::TrustProjectConfig)
    );
    assert!(!trust_check.safe_auto_fix);

    // 批量安全修复损坏项
    for c in &checks {
        if c.safe_auto_fix
            && let Some(action) = &c.repair
        {
            execute_local_repair(action, &cfg, &global_cfg_path, &auth_path).unwrap();
        }
    }

    // 验证修复与备份结果
    let (repaired_cfg, cfg_err) = load_toml_file_lenient(&global_cfg_path);
    assert!(cfg_err.is_none());
    assert!(repaired_cfg.is_some());
    let (_, auth_err) = crate::auth::load_auth_store_lenient(&auth_path);
    assert!(auth_err.is_none());
    assert_eq!(check_auth_permissions(&auth_path), AuthPermStatus::Secure);
    assert!(!cache_path.exists());
    assert!(
        sess_dir
            .join("corrupted")
            .join(format!("{bad_sid}.jsonl"))
            .exists()
    );
    assert!(!sess_dir.join(format!("{bad_sid}.jsonl")).exists());

    let report = format_diagnostics_report(&checks);
    assert!(report.contains("medal doctor diagnostics:"));
    assert!(report.contains("[err]"));
}

#[cfg(unix)]
#[test]
fn repairs_permissive_auth_file_permissions_via_doctor() {
    use std::os::unix::fs::PermissionsExt;

    use crate::auth::save_auth_store;

    let root = tempdir().unwrap();
    let auth_path = root.path().join("auth.json");
    let global_cfg_path = root.path().join("config.toml");
    save_auth_store(&auth_path, &AuthStore::new()).unwrap();
    std::fs::set_permissions(&auth_path, std::fs::Permissions::from_mode(0o644)).unwrap();

    let cli = Cli::parse_from(["medal", "-C", root.path().to_str().unwrap()]);
    let mut cfg = resolve_config_with_auth(
        &cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        &AuthStore::default(),
        |_| None,
    )
    .unwrap();
    cfg.medal_home = root.path().to_path_buf();

    let checks = collect_diagnostics(&cfg, &auth_path, &global_cfg_path, 0, &[]);
    let auth_chk = checks.iter().find(|c| c.id == "auth_file").unwrap();
    assert_eq!(auth_chk.repair, Some(RepairActionKind::FixAuthPermissions));
    assert!(auth_chk.safe_auto_fix);

    execute_local_repair(
        &RepairActionKind::FixAuthPermissions,
        &cfg,
        &global_cfg_path,
        &auth_path,
    )
    .unwrap();
    assert_eq!(check_auth_permissions(&auth_path), AuthPermStatus::Secure);
}

#[test]
fn sandbox_diagnostic_reports_status_and_install_repair_metadata() {
    assert_eq!(
        RepairActionKind::InstallLinuxSandbox.stable_id(),
        "install_linux_sandbox"
    );
    assert_eq!(
        RepairActionKind::InstallLinuxSandbox.button_label(),
        "Install medal-bwrap"
    );

    let ws = tempdir().unwrap();
    let disabled = check_sandbox_diagnostic(false, ws.path());
    assert_eq!(disabled.id, "os_sandbox");
    assert!(matches!(
        disabled.severity,
        DiagnosticSeverity::Warn | DiagnosticSeverity::Error
    ));

    let enabled = check_sandbox_diagnostic(true, ws.path());
    assert_eq!(enabled.id, "os_sandbox");

    // Verify all SeatbeltHealth variants map to clear diagnostics
    let ready = classify_macos_seatbelt_health(
        &medal_sandbox::SeatbeltHealth::Ready {
            binary: PathBuf::from("/usr/bin/sandbox-exec"),
        },
        true,
    );
    assert_eq!(ready.severity, DiagnosticSeverity::Ok);
    assert!(ready.summary.contains("verified ready"));

    let missing = classify_macos_seatbelt_health(&medal_sandbox::SeatbeltHealth::Missing, true);
    assert_eq!(missing.severity, DiagnosticSeverity::Error);
    assert!(missing.summary.contains("missing"));

    let nested = classify_macos_seatbelt_health(
        &medal_sandbox::SeatbeltHealth::NestedOrRestricted {
            binary: PathBuf::from("/usr/bin/sandbox-exec"),
            stderr: "sandbox_apply: Operation not permitted".to_owned(),
        },
        true,
    );
    assert_eq!(nested.severity, DiagnosticSeverity::Error);
    assert!(nested.summary.contains("nested or restricted"));
    assert!(nested.detail.contains("Operation not permitted"));

    let failed = classify_macos_seatbelt_health(
        &medal_sandbox::SeatbeltHealth::ExecutionFailed {
            detail: "spawn failed".to_owned(),
        },
        false,
    );
    assert_eq!(failed.severity, DiagnosticSeverity::Warn);
    assert!(failed.summary.contains("probe failed"));
}

#[tokio::test]
async fn collect_diagnostics_async_offloads_to_blocking_pool_and_surfaces_config_warnings() {
    let root = tempdir().unwrap();
    let cli = Cli::parse_from(["medal", "-C", root.path().to_str().unwrap()]);
    let mut cfg = resolve_config_with_auth(
        &cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        &AuthStore::default(),
        |_| None,
    )
    .unwrap();
    cfg.medal_home = root.path().to_path_buf();
    cfg.config_warnings = vec!["unknown key 'max_turns' in config.toml".to_owned()];

    let checks = collect_diagnostics_async(
        cfg,
        root.path().join("auth.json"),
        root.path().join("config.toml"),
        0,
        Vec::new(),
    )
    .await;
    let warn = checks
        .iter()
        .find(|c| c.id == "config_warnings")
        .expect("config_warnings diagnostic");
    assert_eq!(warn.severity, DiagnosticSeverity::Warn);
    assert!(warn.detail.contains("max_turns"));
}
