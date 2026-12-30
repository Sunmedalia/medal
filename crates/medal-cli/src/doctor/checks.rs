use std::path::{Path, PathBuf};

use medal_protocol::{SessionEntry, SessionId};
use medal_provider::ModelCatalog;

use crate::auth::{AuthPermStatus, check_auth_permissions};
use crate::config::{ApiKeySource, ResolvedConfig, load_toml_file_lenient};

use super::{DiagnosticCheck, DiagnosticSeverity, RepairActionKind, StartupIssue};

fn sandbox_check(
    severity: DiagnosticSeverity,
    summary: String,
    detail: String,
    repair: Option<RepairActionKind>,
) -> DiagnosticCheck {
    DiagnosticCheck {
        id: "os_sandbox".to_owned(),
        title: "os sandbox".to_owned(),
        severity,
        summary,
        detail,
        repair,
        safe_auto_fix: false,
    }
}

pub(super) fn check_sandbox_diagnostic(enabled: bool, workspace_root: &Path) -> DiagnosticCheck {
    match std::env::consts::OS {
        "macos" => check_macos_sandbox_diagnostic(enabled, workspace_root),
        "linux" => check_linux_sandbox_diagnostic(enabled),
        other => sandbox_check(
            if enabled {
                DiagnosticSeverity::Error
            } else {
                DiagnosticSeverity::Warn
            },
            if enabled {
                format!("unsupported platform '{other}'")
            } else {
                "disabled (--no-sandbox / config)".to_owned()
            },
            "No OS sandbox backend for this platform.".to_owned(),
            None,
        ),
    }
}

fn check_macos_sandbox_diagnostic(enabled: bool, workspace_root: &Path) -> DiagnosticCheck {
    #[cfg(target_os = "macos")]
    {
        let health = medal_sandbox::probe_seatbelt_health(workspace_root);
        classify_macos_seatbelt_health(&health, enabled)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = workspace_root;
        classify_macos_seatbelt_health(
            &medal_sandbox::SeatbeltHealth::ExecutionFailed {
                detail: "Seatbelt is only supported on macOS".to_owned(),
            },
            enabled,
        )
    }
}

/// 将 macOS Seatbelt 活体探测结果映射为结构化诊断条目（跨平台纯函数，便于单元测试覆盖全部变体）。
pub fn classify_macos_seatbelt_health(
    health: &medal_sandbox::SeatbeltHealth,
    enabled: bool,
) -> DiagnosticCheck {
    let failure_sev = if enabled {
        DiagnosticSeverity::Error
    } else {
        DiagnosticSeverity::Warn
    };
    match health {
        medal_sandbox::SeatbeltHealth::Ready { binary } if enabled => sandbox_check(
            DiagnosticSeverity::Ok,
            format!("macOS Seatbelt ({}, verified ready)", binary.display()),
            "Built-in macOS Seatbelt process sandbox verified ready; no extra download required."
                .to_owned(),
            None,
        ),
        medal_sandbox::SeatbeltHealth::Ready { binary } => sandbox_check(
            DiagnosticSeverity::Warn,
            format!(
                "disabled (--no-sandbox / config); built-in Seatbelt ready ({})",
                binary.display()
            ),
            "OS process isolation is turned off; WorkspacePathGuard remains active. Built-in /usr/bin/sandbox-exec verified ready; enable sandbox in /settings.".to_owned(),
            None,
        ),
        medal_sandbox::SeatbeltHealth::Missing => sandbox_check(
            failure_sev,
            "/usr/bin/sandbox-exec missing".to_owned(),
            "Seatbelt binary missing; pass --no-sandbox only if workspace is trusted.".to_owned(),
            None,
        ),
        medal_sandbox::SeatbeltHealth::NestedOrRestricted { binary, stderr } => sandbox_check(
            failure_sev,
            format!(
                "macOS Seatbelt nested or restricted ({})",
                binary.display()
            ),
            format!(
                "{stderr}. Nested sandboxes or restricted environments cannot apply Seatbelt profiles; run outside the outer sandbox or pass --no-sandbox only for trusted workspaces."
            ),
            None,
        ),
        medal_sandbox::SeatbeltHealth::ExecutionFailed { detail } => sandbox_check(
            failure_sev,
            "macOS Seatbelt probe failed".to_owned(),
            format!(
                "{detail}. Pass --no-sandbox only for trusted workspaces."
            ),
            None,
        ),
    }
}

