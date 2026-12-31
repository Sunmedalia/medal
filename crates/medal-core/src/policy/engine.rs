//! 可组合策略链仲裁引擎（[`PolicyEngine`]）与会话作用域审批管理。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use medal_protocol::{CapabilityKind, PolicyDecision, PolicyMode};

use super::protected_path::ProtectedPathPolicy;
use super::rules::{
    DenyNestedSubagentPolicy, PolicyAction, PolicyConfig, ReadOnlySubagentPolicy, RulePolicy,
};
use super::scoped_approval::{is_valid_session_approval_pattern, matches_session_approval_pattern};
use super::shell_policy::collapse_whitespace;
use super::{Policy, PolicyContext, PolicyEvaluation, PolicyVerdict};

// =============================================================================
// 3. 组合式 PolicyEngine（策略链归并 + Bypass + 子代理收紧）
// =============================================================================

/// 可组合的会话级权限策略引擎：按确定性优先级归并策略链、运行模式（Bypass）与会话放行表。
#[derive(Clone)]
pub struct PolicyEngine {
    policies: Vec<Arc<dyn Policy>>,
    mode: PolicyMode,
    default_action: PolicyAction,
    session_approved_tools: BTreeSet<String>,
    session_approved_patterns: BTreeMap<String, BTreeSet<String>>,
    /// 子代理等非交互环境下置为 `true`，将任何残留 `Ask` 强制转为 `Deny`，防止无人响应卡死。
    non_interactive: bool,
}

impl fmt::Debug for PolicyEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let policy_names: Vec<&str> = self.policies.iter().map(|p| p.name()).collect();
        f.debug_struct("PolicyEngine")
            .field("policies", &policy_names)
            .field("mode", &self.mode)
            .field("default_action", &self.default_action)
            .field("session_approved_tools", &self.session_approved_tools)
            .field("session_approved_patterns", &self.session_approved_patterns)
            .field("non_interactive", &self.non_interactive)
            .finish_non_exhaustive()
    }
}

impl PolicyEngine {
    /// 基于静态 [`PolicyConfig`] 构造策略引擎（默认注册一条 [`RulePolicy`]）。
    pub fn new(config: PolicyConfig) -> Self {
        Self {
            policies: vec![Arc::new(RulePolicy::new(config.rules))],
            mode: PolicyMode::Standard,
            default_action: config.default_action,
            session_approved_tools: BTreeSet::new(),
            session_approved_patterns: BTreeMap::new(),
            non_interactive: false,
        }
    }

    /// 构造带生产安全默认策略链的引擎：前置 [`ProtectedPathPolicy`] 硬保护 + 默认 [`RulePolicy`]。
    pub fn safe_defaults() -> Self {
        let defaults = PolicyConfig::safe_defaults();
        Self {
            policies: vec![
                Arc::new(ProtectedPathPolicy::default_write_protection()),
                Arc::new(RulePolicy::new(defaults.rules)),
            ],
            mode: PolicyMode::Standard,
            default_action: defaults.default_action,
            session_approved_tools: BTreeSet::new(),
            session_approved_patterns: BTreeMap::new(),
            non_interactive: false,
        }
    }

    /// 链式设置初始 [`PolicyMode`]（支持配置化开启 Bypass 或 `AutoEdit`）。
    #[must_use]
    pub fn with_mode(mut self, mode: PolicyMode) -> Self {
        self.mode = mode;
        self
    }

    /// 在策略链末尾追加一条自定义 [`Policy`]（适合补充兜底或细分放行策略）。
    pub fn push_policy(&mut self, policy: Arc<dyn Policy>) {
        self.policies.push(policy);
    }

    /// 在策略链头部前置一条高优先级 [`Policy`]（适合注入硬红线护栏或覆盖默认判断）。
    pub fn prepend_policy(&mut self, policy: Arc<dyn Policy>) {
        self.policies.insert(0, policy);
    }

    /// 返回当前生效的 [`PolicyMode`]。
    pub const fn mode(&self) -> PolicyMode {
        self.mode
    }

    /// 动态切换策略模式（返回切换前的旧模式，便于运行时写入审计日志与发射事件）。
    pub fn set_mode(&mut self, mode: PolicyMode) -> PolicyMode {
        std::mem::replace(&mut self.mode, mode)
    }

    /// 只读查看当前会话通过 `ApproveForSession` 授予的放行工具集合。
    pub const fn session_approved_tools(&self) -> &BTreeSet<String> {
        &self.session_approved_tools
    }

    /// 只读查看当前会话通过 `ApprovePatternForSession` 授予的细粒度作用域模式集合。
    pub const fn session_approved_patterns(&self) -> &BTreeMap<String, BTreeSet<String>> {
        &self.session_approved_patterns
    }

