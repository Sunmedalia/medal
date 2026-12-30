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
    *configured = target;
    *active = target;
    if target != PolicyMode::Plan {
        *previous_non_plan = Some(target);
    }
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
        "bypass-approvals"
    } else if mode == PolicyMode::DangerouslyBypassAll {
        "dangerously-bypass-all"
    } else {
        "custom"
    }
}
