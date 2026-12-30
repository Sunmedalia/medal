//! Session restoration rules, shared by startup and interactive switching.
use crate::{error::AppError, settings::format_policy_mode};
use medal_core::{SessionState, ThinkingConfig};
use medal_protocol::{EntryId, PolicyMode, SessionEntry, SessionId, TodoItem};
use serde::{Deserialize, Serialize};
const fn default_true() -> bool {
    true
}

/// TOML `[resume]` 配置文件节（区分未配置与显式配置以便 `project > global > default` 合并）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResumeFileConfig {
    /// 恢复会话时是否还原会话持久化的模型与 Provider（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_model: Option<bool>,
    /// 恢复会话时是否还原会话持久化的推理/思考档位（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_effort: Option<bool>,
    /// 恢复会话时是否还原会话持久化的策略模式（默认 `true`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_mode: Option<bool>,
    /// 恢复会话时是否自动还原 `BypassApprovals` / `DangerouslyBypassAll` 模式（默认 `true`；设为 `false` 则降级为 `Standard` 并告警）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restore_bypass_modes: Option<bool>,
}

/// 合并四级来源后的生效会话恢复偏好配置（全部默认 `true`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResumeConfig {
    /// 恢复会话时是否还原模型与 Provider（默认 `true`）。
    #[serde(default = "default_true")]
    pub restore_model: bool,
    /// 恢复会话时是否还原推理/思考档位（默认 `true`）。
    #[serde(default = "default_true")]
    pub restore_effort: bool,
    /// 恢复会话时是否还原策略模式（默认 `true`）。
    #[serde(default = "default_true")]
    pub restore_mode: bool,
    /// 恢复会话时是否允许自动还原高危 Bypass 模式（默认 `true`）。
    #[serde(default = "default_true")]
    pub restore_bypass_modes: bool,
}

impl Default for ResumeConfig {
    fn default() -> Self {
        Self {
            restore_model: true,
            restore_effort: true,
            restore_mode: true,
            restore_bypass_modes: true,
        }
    }
}

impl ResumeConfig {
    /// 按 `项目 .medal.toml > 全局 config.toml > 默认 true` 合并 `[resume]` 配置。
    pub fn merge(proj: Option<&ResumeFileConfig>, glob: Option<&ResumeFileConfig>) -> Self {
        let def = Self::default();
        Self {
            restore_model: proj
                .and_then(|r| r.restore_model)
                .or_else(|| glob.and_then(|r| r.restore_model))
                .unwrap_or(def.restore_model),
            restore_effort: proj
                .and_then(|r| r.restore_effort)
                .or_else(|| glob.and_then(|r| r.restore_effort))
                .unwrap_or(def.restore_effort),
            restore_mode: proj
                .and_then(|r| r.restore_mode)
                .or_else(|| glob.and_then(|r| r.restore_mode))
                .unwrap_or(def.restore_mode),
            restore_bypass_modes: proj
                .and_then(|r| r.restore_bypass_modes)
                .or_else(|| glob.and_then(|r| r.restore_bypass_modes))
                .unwrap_or(def.restore_bypass_modes),
        }
    }
}

/// 调用方对恢复会话设置的 CLI 覆盖约束。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ResumeCliOverrides {
    /// `--sandbox read-only` 或 `medal review` 硬约束（始终强制 `PolicyMode::Plan`）。
    pub read_only: bool,
    /// 当前是否启用 OS 沙箱（未启用时 `BypassApprovals` / `--full-auto` 必须降级为 `Standard`）。
    pub sandbox_enabled: bool,
    /// 是否通过 CLI 显式指定了 `--model`（不含 `MEDAL_MODEL` 环境变量）。
    pub explicit_model: bool,
    /// 是否通过 CLI 显式指定了 `--provider`（不含 `MEDAL_PROVIDER` 环境变量）。
    pub explicit_provider: bool,
    /// 是否通过 CLI 显式指定了 `--effort`。
    pub explicit_effort: bool,
    /// 是否通过 CLI 显式指定了 `--mode` / `--permission-mode` / `--full-auto` / `--yolo`。
    pub explicit_mode: bool,
}