    /// 清空全部会话级放行授权（含工具级与模式级）并返回清理的总条目数。
    pub fn clear_session_approvals(&mut self) -> usize {
        let tool_count = self.session_approved_tools.len();
        let pattern_count: usize = self
            .session_approved_patterns
            .values()
            .map(BTreeSet::len)
            .sum();
        self.session_approved_tools.clear();
        self.session_approved_patterns.clear();
        tool_count + pattern_count
    }

    /// 记录操作员针对某工具授出的 `ApproveForSession` 会话级放行许可。
    ///
    /// 注意：`HardDeny` 与普通 `Deny` 优先级仍高于会话级放行。
    pub fn approve_for_session(&mut self, tool_name: impl Into<String>) {
        self.session_approved_tools.insert(tool_name.into());
    }

    /// 记录操作员针对某工具授出的细粒度会话级作用域放行许可（例如 `shell_exec` 仅放行 `"cargo test *"`）。
    ///
    /// 拒绝空白或无约束通配符（如 `"*"`）模式，防止误退化为全放行；返回是否有效记录。
    pub fn approve_pattern_for_session(
        &mut self,
        tool_name: impl Into<String>,
        pattern: impl Into<String>,
    ) -> bool {
        let cleaned = collapse_whitespace(pattern.into().trim());
        if !is_valid_session_approval_pattern(&cleaned) {
            return false;
        }
        self.session_approved_patterns
            .entry(tool_name.into())
            .or_default()
            .insert(cleaned);
        true
    }

    /// 综合所有注册策略、会话授权、[`PolicyMode`] 与非交互约束，得出最终 [`PolicyEvaluation`]。
    pub fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyEvaluation {
        let mut first_deny: Option<(String, String)> = None;
        let mut first_verdict: Option<(String, PolicyVerdict)> = None;

        for policy in &self.policies {
            let verdict = policy.evaluate(ctx);
            match verdict {
                PolicyVerdict::Abstain => {}
                // 1. 硬红线无条件立即拒绝，任何 Bypass 或会话放行均不可越过。
                PolicyVerdict::HardDeny { reason } => {
                    return PolicyEvaluation {
                        decision: PolicyDecision::Deny { reason },
                        matched_policy: policy.name().to_owned(),
                        bypassed: false,
                    };
                }
                PolicyVerdict::Deny { reason } => {
                    if first_deny.is_none() {
                        first_deny = Some((policy.name().to_owned(), reason));
                    }
                }
                other @ (PolicyVerdict::Allow | PolicyVerdict::Ask { .. }) => {
                    if first_verdict.is_none() {
                        first_verdict = Some((policy.name().to_owned(), other));
                    }
                }
            }
        }

        let eval = self.resolve_verdict(ctx, first_deny, first_verdict);

        // 9. 非交互式护栏（如子代理）：防止 Ask 无人应答导致挂死。
        if self.non_interactive
            && let PolicyDecision::Ask { reason } = eval.decision
        {
            return PolicyEvaluation {
                decision: PolicyDecision::Deny {
                    reason: format!(
                        "non-interactive execution cannot prompt for approval: {reason}"
                    ),
                },
                matched_policy: eval.matched_policy,
                bypassed: false,
            };
        }

        eval
    }