fn check_linux_sandbox_diagnostic(enabled: bool) -> DiagnosticCheck {
    let can_install_hosted = matches!(std::env::consts::ARCH, "x86_64" | "aarch64");
    let install_repair = can_install_hosted.then_some(RepairActionKind::InstallLinuxSandbox);
    let failure_sev = if enabled {
        DiagnosticSeverity::Error
    } else {
        DiagnosticSeverity::Warn
    };

    match medal_sandbox::resolve_bwrap_binary() {
        Ok(Some(resolved)) => linux_sandbox_health_diagnostic(&resolved, enabled, install_repair),
        Ok(None) => sandbox_check(
            failure_sev,
            if enabled {
                "bwrap / medal-bwrap not found".to_owned()
            } else {
                "disabled (--no-sandbox / config); bwrap not installed".to_owned()
            },
            if can_install_hosted {
                format!(
                    "Run 'medal sandbox install' (no apt/sudo required), install system bubblewrap, set {}, or pass --no-sandbox only for trusted workspaces.",
                    medal_sandbox::BWRAP_PATH_ENV
                )
            } else {
                format!(
                    "Install system bubblewrap (bwrap), set {}, or pass --no-sandbox only for trusted workspaces.",
                    medal_sandbox::BWRAP_PATH_ENV
                )
            },
            install_repair,
        ),
        Err(err) => sandbox_check(
            failure_sev,
            format!("invalid {} ({err})", medal_sandbox::BWRAP_PATH_ENV),
            format!(
                "Fix or unset {}, or run 'medal sandbox install'.",
                medal_sandbox::BWRAP_PATH_ENV
            ),
            install_repair,
        ),
    }
}

fn linux_sandbox_health_diagnostic(
    resolved: &medal_sandbox::ResolvedBwrap,
    enabled: bool,
    install_repair: Option<RepairActionKind>,
) -> DiagnosticCheck {
    let failure_sev = if enabled {
        DiagnosticSeverity::Error
    } else {
        DiagnosticSeverity::Warn
    };
    match medal_sandbox::probe_bwrap_health(resolved) {
        medal_sandbox::BwrapHealth::Ready { version, .. } if enabled => sandbox_check(
            DiagnosticSeverity::Ok,
            format!(
                "Linux Bubblewrap ({} · {})",
                resolved.path.display(),
                resolved.source.label()
            ),
            version.map_or_else(
                || "Bubblewrap sandbox verified ready.".to_owned(),
                |ver| format!("{ver} verified ready."),
            ),
            None,
        ),
        medal_sandbox::BwrapHealth::Ready { .. } => sandbox_check(
            DiagnosticSeverity::Warn,
            format!(
                "disabled (--no-sandbox / config); {} ready at {}",
                resolved.source.label(),
                resolved.path.display()
            ),
            "OS process isolation is turned off; WorkspacePathGuard remains active. Enable sandbox in /settings.".to_owned(),
            None,
        ),
        medal_sandbox::BwrapHealth::UsernsRestricted {
            stderr,
            apparmor_restricted,
            ..
        } => {
            let hint = if apparmor_restricted
                && resolved.source != medal_sandbox::BwrapSource::System
            {
                "Ubuntu AppArmor restricts unprivileged user namespaces for binaries outside /usr/bin/bwrap; install distro bubblewrap or add an AppArmor profile for medal-bwrap."
            } else {
                "Kernel restricts unprivileged user namespaces; allow userns or pass --no-sandbox only for trusted workspaces."
            };
            sandbox_check(
                failure_sev,
                format!(
                    "userns restricted for {} ({})",
                    resolved.path.display(),
                    resolved.source.label()
                ),
                format!("{stderr}. {hint}"),
                None,
            )
        }
        medal_sandbox::BwrapHealth::ExecutionFailed { detail, .. } => sandbox_check(
            failure_sev,
            format!(
                "{} probe failed ({})",
                resolved.path.display(),
                resolved.source.label()
            ),
            format!(
                "{detail}. Run 'medal sandbox install --force' or pass --no-sandbox only for trusted workspaces."
            ),
            install_repair,
        ),
    }
}

