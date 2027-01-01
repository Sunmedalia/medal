//! Shared disk-reload and context-refresh contracts and pure policy decisions.
use std::path::PathBuf;

use medal_protocol::PolicyMode;

use crate::error::AppError;

/// 启动期或重载阶段宽松加载捕获的可修复配置文件/缓存问题。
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

/// 磁盘配置与项目信任热重载的摘要结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReloadReport {
    pub trust_project: bool,
    pub memory_files: usize,
    pub skills: usize,
    pub warnings: Vec<String>,
    pub issues: Vec<StartupIssue>,
}

/// 记忆与技能上下文刷新的摘要结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextRefreshReport {
    pub memory_files: usize,
    pub skills: usize,
    pub applied_live: bool,
}

/// 信任工作区 `.medal.toml` 时绝不静默跳过首次 YOLO 确认或违反显式沙箱锁。
pub fn clamp_trusted_project_mode(
    mode: PolicyMode,
    yolo_confirmed: bool,
    sandbox_locked_on: bool,
) -> (PolicyMode, Option<String>) {
    if mode == PolicyMode::Yolo && !yolo_confirmed {
        return (
            PolicyMode::Standard,
            Some(
                "project config requests policy_mode = \"yolo\", which was clamped to 'standard' (run /yolo to confirm disabling the OS sandbox)"
                    .to_owned(),
            ),
        );
    }
    if mode == PolicyMode::Yolo && sandbox_locked_on {
        return (
            PolicyMode::Standard,
            Some(
                "project config requests policy_mode = \"yolo\", which conflicts with CLI --sandbox/--full-auto and was clamped to 'standard'"
                    .to_owned(),
            ),
        );
    }
    (mode, None)
}

/// 校验重载得到的审批器与当前模式/沙箱是否兼容：
/// - 若当前为人工审批且重载的默认审批器与模式/沙箱冲突，则保持人工审批并返回告警；
/// - 若当前已启用委托审批器且重载企图关闭隔离或绕过审批，则直接拒绝重载。
pub fn resolve_reloaded_approver(
    current_provider: &str,
    candidate_provider: &str,
    sandbox_enabled: bool,
    policy_mode: PolicyMode,
) -> Result<(String, Option<String>), AppError> {
    let conflicts = candidate_provider != "human"
        && (!sandbox_enabled
            || matches!(policy_mode, PolicyMode::Yolo | PolicyMode::BypassApprovals));
    if !conflicts {
        return Ok((candidate_provider.to_owned(), None));
    }
    if current_provider == "human" {
        return Ok((
            "human".to_owned(),
            Some(format!(
                "reloaded default approver '{candidate_provider}' conflicts with current mode/sandbox and remains disabled (human)"
            )),
        ));
    }
    Err(AppError::Config(
        "switch to /approver human before disabling isolation or approvals".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusted_project_mode_clamps_unconfirmed_or_sandbox_locked_yolo() {
        let (mode, warn) = clamp_trusted_project_mode(PolicyMode::Yolo, false, false);
        assert_eq!(mode, PolicyMode::Standard);
        assert!(warn.as_deref().is_some_and(|w| w.contains("/yolo")));

        let (mode, warn) = clamp_trusted_project_mode(PolicyMode::Yolo, true, true);
        assert_eq!(mode, PolicyMode::Standard);
        assert!(warn.as_deref().is_some_and(|w| w.contains("--sandbox")));

        let (mode, warn) = clamp_trusted_project_mode(PolicyMode::Yolo, true, false);
        assert_eq!(mode, PolicyMode::Yolo);
        assert!(warn.is_none());

        let (mode, warn) = clamp_trusted_project_mode(PolicyMode::AutoEdit, false, true);
        assert_eq!(mode, PolicyMode::AutoEdit);
        assert!(warn.is_none());
    }

    #[test]
    fn reloaded_approver_clamps_when_human_and_rejects_when_active() {
        let (provider, warn) =
            resolve_reloaded_approver("human", "codex", false, PolicyMode::Standard).unwrap();
        assert_eq!(provider, "human");
        assert!(warn.as_deref().is_some_and(|w| w.contains("codex")));

        let (provider, warn) =
            resolve_reloaded_approver("human", "codex", true, PolicyMode::Yolo).unwrap();
        assert_eq!(provider, "human");
        assert!(warn.is_some());

        let err =
            resolve_reloaded_approver("codex", "codex", false, PolicyMode::Standard).unwrap_err();
        assert!(err.to_string().contains("/approver human"));

        let (provider, warn) =
            resolve_reloaded_approver("codex", "codex", true, PolicyMode::AutoEdit).unwrap();
        assert_eq!(provider, "codex");
        assert!(warn.is_none());
    }
}
