//! 结构化环境健康诊断与一键本地修复引擎（同时驱动 `medal doctor` 与 TUI `/doctor` 修复面板）。

mod checks;
mod repair;

#[cfg(test)]
mod tests;

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::commands::builtin::current_git_branch;
use crate::config::ResolvedConfig;

use checks::{
    check_auth_file_diagnostic, check_catalog_cache_diagnostic,
    check_corrupted_sessions_diagnostic, check_credentials_diagnostic,
    check_global_config_diagnostic, check_project_config_diagnostic, check_sandbox_diagnostic,
    check_session_store_diagnostic,
};

pub use checks::classify_macos_seatbelt_health;
pub use repair::execute_local_repair;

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

    // Validate configuration only. Never execute a reviewer as part of diagnostics.
    if cfg.approval.provider != "human" {
        let (severity, summary, detail) =
            match cfg
                .approval
                .validate_active(cfg.policy_mode, cfg.sandbox_enabled, false)
            {
                Ok(()) => (
                    DiagnosticSeverity::Info,
                    cfg.approval.label(),
                    "Profile selected. Run medal approver test to verify connectivity.",
                ),
                Err(err) => (
                    DiagnosticSeverity::Error,
                    err.to_string(),
                    "Inspect profiles with medal approver list.",
                ),
            };
        checks.push(DiagnosticCheck {
            id: "approver".to_owned(),
            title: "delegated approval".to_owned(),
            severity,
            summary,
            detail: detail.into(),
            repair: None,
            safe_auto_fix: false,
        });
    }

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

    // 11. Memory, skills & custom commands
    checks.push(DiagnosticCheck {
        id: "memory_commands".to_owned(),
        title: "memory & cmds".to_owned(),
        severity: DiagnosticSeverity::Info,
        summary: format!(
            "memory files: {} | skills: {} | custom commands: {custom_command_count}",
            cfg.memory_files.len(),
            cfg.skills.len(),
        ),
        detail: "Discovers ~/.medal/{MEDAL,AGENTS}.md, workspace instructions, and cross-ecosystem skills; run /memory reload or /skills reload to rescan.".to_owned(),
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

/// 将诊断项列表格式化为文本报告（供 `medal doctor` 与 REPL `/doctor` 共用）。
pub fn format_diagnostics_report(checks: &[DiagnosticCheck]) -> String {
    let mut out = String::from("medal doctor diagnostics:\n");
    for c in checks {
        let label = format!("{}:", c.title);
        let _ = writeln!(out, "  [{}] {:<16} {}", c.severity.tag(), label, c.summary);
    }
    out.trim_end().to_owned()
}