pub(super) fn check_global_config_diagnostic(
    global_config_path: &Path,
    startup_issues: &[StartupIssue],
) -> DiagnosticCheck {
    if let Some(StartupIssue::InvalidGlobalConfig { path, error }) = startup_issues
        .iter()
        .find(|i| matches!(i, StartupIssue::InvalidGlobalConfig { .. }))
    {
        return DiagnosticCheck {
            id: "global_config".to_owned(),
            title: "global config".to_owned(),
            severity: DiagnosticSeverity::Error,
            summary: format!("invalid TOML in {}", path.display()),
            detail: format!("{error}. Repair backs up the broken file and writes defaults."),
            repair: Some(RepairActionKind::RepairGlobalConfig),
            safe_auto_fix: true,
        };
    }

    if !global_config_path.exists() {
        return DiagnosticCheck {
            id: "global_config".to_owned(),
            title: "global config".to_owned(),
            severity: DiagnosticSeverity::Info,
            summary: format!("not created yet ({})", global_config_path.display()),
            detail:
                "Initialize ~/.medal/config.toml with starter defaults or configure via /settings."
                    .to_owned(),
            repair: Some(RepairActionKind::InitGlobalConfig),
            safe_auto_fix: false,
        };
    }

    let (_, parse_err) = load_toml_file_lenient(global_config_path);
    if let Some(err) = parse_err {
        return DiagnosticCheck {
            id: "global_config".to_owned(),
            title: "global config".to_owned(),
            severity: DiagnosticSeverity::Error,
            summary: format!("invalid TOML in {}", global_config_path.display()),
            detail: err,
            repair: Some(RepairActionKind::RepairGlobalConfig),
            safe_auto_fix: true,
        };
    }

    DiagnosticCheck {
        id: "global_config".to_owned(),
        title: "global config".to_owned(),
        severity: DiagnosticSeverity::Ok,
        summary: format!("{}", global_config_path.display()),
        detail: "Global config.toml parsed cleanly.".to_owned(),
        repair: None,
        safe_auto_fix: false,
    }
}

pub(super) fn check_auth_file_diagnostic(
    auth_path: &Path,
    startup_issues: &[StartupIssue],
) -> DiagnosticCheck {
    if let Some(StartupIssue::InvalidAuthFile { path, error }) = startup_issues
        .iter()
        .find(|i| matches!(i, StartupIssue::InvalidAuthFile { .. }))
    {
        return DiagnosticCheck {
            id: "auth_file".to_owned(),
            title: "auth store".to_owned(),
            severity: DiagnosticSeverity::Error,
            summary: format!("corrupted JSON in {}", path.display()),
            detail: format!(
                "{error}. Repair backs up the file and creates a clean 0600 auth.json."
            ),
            repair: Some(RepairActionKind::RepairAuthFile),
            safe_auto_fix: true,
        };
    }

    let (_, load_err) = crate::auth::load_auth_store_lenient(auth_path);
    if let Some(err) = load_err {
        return DiagnosticCheck {
            id: "auth_file".to_owned(),
            title: "auth store".to_owned(),
            severity: DiagnosticSeverity::Error,
            summary: format!("corrupted JSON in {}", auth_path.display()),
            detail: err,
            repair: Some(RepairActionKind::RepairAuthFile),
            safe_auto_fix: true,
        };
    }

    match check_auth_permissions(auth_path) {
        AuthPermStatus::Missing => DiagnosticCheck {
            id: "auth_file".to_owned(),
            title: "auth store".to_owned(),
            severity: DiagnosticSeverity::Info,
            summary: format!("not created yet ({})", auth_path.display()),
            detail: "Created automatically with 0600 permissions when you save a key via /login."
                .to_owned(),
            repair: None,
            safe_auto_fix: false,
        },
        AuthPermStatus::TooPermissive(mode) => DiagnosticCheck {
            id: "auth_file".to_owned(),
            title: "auth store".to_owned(),
            severity: DiagnosticSeverity::Warn,
            summary: format!(
                "{} has permissive mode {:04o} (expected 0600)",
                auth_path.display(),
                mode
            ),
            detail: "API key store should only be readable/writable by the owner (0600)."
                .to_owned(),
            repair: Some(RepairActionKind::FixAuthPermissions),
            safe_auto_fix: true,
        },
        AuthPermStatus::Secure => DiagnosticCheck {
            id: "auth_file".to_owned(),
            title: "auth store".to_owned(),
            severity: DiagnosticSeverity::Ok,
            summary: format!("{} (mode 0600)", auth_path.display()),
            detail: "Credential file is valid JSON with private owner-only permissions.".to_owned(),
            repair: None,
            safe_auto_fix: false,
        },
    }
}

