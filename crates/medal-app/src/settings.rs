//! 同步命令从专属应答更新本地状态，公共事件流仍由前端的事件循环消费。
use crate::error::AppError;
use medal_core::{CoreError, LiveSetting, ReasoningEffort, SessionHandle};
use medal_protocol::{AgentEvent, PolicyMode, ThinkingConfig};

/// Runtime changes that cross the YOLO boundary must replace the sandbox together
/// with the policy. Publish the saved sandbox state only after actor acknowledgement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PolicyChange {
    InPlace,
    Reconfigure {
        sandbox_enabled: bool,
        sandbox_before_yolo: Option<bool>,
    },
}

/// Launch restrictions shared by interactive and embedded clients.
#[derive(Clone, Copy, Debug)]
pub struct PolicyConstraints<'a> {
    pub read_only: bool,
    pub sandbox_lock: Option<bool>,
    pub approver: &'a str,
}

impl PolicyConstraints<'_> {
    /// Historical modes are constrained by the same launch restrictions on resume and fork.
    pub(crate) fn restored_mode(
        self,
        saved: PolicyMode,
        source: &str,
        warnings: &mut Vec<String>,
    ) -> PolicyMode {
        if self.read_only {
            return PolicyMode::Plan;
        }
        let conflict = if saved == PolicyMode::Yolo && self.sandbox_lock == Some(true) {
            "CLI --sandbox/--full-auto".to_owned()
        } else if self.approver != "human"
            && matches!(saved, PolicyMode::Yolo | PolicyMode::BypassApprovals)
        {
            format!("delegated approver '{}'", self.approver)
        } else {
            return saved;
        };
        warnings.push(format!(
            "{source} saved mode '{}' conflicts with {conflict} and was clamped to 'standard'",
            format_policy_mode(saved)
        ));
        PolicyMode::Standard
    }

    pub fn plan(
        self,
        current: PolicyMode,
        target: PolicyMode,
        sandbox_enabled: bool,
        sandbox_before_yolo: Option<bool>,
    ) -> Result<PolicyChange, AppError> {
        if self.read_only && target != PolicyMode::Plan {
            return Err(AppError::Config(
                "cannot change mode under --sandbox read-only".into(),
            ));
        }
        if target == PolicyMode::Yolo && self.sandbox_lock == Some(true) {
            return Err(AppError::Config(
                "cannot enable YOLO mode because OS sandbox is locked by launch options".into(),
            ));
        }
        if self.approver != "human"
            && matches!(target, PolicyMode::Yolo | PolicyMode::BypassApprovals)
        {
            return Err(AppError::Config(
                "switch to a human approver before bypassing approvals".into(),
            ));
        }
        match (current, target) {
            (PolicyMode::Yolo, PolicyMode::Yolo) if !sandbox_enabled => Ok(PolicyChange::InPlace),
            (_, PolicyMode::Yolo) => Ok(PolicyChange::Reconfigure {
                sandbox_enabled: false,
                sandbox_before_yolo: if current == PolicyMode::Yolo {
                    sandbox_before_yolo.or(Some(sandbox_enabled))
                } else {
                    Some(sandbox_enabled)
                },
            }),
            (PolicyMode::Yolo, _) => Ok(PolicyChange::Reconfigure {
                sandbox_enabled: self.sandbox_lock.or(sandbox_before_yolo).unwrap_or(true),
                sandbox_before_yolo: None,
            }),
            _ => Ok(PolicyChange::InPlace),
        }
    }
}

/// 确认后同步运行模式和配置值，保留退出 Plan 时应恢复的最近模式。
pub async fn apply_policy_mode(
    handle: &SessionHandle,
    target: PolicyMode,
    configured: &mut PolicyMode,
    active: &mut PolicyMode,
    previous_non_plan: &mut Option<PolicyMode>,
) -> Result<AgentEvent, CoreError> {
    apply_policy_mode_with_write(handle, target, configured, active, previous_non_plan, None).await
}

/// Apply the setting and coordinate an optional host write.
pub async fn apply_policy_mode_with_write(
    handle: &SessionHandle,
    target: PolicyMode,
    configured: &mut PolicyMode,
    active: &mut PolicyMode,
    previous_non_plan: &mut Option<PolicyMode>,
    write: Option<medal_core::RuntimeWrite>,
) -> Result<AgentEvent, CoreError> {
    apply_policy_mode_checked(
        handle,
        target,
        configured,
        active,
        previous_non_plan,
        write,
        None,
    )
    .await
}

