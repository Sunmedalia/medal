//! 静态规则策略（[`PolicyRule`] / [`RulePolicy`]）与子代理收紧策略。

use medal_protocol::{CapabilityKind, ToolSpec};
use serde::{Deserialize, Serialize};

use super::glob::glob_match;
use super::{Policy, PolicyContext, PolicyVerdict};

// =============================================================================
// 2. 声明式规则配置与内置原子策略实现
// =============================================================================

/// 单条 [`PolicyRule`] 配置的处置动作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyAction {
    /// 直接允许执行。
    Allow,
    /// 暂停并征询人类确认。
    Ask,
    /// 拒绝并将原因反馈给模型（当 `hard_deny` 为 `true` 时升级为不可绕过的硬红线）。
    Deny,
}

/// 声明式权限匹配规则，支持按工具名 Glob 模式与/或 [`CapabilityKind`] 组合匹配。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRule {
    /// 规则唯一标识（用于审计与配置排查）。
    pub id: String,
    /// 可选工具名 Glob 匹配模式（支持 `*` 与 `?`，零正则依赖）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_pattern: Option<String>,
    /// 可选安全能力类匹配条件。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<CapabilityKind>,
    /// 命中规则后的策略动作。
    pub action: PolicyAction,
    /// 当 `action == PolicyAction::Deny` 时，是否升级为不可被 Bypass 绕过的 [`PolicyVerdict::HardDeny`]。
    #[serde(default)]
    pub hard_deny: bool,
    /// 可选说明文本，将在 `Ask` 或 `Deny` 时展示给用户/模型。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl PolicyRule {
    /// 当规则中配置的全部筛选条件都满足时返回 `true`（逻辑与关系）。
    pub fn matches(&self, spec: &ToolSpec) -> bool {
        if let Some(cap) = self.capability
            && cap != spec.capability
        {
            return false;
        }
        if let Some(pattern) = &self.tool_pattern
            && !glob_match(pattern, &spec.name)
        {
            return false;
        }
        true
    }
}

/// 可序列化（如写入 TOML 配置文件）的声明式规则配置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyConfig {
    /// 有序策略规则列表。
    pub rules: Vec<PolicyRule>,
    /// 未命中任何策略且链上全部策略均返回 `Abstain` 时的兜底动作。
    pub default_action: PolicyAction,
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self::safe_defaults()
    }
}

impl PolicyConfig {
    /// 生产安全默认预设：只读与纯计算工具自动放行，写文件/执行命令/网络/MCP/子代理全部提示确认。
    pub fn safe_defaults() -> Self {
        Self {
            rules: vec![
                PolicyRule {
                    id: "allow-pure".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::Pure),
                    action: PolicyAction::Allow,
                    hard_deny: false,
                    reason: None,
                },
                PolicyRule {
                    id: "allow-fs-read".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::FsRead),
                    action: PolicyAction::Allow,
                    hard_deny: false,
                    reason: None,
                },
                PolicyRule {
                    id: "ask-fs-write".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::FsWrite),
                    action: PolicyAction::Ask,
                    hard_deny: false,
                    reason: Some("File modification requires operator approval".to_owned()),
                },
                PolicyRule {
                    id: "ask-process-exec".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::ProcessExec),
                    action: PolicyAction::Ask,
                    hard_deny: false,
                    reason: Some("Shell/process execution requires operator approval".to_owned()),
                },
                PolicyRule {
                    id: "ask-network".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::Network),
                    action: PolicyAction::Ask,
                    hard_deny: false,
                    reason: Some("Outbound network access requires operator approval".to_owned()),
                },
                PolicyRule {
                    id: "ask-mcp-external".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::McpExternal),
                    action: PolicyAction::Ask,
                    hard_deny: false,
                    reason: Some("External MCP tool call requires operator approval".to_owned()),
                },
                PolicyRule {
                    id: "ask-subagent".to_owned(),
                    tool_pattern: None,
                    capability: Some(CapabilityKind::Subagent),
                    action: PolicyAction::Ask,
                    hard_deny: false,
                    reason: Some("Spawning a child subagent requires operator approval".to_owned()),
                },
            ],
            default_action: PolicyAction::Ask,
        }
    }

    /// 全放行规则配置（建议配合 `ProtectedPathPolicy` 等硬红线使用）。
    pub fn allow_all() -> Self {
        Self {
            rules: Vec::new(),
            default_action: PolicyAction::Allow,
        }
    }
}