pub(super) fn check_credentials_diagnostic(cfg: &ResolvedConfig) -> DiagnosticCheck {
    let provider_id = cfg.catalog_entry.provider_id.clone();
    match &cfg.api_key_source {
        ApiKeySource::AuthFile { masked, .. } => DiagnosticCheck {
            id: "credentials".to_owned(),
            title: "credentials".to_owned(),
            severity: DiagnosticSeverity::Ok,
            summary: format!(
                "API key loaded for {provider_id} ({:?}) via auth.json ({masked})",
                cfg.catalog_entry.protocol
            ),
            detail: "Key loaded from ~/.medal/auth.json (overrides environment variables)."
                .to_owned(),
            repair: Some(RepairActionKind::ConfigureCredentials { provider_id }),
            safe_auto_fix: false,
        },
        ApiKeySource::EnvVar { var_name, masked } => DiagnosticCheck {
            id: "credentials".to_owned(),
            title: "credentials".to_owned(),
            severity: DiagnosticSeverity::Ok,
            summary: format!(
                "API key loaded for {provider_id} ({:?}) via {var_name} ({masked})",
                cfg.catalog_entry.protocol
            ),
            detail: format!("Key loaded from environment variable {var_name}."),
            repair: Some(RepairActionKind::ConfigureCredentials { provider_id }),
            safe_auto_fix: false,
        },
        ApiKeySource::KeylessLocalGateway => DiagnosticCheck {
            id: "credentials".to_owned(),
            title: "credentials".to_owned(),
            severity: DiagnosticSeverity::Warn,
            summary: format!(
                "no API key configured (ok for keyless gateway at {})",
                cfg.base_url.as_deref().unwrap_or("")
            ),
            detail:
                "Using custom/local gateway without an API key; add one via /login if required."
                    .to_owned(),
            repair: Some(RepairActionKind::ConfigureCredentials { provider_id }),
            safe_auto_fix: false,
        },
        ApiKeySource::Missing => DiagnosticCheck {
            id: "credentials".to_owned(),
            title: "credentials".to_owned(),
            severity: DiagnosticSeverity::Warn,
            summary: format!("missing API key for provider '{provider_id}'"),
            detail: format!(
                "Run /login (or set {}) to configure credentials for '{provider_id}'.",
                crate::auth::env_var_for_provider(&provider_id)
            ),
            repair: Some(RepairActionKind::ConfigureCredentials { provider_id }),
            safe_auto_fix: false,
        },
    }
}