    #[allow(clippy::too_many_lines)]
    fn resolve_verdict(
        &self,
        ctx: &PolicyContext<'_>,
        first_deny: Option<(String, String)>,
        first_verdict: Option<(String, PolicyVerdict)>,
    ) -> PolicyEvaluation {
        // 3. DangerouslyBypassAll / Yolo：跳过普通 Deny 与 Ask（HardDeny 已在步骤 1 拦截）。
        if matches!(
            self.mode,
            PolicyMode::DangerouslyBypassAll | PolicyMode::Yolo
        ) {
            let bypassed = first_deny.is_some()
                || matches!(first_verdict, Some((_, PolicyVerdict::Ask { .. })))
                || (first_verdict.is_none() && self.default_action != PolicyAction::Allow);
            let matched_policy = if self.mode == PolicyMode::Yolo {
                "mode:yolo"
            } else {
                "mode:dangerously_bypass_all"
            };
            return PolicyEvaluation {
                decision: PolicyDecision::Allow,
                matched_policy: matched_policy.to_owned(),
                bypassed,
            };
        }

        // 4. 软 Deny 在非全量 Bypass 模式下始终拒绝。
        if let Some((policy_name, reason)) = first_deny {
            return PolicyEvaluation {
                decision: PolicyDecision::Deny { reason },
                matched_policy: policy_name,
                bypassed: false,
            };
        }

        // 4.5. 只读规划模式：位于会话放行之前，即使此前授权过写工具也严格限制为只读/纯计算，
        // 同时仅允许 `spawn_subagent` 的只读调研调用（`read_only` 省略时按默认 `true` 处理，
        // 显式 `false`、非布尔值或其他子代理工具一律拒绝）。
        let is_read_only_spawn_subagent = ctx.spec.capability == CapabilityKind::Subagent
            && ctx.spec.name == "spawn_subagent"
            && ctx
                .input
                .get("read_only")
                .is_none_or(|v| v.as_bool() == Some(true));
        let allowed_in_plan = matches!(
            ctx.spec.capability,
            CapabilityKind::Pure | CapabilityKind::FsRead
        ) || is_read_only_spawn_subagent;
        if self.mode == PolicyMode::Plan && !allowed_in_plan {
            return PolicyEvaluation {
                decision: PolicyDecision::Deny {
                    reason: "plan mode is read-only; switch mode (e.g. /mode standard or /mode auto-edit) to modify files or run commands".to_owned(),
                },
                matched_policy: "mode:plan".to_owned(),
                bypassed: false,
            };
        }

        let is_protected_path_ask = matches!(
            first_verdict,
            Some((ref name, PolicyVerdict::Ask { .. })) if name == "protected-paths"
        );
        let is_sandbox_bypass = ctx.spec.capability == CapabilityKind::ProcessExec
            && ctx
                .input
                .get("bypass_sandbox")
                .and_then(serde_json::Value::as_bool)
                == Some(true);
        let is_sandbox_override =
            ctx.spec.capability == CapabilityKind::ProcessExec && has_sandbox_overrides(ctx.input);

        // 4.8. 单次命令请求绕过 OS 沙箱或放宽细粒度沙箱边界（如 docker pull / allow_git_write /
        // extra_writable_paths / allow_read_paths / allow_unix_sockets）：
        // 无论是否启用 OS 沙箱，绝不因会话授权、用户 Allow 规则或 `BypassApprovals` 自动放行，
        // 必须由操作员逐次显式确认（仅 `DangerouslyBypassAll` 可跳过，而 `HardDeny` 已在步骤 1 拦死）。
        if is_sandbox_bypass {
            let reason = format_sandbox_bypass_reason(ctx.input);
            return PolicyEvaluation {
                decision: PolicyDecision::Ask { reason },
                matched_policy: "sandbox-bypass".to_owned(),
                bypassed: false,
            };
        }
        if is_sandbox_override {
            let reason = format_sandbox_override_reason(ctx.input);
            return PolicyEvaluation {
                decision: PolicyDecision::Ask { reason },
                matched_policy: "sandbox-override".to_owned(),
                bypassed: false,
            };
        }

        // 5. 会话级放行（工具级与细粒度模式级；绝不跳过 protected-paths 敏感凭据读取与沙箱提权确认）。
        if !is_protected_path_ask && !is_sandbox_bypass && !is_sandbox_override {
            if self.session_approved_tools.contains(&ctx.spec.name) {
                return PolicyEvaluation {
                    decision: PolicyDecision::Allow,
                    matched_policy: "session-approval".to_owned(),
                    bypassed: false,
                };
            }
            if let Some(patterns) = self.session_approved_patterns.get(&ctx.spec.name)
                && patterns
                    .iter()
                    .any(|pattern| matches_session_approval_pattern(ctx, pattern))
            {
                return PolicyEvaluation {
                    decision: PolicyDecision::Allow,
                    matched_policy: "session-approval-pattern".to_owned(),
                    bypassed: false,
                };
            }
        }

        // 6. AutoEdit 模式自动放行工作区常规读写（不跳过 protected-paths 敏感凭据读取确认）。
        if self.mode == PolicyMode::AutoEdit
            && matches!(
                ctx.spec.capability,
                CapabilityKind::FsRead | CapabilityKind::FsWrite
            )
            && !is_protected_path_ask
        {
            return PolicyEvaluation {
                decision: PolicyDecision::Allow,
                matched_policy: "mode:auto_edit".to_owned(),
                bypassed: false,
            };
        }

        // 7. 策略链上首个非 Abstain 的 Allow / Ask。
        if let Some((policy_name, verdict)) = first_verdict {
            return if let PolicyVerdict::Ask { reason } = verdict {
                self.resolve_ask(reason, policy_name)
            } else {
                PolicyEvaluation {
                    decision: PolicyDecision::Allow,
                    matched_policy: policy_name,
                    bypassed: false,
                }
            };
        }

        // 8. 全部策略都 Abstain 时使用默认兜底动作。
        match self.default_action {
            PolicyAction::Allow => PolicyEvaluation {
                decision: PolicyDecision::Allow,
                matched_policy: "default-policy".to_owned(),
                bypassed: false,
            },
            PolicyAction::Ask => self.resolve_ask(
                format!(
                    "tool '{}' requires approval by default policy",
                    ctx.spec.name
                ),
                "default-policy".to_owned(),
            ),
            PolicyAction::Deny => PolicyEvaluation {
                decision: PolicyDecision::Deny {
                    reason: format!("tool '{}' denied by default policy", ctx.spec.name),
                },
                matched_policy: "default-policy".to_owned(),
                bypassed: false,
            },
        }
    }

