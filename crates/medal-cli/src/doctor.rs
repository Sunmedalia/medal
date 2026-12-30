//! 结构化环境健康诊断与一键本地修复引擎（同时驱动 `medal doctor` 与 TUI `/doctor` 修复面板）。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use medal_protocol::{SessionEntry, SessionId};
use medal_provider::ModelCatalog;

use crate::auth::{
    AuthPermStatus, AuthStore, check_auth_permissions, repair_auth_permissions, save_auth_store,
};
use crate::commands::builtin::current_git_branch;
use crate::config::{
    ApiKeySource, ResolvedConfig, default_starter_config, load_toml_file_lenient, save_toml_file,
};
use crate::error::CliError;

/// 启动期宽松加载阶段捕获的可修复配置文件或缓存问题。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupIssue {
    /// 全局 `~/.medal/config.toml` 解析或读取失败。
    InvalidGlobalConfig {
        /// 出错文件路径。
        path: PathBuf,
        /// 解析或读取错误详情。
        error: String,
    },
    /// 全局 `~/.medal/auth.json` 解析或读取失败。
    InvalidAuthFile {
        /// 出错文件路径。
        path: PathBuf,
        /// 解析或读取错误详情。
        error: String,
    },
    /// 本地 `~/.medal/cache/models.dev.json` 损坏。
    CorruptedCatalogCache {
        /// 缓存文件路径。
        path: PathBuf,
        /// 解析错误详情。
        error: String,
    },
}

/// 诊断条目的严重等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticSeverity {
    /// 正常通过。
    Ok,
    /// 一般提示信息。
    Info,
    /// 非致命告警（建议优化或修复）。
    Warn,
    /// 严重错误（影响可用性或安全边界）。
    Error,
}

impl DiagnosticSeverity {
    /// 返回 CLI 文本报告兼容前缀标签。
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "err",
        }
    }
}

/// 诊断项关联的一键修复操作类型。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepairActionKind {
    /// 创建默认 `~/.medal/config.toml`。
    InitGlobalConfig,
    /// 备份损坏的 `config.toml` 并写入干净默认配置。
    RepairGlobalConfig,
    /// 备份损坏的 `auth.json` 并重建 `0600` 空凭据文件。
    RepairAuthFile,
    /// 将 `auth.json` 权限收紧为 Unix `0600`。
    FixAuthPermissions,
    /// 跳转 `/login` 配置指定提供商密钥。
    ConfigureCredentials {
        /// 目标提供商标识。
        provider_id: String,
    },
    /// 从 `models.dev` 同步模型目录缓存。
    SyncCatalogCache,
    /// 删除损坏的 `models.dev.json` 缓存以干净回退内置目录。
    RemoveCorruptedCache,
    /// 创建缺失的 `sessions` / `logs` 目录。
    EnsureMedalDirs,
    /// 将损坏的会话 `.jsonl` 隔离移入 `sessions/corrupted/`。
    QuarantineCorruptedSessions {
        /// 扫描到的损坏会话文件数。
        count: usize,
    },
    /// 本次会话显式信任工作区 `.medal.toml`（需用户手动触发，绝不自动批量执行）。
    TrustProjectConfig,
    /// 重新扫描项目记忆与自定义命令。
    ReloadMemory,
    /// 在 Linux `x86_64` 上下载并安装仓库托管的静态 `medal-bwrap` 沙箱。
    InstallLinuxSandbox,
}

impl RepairActionKind {
    /// 返回稳定字符串 ID（用于与纯状态机 `medal-tui` 对话）。
    pub fn stable_id(&self) -> String {
        match self {
            Self::InitGlobalConfig => "init_global_config".to_owned(),
            Self::RepairGlobalConfig => "repair_global_config".to_owned(),
            Self::RepairAuthFile => "repair_auth_file".to_owned(),
            Self::FixAuthPermissions => "fix_auth_permissions".to_owned(),
            Self::ConfigureCredentials { provider_id } => {
                format!("configure_credentials:{provider_id}")
            }
            Self::SyncCatalogCache => "sync_catalog_cache".to_owned(),
            Self::RemoveCorruptedCache => "remove_corrupted_cache".to_owned(),
            Self::EnsureMedalDirs => "ensure_medal_dirs".to_owned(),
            Self::QuarantineCorruptedSessions { .. } => "quarantine_corrupted_sessions".to_owned(),
            Self::TrustProjectConfig => "trust_project_config".to_owned(),
            Self::ReloadMemory => "reload_memory".to_owned(),
            Self::InstallLinuxSandbox => "install_linux_sandbox".to_owned(),
        }
    }