pub(super) fn check_catalog_cache_diagnostic(
    cache_path: &Path,
    startup_issues: &[StartupIssue],
) -> DiagnosticCheck {
    if let Some(StartupIssue::CorruptedCatalogCache { error, .. }) = startup_issues
        .iter()
        .find(|i| matches!(i, StartupIssue::CorruptedCatalogCache { .. }))
    {
        return DiagnosticCheck {
            id: "catalog_cache".to_owned(),
            title: "catalog cache".to_owned(),
            severity: DiagnosticSeverity::Warn,
            summary: format!("corrupted cache at {}", cache_path.display()),
            detail: format!("{error}. Remove bad cache or sync a fresh copy from models.dev."),
            repair: Some(RepairActionKind::RemoveCorruptedCache),
            safe_auto_fix: true,
        };
    }

    if cache_path.is_file() {
        let valid = std::fs::read_to_string(cache_path)
            .ok()
            .and_then(|raw| ModelCatalog::from_models_dev_json(&raw).ok());
        if valid.is_some() {
            DiagnosticCheck {
                id: "catalog_cache".to_owned(),
                title: "catalog cache".to_owned(),
                severity: DiagnosticSeverity::Ok,
                summary: format!("{}", cache_path.display()),
                detail: "Cached models.dev catalog is valid JSON. Run /models sync to refresh."
                    .to_owned(),
                repair: Some(RepairActionKind::SyncCatalogCache),
                safe_auto_fix: false,
            }
        } else {
            DiagnosticCheck {
                id: "catalog_cache".to_owned(),
                title: "catalog cache".to_owned(),
                severity: DiagnosticSeverity::Warn,
                summary: format!("corrupted JSON in {}", cache_path.display()),
                detail: "Currently falling back to built-in model catalog; remove corrupted file or resync.".to_owned(),
                repair: Some(RepairActionKind::RemoveCorruptedCache),
                safe_auto_fix: true,
            }
        }
    } else {
        DiagnosticCheck {
            id: "catalog_cache".to_owned(),
            title: "catalog cache".to_owned(),
            severity: DiagnosticSeverity::Info,
            summary: format!(
                "not cached locally (run 'medal models sync' to update {})",
                cache_path.display()
            ),
            detail:
                "Using built-in 2026 flagship model presets; sync models.dev for community models."
                    .to_owned(),
            repair: Some(RepairActionKind::SyncCatalogCache),
            safe_auto_fix: false,
        }
    }
}

pub(super) fn check_session_store_diagnostic(cfg: &ResolvedConfig) -> DiagnosticCheck {
    if cfg.ephemeral {
        return DiagnosticCheck {
            id: "session_store".to_owned(),
            title: "session store".to_owned(),
            severity: DiagnosticSeverity::Ok,
            summary: "ephemeral in-memory mode".to_owned(),
            detail: "Sessions are not persisted to disk under --ephemeral.".to_owned(),
            repair: None,
            safe_auto_fix: false,
        };
    }

    let logs_dir = cfg.medal_home.join("logs");
    if cfg.session_dir.exists() {
        let writable = check_dir_writable(&cfg.session_dir);
        let logs_missing = !logs_dir.exists();
        if writable && !logs_missing {
            DiagnosticCheck {
                id: "session_store".to_owned(),
                title: "session store".to_owned(),
                severity: DiagnosticSeverity::Ok,
                summary: format!("{} (writable=true)", cfg.session_dir.display()),
                detail: "Session and TUI log directories exist and are writable.".to_owned(),
                repair: None,
                safe_auto_fix: false,
            }
        } else {
            DiagnosticCheck {
                id: "session_store".to_owned(),
                title: "session store".to_owned(),
                severity: if writable {
                    DiagnosticSeverity::Info
                } else {
                    DiagnosticSeverity::Error
                },
                summary: format!(
                    "{} (writable={}, logs_dir={})",
                    cfg.session_dir.display(),
                    writable,
                    !logs_missing
                ),
                detail:
                    "Ensure ~/.medal/sessions and ~/.medal/logs directories exist and are writable."
                        .to_owned(),
                repair: Some(RepairActionKind::EnsureMedalDirs),
                safe_auto_fix: true,
            }
        }
    } else {
        DiagnosticCheck {
            id: "session_store".to_owned(),
            title: "session store".to_owned(),
            severity: DiagnosticSeverity::Info,
            summary: format!(
                "{} (will be created on first session)",
                cfg.session_dir.display()
            ),
            detail: "Create session and log directories now if desired.".to_owned(),
            repair: Some(RepairActionKind::EnsureMedalDirs),
            safe_auto_fix: true,
        }
    }
}