impl Default for ResumeCliOverrides {
    fn default() -> Self {
        Self {
            read_only: false,
            sandbox_enabled: true,
            explicit_model: false,
            explicit_provider: false,
            explicit_effort: false,
            explicit_mode: false,
        }
    }
}

/// 经统一优先级解析后的待恢复会话目标设置与安全告警。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumedSessionSettings {
    /// 恢复目标的 Provider 标识（如有，用于消除多网关同名模型歧义）。
    pub provider: Option<String>,
    /// 恢复目标的模型 ID（如有）。
    pub model: Option<String>,
    /// 恢复目标的推理/思考配置（如有，含显式 `disabled`）。
    pub thinking: Option<ThinkingConfig>,
    /// 恢复目标的策略模式（已受 `read_only`、`restore_mode` 与 `restore_bypass_modes` 约束）。
    pub policy_mode: Option<PolicyMode>,
    /// 恢复目标活跃分支上的任务清单快照。
    pub todos: Vec<TodoItem>,
    /// 恢复过程中产生的安全降级或提示告警。
    pub warnings: Vec<String>,
}

/// 统一的会话恢复设置解析入口（供 CLI `--resume`/`-c`、`medal resume`、TUI `/resume`/选择器与 REPL `/resume` 共用）。
///
/// 严格执行以下优先级链：
/// 1. 硬约束：`--sandbox read-only` → 始终为 `PolicyMode::Plan`；
/// 2. 显式 CLI 参数（`--model` / `--provider` / `--effort` / `--mode` / `--full-auto` / `--yolo`）；
/// 3. 历史会话活跃分支状态（若传入 `fork_entry`，先执行 `state.fork_to(fork_entry)` 再读取）；
///    受 `[resume]` 配置开关控制（`restore_bypass_modes == false` 时将 Bypass 模式降级为 `Standard` 并告警）；
/// 4. 项目/全局默认配置 → 模型内置默认值（兼容历史旧版会话日志中为 `None` 的字段）。
pub fn resolve_resumed_session_settings(
    session_id: SessionId,
    entries: Vec<SessionEntry>,
    fork_entry: Option<EntryId>,
    resume_cfg: &ResumeConfig,
    overrides: ResumeCliOverrides,
) -> Result<ResumedSessionSettings, AppError> {
    let mut state = SessionState::from_entries(session_id, entries)?;
    if state.is_empty() {
        return Err(AppError::Config(format!(
            "missing session root for '{session_id}'"
        )));
    }
    if let Some(target_entry) = fork_entry {
        state.fork_to(target_entry)?;
    }

    let mut warnings = Vec::new();
    let (provider, model) =
        if resume_cfg.restore_model && !overrides.explicit_model && !overrides.explicit_provider {
            (
                state.provider().map(str::to_owned),
                state.model().map(str::to_owned),
            )
        } else {
            (None, None)
        };

    let thinking = if resume_cfg.restore_effort && !overrides.explicit_effort {
        state.thinking().cloned()
    } else {
        None
    };

    let policy_mode = if overrides.read_only {
        Some(PolicyMode::Plan)
    } else if overrides.explicit_mode || !resume_cfg.restore_mode {
        None
    } else if let Some(saved_mode) = state.policy_mode() {
        if matches!(
            saved_mode,
            PolicyMode::BypassApprovals | PolicyMode::DangerouslyBypassAll
        ) && !resume_cfg.restore_bypass_modes
        {
            warnings.push(format!(
                "resumed session {} saved mode '{}' was clamped to 'standard' (set [resume].restore_bypass_modes = true to auto-restore)",
                session_id,
                format_policy_mode(saved_mode)
            ));
            Some(PolicyMode::Standard)
        } else if saved_mode == PolicyMode::BypassApprovals && !overrides.sandbox_enabled {
            warnings.push(format!(
                "resumed session {session_id} saved mode 'bypass-approvals' (--full-auto) requires OS sandbox and was clamped to 'standard'"
            ));
            Some(PolicyMode::Standard)
        } else {
            Some(saved_mode)
        }
    } else {
        None
    };

    Ok(ResumedSessionSettings {
        provider,
        model,
        thinking,
        policy_mode,
        todos: state.todos().to_vec(),
        warnings,
    })
}