    fn resolve_ask(&self, reason: String, matched_policy: String) -> PolicyEvaluation {
        if self.mode == PolicyMode::BypassApprovals {
            PolicyEvaluation {
                decision: PolicyDecision::Allow,
                matched_policy: "mode:bypass_approvals".to_owned(),
                bypassed: true,
            }
        } else {
            PolicyEvaluation {
                decision: PolicyDecision::Ask { reason },
                matched_policy,
                bypassed: false,
            }
        }
    }

    /// 为已获审批的可写子代理（`read_only == false`）构造收紧后的隔离策略引擎：
    /// - 继承父引擎的策略链并前置 [`DenyNestedSubagentPolicy`]；
    /// - 清空父会话的交互式放行记录并剥离 `BypassApprovals` / `DangerouslyBypassAll`；
    /// - 允许受控工作区文件编辑（[`PolicyMode::AutoEdit`]，保留所有 `HardDeny` 与 `ProtectedPathPolicy`，
    ///   若父会话处于 [`PolicyMode::Plan`] 则维持只读不越权），并开启 `non_interactive = true`，
    ///   使未入白名单的 Shell / 网络 / 凭据读等 `Ask` 动作直接转为 `Deny`。
    #[must_use]
    pub fn tighten_for_subagent(&self) -> Self {
        let mut policies = Vec::with_capacity(self.policies.len() + 1);
        policies.push(Arc::new(DenyNestedSubagentPolicy) as Arc<dyn Policy>);
        policies.extend(self.policies.iter().cloned());

        let child_mode = if self.mode == PolicyMode::Plan {
            PolicyMode::Plan
        } else {
            PolicyMode::AutoEdit
        };

        Self {
            policies,
            mode: child_mode,
            default_action: self.default_action,
            session_approved_tools: BTreeSet::new(),
            session_approved_patterns: BTreeMap::new(),
            non_interactive: true,
        }
    }

    /// 在 [`PolicyEngine::tighten_for_subagent`] 基础上叠加 [`ReadOnlySubagentPolicy`]，
    /// 硬性禁止任何写入、进程执行或外网调用，使并行调研子代理从构造上满足零副作用。
    #[must_use]
    pub fn tighten_for_subagent_read_only(&self) -> Self {
        let mut tightened = self.tighten_for_subagent();
        tightened.mode = if self.mode == PolicyMode::Plan {
            PolicyMode::Plan
        } else {
            PolicyMode::Standard
        };
        tightened
            .policies
            .insert(1, Arc::new(ReadOnlySubagentPolicy) as Arc<dyn Policy>);
        tightened
    }
}

/// 判断工具入参是否包含单次细粒度 OS 沙箱边界放宽（仍保持在 OS 沙箱内，但需明确人工确认）。
pub fn has_sandbox_overrides(input: &serde_json::Value) -> bool {
    let git_write = input
        .get("allow_git_write")
        .and_then(serde_json::Value::as_bool)
        == Some(true);
    let has_non_empty_array = |key: &str| {
        input
            .get(key)
            .and_then(serde_json::Value::as_array)
            .is_some_and(|arr| !arr.is_empty())
    };
    git_write
        || has_non_empty_array("extra_writable_paths")
        || has_non_empty_array("allow_read_paths")
        || has_non_empty_array("allow_unix_sockets")
}

fn format_sandbox_bypass_reason(input: &serde_json::Value) -> String {
    let justification = input
        .get("justification")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match justification {
        Some(why) => format!("[OUTSIDE SANDBOX] {why}"),
        None => "[OUTSIDE SANDBOX] Command requests running outside the OS sandbox".to_owned(),
    }
}

fn format_sandbox_override_reason(input: &serde_json::Value) -> String {
    let mut parts = Vec::new();
    if input
        .get("allow_git_write")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        parts.push("git-write (hooks/config locked)".to_owned());
    }
    for (key, label) in [
        ("extra_writable_paths", "write"),
        ("allow_read_paths", "read"),
        ("allow_unix_sockets", "socket"),
    ] {
        if let Some(arr) = input.get(key).and_then(serde_json::Value::as_array) {
            let items: Vec<&str> = arr
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if !items.is_empty() {
                parts.push(format!("{label}={}", items.join(", ")));
            }
        }
    }
    let summary = if parts.is_empty() {
        "custom sandbox permission override".to_owned()
    } else {
        parts.join("; ")
    };
    let justification = input
        .get("justification")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match justification {
        Some(why) => format!("[SANDBOX OVERRIDE] {summary} — {why}"),
        None => format!("[SANDBOX OVERRIDE] Command requests temporary sandbox scope: {summary}"),
    }
}