pub(super) fn check_corrupted_sessions_diagnostic(session_dir: &Path) -> Option<DiagnosticCheck> {
    let broken = find_corrupted_session_files(session_dir);
    if broken.is_empty() {
        return None;
    }
    let count = broken.len();
    let names: Vec<String> = broken
        .iter()
        .take(3)
        .filter_map(|p| p.file_name().and_then(|n| n.to_str()).map(str::to_owned))
        .collect();
    Some(DiagnosticCheck {
        id: "corrupted_sessions".to_owned(),
        title: "session logs".to_owned(),
        severity: DiagnosticSeverity::Warn,
        summary: format!("{count} corrupted .jsonl session log(s) detected"),
        detail: format!(
            "Files ({}) fail JSONL parsing; quarantine moves them to sessions/corrupted/ without deleting data.",
            names.join(", ")
        ),
        repair: Some(RepairActionKind::QuarantineCorruptedSessions { count }),
        safe_auto_fix: true,
    })
}

pub(super) fn check_project_config_diagnostic(cfg: &ResolvedConfig) -> DiagnosticCheck {
    let proj_toml = cfg.workspace_root.join(".medal.toml");
    if cfg.explicit_config_path.is_some() {
        return DiagnosticCheck {
            id: "project_config".to_owned(),
            title: "project .medal.toml".to_owned(),
            severity: DiagnosticSeverity::Info,
            summary: "ignored with --config".to_owned(),
            detail: "Only the explicitly selected configuration file is active.".to_owned(),
            repair: None,
            safe_auto_fix: false,
        };
    }
    if !proj_toml.is_file() {
        return DiagnosticCheck {
            id: "project_config".to_owned(),
            title: "project .medal.toml".to_owned(),
            severity: DiagnosticSeverity::Info,
            summary: "absent".to_owned(),
            detail: "No workspace .medal.toml override file present.".to_owned(),
            repair: None,
            safe_auto_fix: false,
        };
    }

    let (_, parse_err) = load_toml_file_lenient(&proj_toml);
    if let Some(err) = parse_err {
        return DiagnosticCheck {
            id: "project_config".to_owned(),
            title: "project .medal.toml".to_owned(),
            severity: DiagnosticSeverity::Warn,
            summary: "present but contains invalid TOML".to_owned(),
            detail: err,
            repair: None,
            safe_auto_fix: false,
        };
    }

    if cfg.trust_project_config {
        DiagnosticCheck {
            id: "project_config".to_owned(),
            title: "project .medal.toml".to_owned(),
            severity: DiagnosticSeverity::Ok,
            summary: "present and TRUSTED".to_owned(),
            detail:
                "Project settings and project custom command overrides are active for this session."
                    .to_owned(),
            repair: None,
            safe_auto_fix: false,
        }
    } else {
        DiagnosticCheck {
            id: "project_config".to_owned(),
            title: "project .medal.toml".to_owned(),
            severity: DiagnosticSeverity::Info,
            summary: "present (ignored unless --trust-project-config)".to_owned(),
            detail: "Explicitly trust for this session only after reviewing .medal.toml contents."
                .to_owned(),
            repair: Some(RepairActionKind::TrustProjectConfig),
            safe_auto_fix: false,
        }
    }
}

pub(super) fn find_corrupted_session_files(session_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(session_dir) else {
        return Vec::new();
    };
    let mut broken = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let valid_stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|stem| stem.parse::<SessionId>().is_ok());
        if !valid_stem {
            broken.push(path);
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            broken.push(path);
            continue;
        };
        let mut has_entry = false;
        let mut line_corrupt = false;
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            has_entry = true;
            if serde_json::from_str::<SessionEntry>(trimmed).is_err() {
                line_corrupt = true;
                break;
            }
        }
        if !has_entry || line_corrupt {
            broken.push(path);
        }
    }
    broken.sort();
    broken
}

fn check_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".medal-write-probe-{}", std::process::id()));
    if std::fs::File::create_new(&probe).is_ok() {
        let _ = std::fs::remove_file(&probe);
        true
    } else {
        false
    }
}