/// 将静态 [`PolicyRule`] 列表包装为标准 [`Policy`] 实现，保证现有声明式配置平滑融入策略链。
#[derive(Debug, Clone)]
pub struct RulePolicy {
    rules: Vec<PolicyRule>,
}

impl RulePolicy {
    /// 基于有序规则列表构造 [`RulePolicy`]。
    pub const fn new(rules: Vec<PolicyRule>) -> Self {
        Self { rules }
    }

    /// 只读查看规则列表。
    pub fn rules(&self) -> &[PolicyRule] {
        &self.rules
    }
}

impl Policy for RulePolicy {
    fn name(&self) -> &'static str {
        "rule-policy"
    }

    fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyVerdict {
        // 优先检查带 hard_deny 标记的禁止规则
        if let Some(rule) = self
            .rules
            .iter()
            .find(|r| r.action == PolicyAction::Deny && r.hard_deny && r.matches(ctx.spec))
        {
            return PolicyVerdict::HardDeny {
                reason: rule.reason.clone().unwrap_or_else(|| {
                    format!("tool '{}' hard-denied by rule '{}'", ctx.spec.name, rule.id)
                }),
            };
        }

        // 其次检查普通 Deny 规则
        if let Some(rule) = self
            .rules
            .iter()
            .find(|r| r.action == PolicyAction::Deny && r.matches(ctx.spec))
        {
            return PolicyVerdict::Deny {
                reason: rule.reason.clone().unwrap_or_else(|| {
                    format!("tool '{}' denied by rule '{}'", ctx.spec.name, rule.id)
                }),
            };
        }

        // 最后按顺序匹配第一条 Allow / Ask 规则，未命中则返回 Abstain 交给后续策略
        if let Some(rule) = self.rules.iter().find(|r| r.matches(ctx.spec)) {
            return match rule.action {
                PolicyAction::Allow => PolicyVerdict::Allow,
                PolicyAction::Ask => PolicyVerdict::Ask {
                    reason: rule.reason.clone().unwrap_or_else(|| {
                        format!(
                            "tool '{}' requires approval (rule '{}')",
                            ctx.spec.name, rule.id
                        )
                    }),
                },
                PolicyAction::Deny => PolicyVerdict::Deny {
                    reason: rule.reason.clone().unwrap_or_else(|| {
                        format!("tool '{}' denied by rule '{}'", ctx.spec.name, rule.id)
                    }),
                },
            };
        }

        PolicyVerdict::Abstain
    }
}

/// 禁止子代理（Subagent）嵌套派生新子代理的硬红线策略，防止无限递归与权限失控。
#[derive(Debug, Clone, Copy, Default)]
pub struct DenyNestedSubagentPolicy;

impl Policy for DenyNestedSubagentPolicy {
    fn name(&self) -> &'static str {
        "deny-nested-subagent"
    }

    fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyVerdict {
        if ctx.is_subagent && ctx.spec.capability == CapabilityKind::Subagent {
            PolicyVerdict::HardDeny {
                reason: "nested subagent spawning is disabled".to_owned(),
            }
        } else {
            PolicyVerdict::Abstain
        }
    }
}

/// 将只读调研子代理硬性限制在 `Pure | FsRead` 能力边界内，保证并行子代理零文件写竞争。
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadOnlySubagentPolicy;

impl Policy for ReadOnlySubagentPolicy {
    fn name(&self) -> &'static str {
        "read-only-subagent"
    }

    fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyVerdict {
        if ctx.is_subagent
            && !matches!(
                ctx.spec.capability,
                CapabilityKind::Pure | CapabilityKind::FsRead
            )
        {
            PolicyVerdict::HardDeny {
                reason: "read-only subagent can only use read-only or pure tools".to_owned(),
            }
        } else {
            PolicyVerdict::Abstain
        }
    }
}