    /// 返回面向按钮的简短动作名称。
    pub fn button_label(&self) -> String {
        match self {
            Self::InitGlobalConfig => "Create config.toml".to_owned(),
            Self::RepairGlobalConfig => "Backup & repair config".to_owned(),
            Self::RepairAuthFile => "Backup & rebuild auth".to_owned(),
            Self::FixAuthPermissions => "Chmod 0600".to_owned(),
            Self::ConfigureCredentials { provider_id } => format!("Configure {provider_id}"),
            Self::SyncCatalogCache => "Sync models.dev".to_owned(),
            Self::RemoveCorruptedCache => "Remove bad cache".to_owned(),
            Self::EnsureMedalDirs => "Create directories".to_owned(),
            Self::QuarantineCorruptedSessions { count } => {
                format!("Quarantine {count} bad file(s)")
            }
            Self::TrustProjectConfig => "Trust for session".to_owned(),
            Self::ReloadMemory => "Reload memory".to_owned(),
            Self::InstallLinuxSandbox => "Install medal-bwrap".to_owned(),
        }
    }
}

/// 单条环境健康检查结果及可选修复建议。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiagnosticCheck {
    /// 稳定检查项 ID。
    pub id: String,
    /// 简短类别名。
    pub title: String,
    /// 检查严重级别。
    pub severity: DiagnosticSeverity,
    /// 单行摘要。
    pub summary: String,
    /// 详细说明与建议操作指引。
    pub detail: String,
    /// 可选关联的一键修复操作。
    pub repair: Option<RepairActionKind>,
    /// 是否允许被 `/doctor fix` 或 `[a] Fix all` 自动批量执行。
    pub safe_auto_fix: bool,
}

/// 扫描当前运行环境、凭据、沙箱、缓存、会话存储与工作区状态，生成完整诊断项列表。
#[allow(clippy::too_many_lines)]
pub fn collect_diagnostics(
    cfg: &ResolvedConfig,
    auth_path: &Path,
    global_config_path: &Path,
    custom_command_count: usize,
    startup_issues: &[StartupIssue],
) -> Vec<DiagnosticCheck> {
    let mut checks = Vec::new();

    // 1. Platform
    checks.push(DiagnosticCheck {
        id: "platform".to_owned(),
        title: "platform".to_owned(),
        severity: DiagnosticSeverity::Ok,
        summary: format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH),
        detail: format!("medal v{} runtime host", env!("CARGO_PKG_VERSION")),
        repair: None,
        safe_auto_fix: false,
    });

    // 2. OS Sandbox
    checks.push(check_sandbox_diagnostic(
        cfg.sandbox_enabled,
        &cfg.workspace_root,
    ));

    // HOME 缺失时，不能将工作目录下的 .medal 当成用户级配置或自动修复它。
    if global_config_path.is_absolute() && auth_path.is_absolute() {
        // 3. Global config.toml
        checks.push(check_global_config_diagnostic(
            global_config_path,
            startup_issues,
        ));

        // 4. Auth file (~/.medal/auth.json)
        checks.push(check_auth_file_diagnostic(auth_path, startup_issues));
    } else {
        checks.push(DiagnosticCheck {
            id: "medal_home".to_owned(),
            title: "user config and credentials".to_owned(),
            severity: DiagnosticSeverity::Warn,
            summary: "disabled because HOME is missing or relative".to_owned(),
            detail: "Set HOME to an absolute directory to use global config and auth.json."
                .to_owned(),
            repair: None,
            safe_auto_fix: false,
        });
    }

    // 4b. Unknown/suspicious config.toml keys
    if !cfg.config_warnings.is_empty() {
        checks.push(DiagnosticCheck {
            id: "config_warnings".to_owned(),
            title: "config warnings".to_owned(),
            severity: DiagnosticSeverity::Warn,
            summary: format!(
                "{} unknown config key(s) detected",
                cfg.config_warnings.len()
            ),
            detail: cfg.config_warnings.join("; "),
            repair: None,
            safe_auto_fix: false,
        });
    }

    // 5. Active model credentials
    checks.push(check_credentials_diagnostic(cfg));

    // 6. Catalog cache (~/.medal/cache/models.dev.json)
    checks.push(check_catalog_cache_diagnostic(
        &cfg.cache_path,
        startup_issues,
    ));

    // 7. Session store & directories
    checks.push(check_session_store_diagnostic(cfg));

    // 8. Corrupted JSONL scan
    if !cfg.ephemeral
        && let Some(corrupt_check) = check_corrupted_sessions_diagnostic(&cfg.session_dir)
    {
        checks.push(corrupt_check);
    }

    // 9. Git workspace
    let (git_sev, git_summary, git_detail) = match current_git_branch(&cfg.workspace_root) {
        Some(branch) => (
            DiagnosticSeverity::Ok,
            format!("branch '{branch}'"),
            format!(
                "Workspace '{}' is a clean git repo check",
                cfg.workspace_root.display()
            ),
        ),
        None => (
            DiagnosticSeverity::Info,
            "not inside a git repository or git unavailable".to_owned(),
            "Git-backed /diff and /review require a git repository.".to_owned(),
        ),
    };
    checks.push(DiagnosticCheck {
        id: "git_workspace".to_owned(),
        title: "git workspace".to_owned(),
        severity: git_sev,
        summary: git_summary,
        detail: git_detail,
        repair: None,
        safe_auto_fix: false,
    });

    // 10. Project .medal.toml
    checks.push(check_project_config_diagnostic(cfg));

    // 11. Memory & custom commands
    checks.push(DiagnosticCheck {
        id: "memory_commands".to_owned(),
        title: "memory & cmds".to_owned(),
        severity: DiagnosticSeverity::Info,
        summary: format!(
            "memory files: {} | custom commands: {custom_command_count}",
            cfg.memory_files.len()
        ),
        detail: "Discovers ~/.medal/{MEDAL,AGENTS}.md and workspace instruction files; run /memory reload to rescan.".to_owned(),
        repair: Some(RepairActionKind::ReloadMemory),
        safe_auto_fix: false,
    });

    checks
}

