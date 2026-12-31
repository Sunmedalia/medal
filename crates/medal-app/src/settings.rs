//! 同步命令从专属应答更新本地状态，公共事件流仍由前端的事件循环消费。
use medal_core::{CoreError, LiveSetting, SessionHandle};
use medal_protocol::{AgentEvent, PolicyMode, ThinkingConfig};

/// 确认后同步运行模式和配置值，保留退出 Plan 时应恢复的最近模式。
pub async fn apply_policy_mode(
    handle: &SessionHandle,
    target: PolicyMode,
    configured: &mut PolicyMode,
    active: &mut PolicyMode,
    previous_non_plan: &mut Option<PolicyMode>,
) -> Result<AgentEvent, CoreError> {
    let event = handle
        .apply_setting(LiveSetting::PolicyMode(target))
        .await?;
    if target == PolicyMode::Plan && *active != PolicyMode::Plan {
        *previous_non_plan = Some(*active);
    } else if target != PolicyMode::Plan {
        *previous_non_plan = Some(target);
    }
    *configured = target;
    *active = target;
    Ok(event)
}

/// 更新推理配置，返回需要呈现的确认事件。
pub async fn apply_thinking(
    handle: &SessionHandle,
    target: ThinkingConfig,
    configured: &mut ThinkingConfig,
) -> Result<AgentEvent, CoreError> {
    let event = handle
        .apply_setting(LiveSetting::Thinking(target.clone()))
        .await?;
    *configured = target;
    Ok(event)
}

/// 格式化策略模式为人类可读小写标签。
pub fn format_policy_mode(mode: PolicyMode) -> &'static str {
    if mode == PolicyMode::Standard {
        "standard"
    } else if mode == PolicyMode::Plan {
        "plan"
    } else if mode == PolicyMode::AutoEdit {
        "auto-edit"
    } else if mode == PolicyMode::BypassApprovals {
        "auto"
    } else if mode == PolicyMode::DangerouslyBypassAll {
        "sandbox-yolo"
    } else if mode == PolicyMode::Yolo {
        "yolo"
    } else {
        "custom"
    }
}

use crate::error::AppError;
use medal_core::ReasoningEffort;
/// 解析策略模式字符串（同时兼容短横线、下划线与历史旧名）。
pub fn parse_policy_mode(raw: &str) -> Result<PolicyMode, AppError> {
    match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "standard" | "default" => Ok(PolicyMode::Standard),
        "plan" | "readonly" | "read-only" => Ok(PolicyMode::Plan),
        "auto-edit" | "autoedit" | "accept-edits" => Ok(PolicyMode::AutoEdit),
        "auto" | "full-auto" | "bypass-approvals" | "bypass" => Ok(PolicyMode::BypassApprovals),
        "sandbox-yolo" | "bypass-all" | "dangerously-bypass-all" | "dangerously" => {
            Ok(PolicyMode::DangerouslyBypassAll)
        }
        "yolo" | "dangerously-bypass-approvals-and-sandbox" => Ok(PolicyMode::Yolo),
        other => Err(AppError::Parse(format!(
            "unknown policy mode '{other}'; expected standard, plan, auto-edit, auto, sandbox-yolo, or yolo"
        ))),
    }
}

/// 解析推理深度档位字符串。
pub fn parse_effort(raw: &str) -> Result<ReasoningEffort, AppError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Ok(ReasoningEffort::Low),
        "medium" | "med" => Ok(ReasoningEffort::Medium),
        "high" => Ok(ReasoningEffort::High),
        "xhigh" | "x-high" => Ok(ReasoningEffort::XHigh),
        "max" => Ok(ReasoningEffort::Max),
        other => Err(AppError::Parse(format!(
            "unknown reasoning effort '{other}'; expected low, medium, high, xhigh, or max"
        ))),
    }
}

/// 解析思考档位或关闭指令（供 `/effort` 与配置复用）。
pub fn parse_thinking_spec(raw: &str) -> Result<ThinkingConfig, AppError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "disabled" | "none" => Ok(ThinkingConfig::disabled()),
        other => Ok(ThinkingConfig::adaptive(parse_effort(other)?)),
    }
}

/// 显式档位优先。首次启动和热切换共享同一套模型默认值。
pub fn model_thinking(
    model: &str,
    supported: bool,
    effort: Option<ReasoningEffort>,
) -> ThinkingConfig {
    if let Some(level) = effort {
        return ThinkingConfig::adaptive(level);
    }
    if !supported {
        return ThinkingConfig::disabled();
    }
    ThinkingConfig::adaptive(if model == "claude-opus-5-6" {
        ReasoningEffort::High
    } else {
        ReasoningEffort::Medium
    })
}