/// Bind the policy decision and any durable write to the same runtime snapshot.
pub async fn apply_policy_mode_checked(
    handle: &SessionHandle,
    target: PolicyMode,
    configured: &mut PolicyMode,
    active: &mut PolicyMode,
    previous_non_plan: &mut Option<PolicyMode>,
    write: Option<medal_core::RuntimeWrite>,
    expected: Option<medal_core::RuntimeRevision>,
) -> Result<AgentEvent, CoreError> {
    let event = handle
        .apply_setting_checked(LiveSetting::PolicyMode(target), write, expected)
        .await?
        .value;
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
    apply_thinking_with_write(handle, target, configured, None).await
}

/// Apply the setting and coordinate an optional host write.
pub async fn apply_thinking_with_write(
    handle: &SessionHandle,
    target: ThinkingConfig,
    configured: &mut ThinkingConfig,
    write: Option<medal_core::RuntimeWrite>,
) -> Result<AgentEvent, CoreError> {
    apply_thinking_checked(handle, target, configured, write, None).await
}

/// Reject a stale thinking change before mutating either the host or the actor.
pub async fn apply_thinking_checked(
    handle: &SessionHandle,
    target: ThinkingConfig,
    configured: &mut ThinkingConfig,
    write: Option<medal_core::RuntimeWrite>,
    expected: Option<medal_core::RuntimeRevision>,
) -> Result<AgentEvent, CoreError> {
    let event = handle
        .apply_setting_checked(LiveSetting::Thinking(target.clone()), write, expected)
        .await?
        .value;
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
    } else if mode == PolicyMode::Yolo {
        "yolo"
    } else {
        "custom"
    }
}

/// 解析策略模式字符串（同时兼容短横线、下划线与历史旧名）。
pub fn parse_policy_mode(raw: &str) -> Result<PolicyMode, AppError> {
    match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "standard" | "default" => Ok(PolicyMode::Standard),
        "plan" | "readonly" | "read-only" => Ok(PolicyMode::Plan),
        "auto-edit" | "autoedit" | "accept-edits" => Ok(PolicyMode::AutoEdit),
        "auto" | "full-auto" | "bypass-approvals" | "bypass" => Ok(PolicyMode::BypassApprovals),
        "yolo"
        | "dangerously-bypass-approvals-and-sandbox"
        | "dangerously-bypass-all"
        | "bypass-all"
        | "dangerously" => Ok(PolicyMode::Yolo),
        other => Err(AppError::Parse(format!(
            "unknown policy mode '{other}'; expected standard, plan, auto-edit, auto, or yolo"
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

#[cfg(test)]
mod tests {
    use super::{PolicyChange, PolicyConstraints, PolicyMode};

    const HUMAN: PolicyConstraints<'static> = PolicyConstraints {
        read_only: false,
        sandbox_lock: None,
        approver: "human",
    };

    #[test]
    fn yolo_round_trip_preserves_sandbox_and_honors_launch_locks() {
        use PolicyMode::{Plan, Standard, Yolo};
        for enabled in [true, false] {
            assert_eq!(
                HUMAN.plan(Standard, Yolo, enabled, None).unwrap(),
                PolicyChange::Reconfigure {
                    sandbox_enabled: false,
                    sandbox_before_yolo: Some(enabled),
                }
            );
            assert_eq!(
                HUMAN.plan(Yolo, Yolo, false, Some(enabled)).unwrap(),
                PolicyChange::InPlace
            );
            assert_eq!(
                HUMAN.plan(Yolo, Plan, false, Some(enabled)).unwrap(),
                PolicyChange::Reconfigure {
                    sandbox_enabled: enabled,
                    sandbox_before_yolo: None,
                }
            );
            let locked = PolicyConstraints {
                sandbox_lock: Some(enabled),
                ..HUMAN
            };
            assert_eq!(
                locked.plan(Yolo, Standard, false, Some(!enabled)).unwrap(),
                PolicyChange::Reconfigure {
                    sandbox_enabled: enabled,
                    sandbox_before_yolo: None,
                }
            );
        }
    }

    #[test]
    fn live_policy_checks_apply_before_reconfiguration_or_repeated_requests() {
        use PolicyMode::{BypassApprovals, Plan, Standard, Yolo};
        let delegated = PolicyConstraints {
            approver: "reviewer",
            ..HUMAN
        };
        let read_only = PolicyConstraints {
            read_only: true,
            ..HUMAN
        };
        let locked = PolicyConstraints {
            sandbox_lock: Some(true),
            ..HUMAN
        };
        for current in [Standard, Yolo] {
            for target in [Yolo, BypassApprovals] {
                assert!(delegated.plan(current, target, true, None).is_err());
            }
            assert!(read_only.plan(current, Standard, true, None).is_err());
            assert!(locked.plan(current, Yolo, false, None).is_err());
            assert!(read_only.plan(current, Plan, true, None).is_ok());
        }
    }
}