/// 在后台阻塞线程池（`tokio::task::spawn_blocking`）中异步执行完整健康诊断，
/// 避免全量会话 JSONL 校验、OS 沙箱活体探测与 Git 子进程阻塞 Tokio 运行时。
pub async fn collect_diagnostics_async(
    cfg: ResolvedConfig,
    auth_path: PathBuf,
    global_config_path: PathBuf,
    custom_command_count: usize,
    startup_issues: Vec<StartupIssue>,
) -> Vec<DiagnosticCheck> {
    tokio::task::spawn_blocking(move || {
        collect_diagnostics(
            &cfg,
            &auth_path,
            &global_config_path,
            custom_command_count,
            &startup_issues,
        )
    })
    .await
    .unwrap_or_else(|err| {
        vec![DiagnosticCheck {
            id: "doctor_internal".to_owned(),
            title: "doctor runner".to_owned(),
            severity: DiagnosticSeverity::Error,
            summary: format!("diagnostics task failed: {err}"),
            detail: "Background diagnostic worker panicked or was cancelled.".to_owned(),
            repair: None,
            safe_auto_fix: false,
        }]
    })
}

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

fn check_sandbox_diagnostic(enabled: bool, workspace_root: &Path) -> DiagnosticCheck {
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

fn check_global_config_diagnostic(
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

fn check_auth_file_diagnostic(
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

fn check_credentials_diagnostic(cfg: &ResolvedConfig) -> DiagnosticCheck {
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

fn check_catalog_cache_diagnostic(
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

fn check_session_store_diagnostic(cfg: &ResolvedConfig) -> DiagnosticCheck {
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

fn check_corrupted_sessions_diagnostic(session_dir: &Path) -> Option<DiagnosticCheck> {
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

fn check_project_config_diagnostic(cfg: &ResolvedConfig) -> DiagnosticCheck {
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

/// 将诊断项列表格式化为文本报告（供 `medal doctor` 与 REPL `/doctor` 共用）。
pub fn format_diagnostics_report(checks: &[DiagnosticCheck]) -> String {
    let mut out = String::from("medal doctor diagnostics:\n");
    for c in checks {
        let label = format!("{}:", c.title);
        let _ = writeln!(out, "  [{}] {:<16} {}", c.severity.tag(), label, c.summary);
    }
    out.trim_end().to_owned()
}

/// 执行纯本地磁盘/权限/隔离类的安全修复动作并返回人类可读执行结果。
pub fn execute_local_repair(
    action: &RepairActionKind,
    cfg: &ResolvedConfig,
    global_config_path: &Path,
    auth_path: &Path,
) -> Result<String, CliError> {
    match action {
        RepairActionKind::InitGlobalConfig => {
            save_toml_file(global_config_path, &default_starter_config())?;
            Ok(format!(
                "created default config at {}",
                global_config_path.display()
            ))
        }
        RepairActionKind::RepairGlobalConfig => {
            let backup = backup_corrupted_file(global_config_path)?;
            save_toml_file(global_config_path, &default_starter_config())?;
            Ok(match backup {
                Some(b) => format!(
                    "backed up broken config to {} and wrote clean defaults",
                    b.display()
                ),
                None => format!(
                    "wrote clean default config to {}",
                    global_config_path.display()
                ),
            })
        }
        RepairActionKind::RepairAuthFile => {
            let backup = backup_corrupted_file(auth_path)?;
            save_auth_store(auth_path, &AuthStore::default())?;
            Ok(match backup {
                Some(b) => format!(
                    "backed up broken auth store to {} and rebuilt 0600 auth.json",
                    b.display()
                ),
                None => format!("rebuilt 0600 auth.json at {}", auth_path.display()),
            })
        }
        RepairActionKind::FixAuthPermissions => {
            repair_auth_permissions(auth_path)?;
            Ok(format!(
                "set permissions of {} to 0600",
                auth_path.display()
            ))
        }
        RepairActionKind::RemoveCorruptedCache => {
            if cfg.cache_path.exists() {
                std::fs::remove_file(&cfg.cache_path)?;
                Ok(format!(
                    "removed corrupted cache {}; falling back to built-in catalog",
                    cfg.cache_path.display()
                ))
            } else {
                Ok("cache file already absent".to_owned())
            }
        }
        RepairActionKind::EnsureMedalDirs => {
            std::fs::create_dir_all(&cfg.session_dir)?;
            std::fs::create_dir_all(cfg.medal_home.join("logs"))?;
            Ok(format!(
                "ensured {} and logs directory exist",
                cfg.session_dir.display()
            ))
        }
        RepairActionKind::QuarantineCorruptedSessions { .. } => {
            let broken = find_corrupted_session_files(&cfg.session_dir);
            if broken.is_empty() {
                return Ok("no corrupted session files found".to_owned());
            }
            let quarantine_dir = cfg.session_dir.join("corrupted");
            std::fs::create_dir_all(&quarantine_dir)?;
            let mut moved = 0usize;
            for src in broken {
                if let Some(name) = src.file_name() {
                    let mut dst = quarantine_dir.join(name);
                    if dst.exists() {
                        let ts = epoch_secs();
                        let stem = src
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("session");
                        dst = quarantine_dir.join(format!("{stem}.bak.{ts}.jsonl"));
                    }
                    std::fs::rename(&src, &dst)?;
                    moved += 1;
                }
            }
            Ok(format!(
                "quarantined {moved} corrupted session log(s) into {}",
                quarantine_dir.display()
            ))
        }
        RepairActionKind::ConfigureCredentials { .. }
        | RepairActionKind::SyncCatalogCache
        | RepairActionKind::TrustProjectConfig
        | RepairActionKind::ReloadMemory
        | RepairActionKind::InstallLinuxSandbox => Err(CliError::Config(format!(
            "repair action '{}' requires interactive or async controller handling",
            action.stable_id()
        ))),
    }
}

fn find_corrupted_session_files(session_dir: &Path) -> Vec<PathBuf> {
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

fn backup_corrupted_file(path: &Path) -> Result<Option<PathBuf>, CliError> {
    if !path.exists() {
        return Ok(None);
    }
    let ts = epoch_secs();
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("backup");
    let backup_path = path.with_file_name(format!("{name}.bak.{ts}"));
    std::fs::rename(path, &backup_path)?;
    Ok(Some(backup_path))
}

fn epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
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

#[cfg(test)]
mod tests {
    use clap::Parser;
    use tempfile::tempdir;

    use super::*;
    use crate::auth::{AuthPermStatus, check_auth_permissions};
    use crate::cli::Cli;
    use crate::config::resolve_config_with_auth;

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
}
