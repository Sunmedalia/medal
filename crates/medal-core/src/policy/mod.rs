//! 可组合、可扩展的权限策略引擎与分级 Bypass 机制（`Functional Core`）。
//!
//! # 架构演进说明（相对早期单表规则的升级）
//! 本模块采用**策略链组合模式 + `Abstain` / `HardDeny` 语义**：
//! 1. **面向 [`Policy`] Trait 扩展**：新增任何安全护栏（路径保护、Shell 前缀白名单、成本限流、
//!    企业定制鉴权）只需实现 [`Policy`] Trait，不关心的工具返回 [`PolicyVerdict::Abstain`]，
//!    通过 [`PolicyEngine::push_policy`] / [`PolicyEngine::prepend_policy`] 即插即用；
//! 2. **完整上下文感知**：[`PolicyContext`] 传入工具入参 `input`、工作区根目录、沙箱启用状态
//!    与子代理标识，使策略能够精确检查具体参数（例如保护 `.env` 或放行 `cargo test`）；
//! 3. **分级 Bypass 与不可绕过硬红线**：配合 [`medal_protocol::PolicyMode`] 区分“跳过人工弹窗（`BypassApprovals`）”
//!    与“全量跳过（`DangerouslyBypassAll`）”，同时确保 [`PolicyVerdict::HardDeny`] 硬红线在任何
//!    模式下均不可绕过。

use std::path::Path;

use medal_protocol::{PolicyDecision, SessionId, ToolSpec};
use serde_json::Value;

// =============================================================================
// 1. 策略端口抽象（Policy Port）与评估上下文
// =============================================================================

/// 传递给每条 [`Policy::evaluate`] 的只读上下文信息。
#[derive(Debug, Clone)]
pub struct PolicyContext<'a> {
    /// 所属会话 ID。
    pub session_id: SessionId,
    /// 当前会话的工作区根目录。
    pub workspace_root: &'a Path,
    /// 待评估工具的静态规格。
    pub spec: &'a ToolSpec,
    /// 本次工具调用的 JSON 入参。
    pub input: &'a Value,
    /// 是否正处于非交互的子代理（Subagent）执行环境中。
    pub is_subagent: bool,
    /// 是否启用了 OS 级安全沙箱。
    pub sandbox_enabled: bool,
}

/// 单条 [`Policy`] 返回的局部表态。
///
/// 设计意图：引入 `Abstain` 让每条策略只管自己专注的领域；引入 `HardDeny` 把“绝对红线”
/// 与“可由 Bypass 放行的常规拒绝”彻底分开。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicyVerdict {
    /// 不属于本策略管辖范围，交由策略链下游决定。
    Abstain,
    /// 建议允许放行。
    Allow,
    /// 需要人工弹窗确认。
    Ask {
        /// 向操作员展示的审批理由。
        reason: String,
    },
    /// 常规策略拒绝（在 `DangerouslyBypassAll` 模式下允许被 Bypass）。
    Deny {
        /// 拒绝说明。
        reason: String,
    },
    /// 硬红线拒绝（即便开启 `DangerouslyBypassAll` 或授予会话放行也绝不妥协）。
    HardDeny {
        /// 硬性禁止说明。
        reason: String,
    },
}

/// [`PolicyEngine::evaluate`] 返回的完整评估结果（含审计溯源字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyEvaluation {
    /// 最终生效的协议决策（`Allow` / `Ask` / `Deny`）。
    pub decision: PolicyDecision,
    /// 做出或覆盖最终判定的策略/模式名称（例如 `"protected-paths"`、`"mode:bypass_approvals"`）。
    pub matched_policy: String,
    /// 是否因为当前 [`medal_protocol::PolicyMode`] 跳过了原本的 `Ask` 或软 `Deny`。
    pub bypassed: bool,
}

/// 可插拔策略扩展端口：任意自定义权限检查器只需实现此 Trait 即可接入 [`PolicyEngine`]。
pub trait Policy: Send + Sync {
    /// 策略唯一可读名称（写入审计日志与 [`PolicyEvaluation::matched_policy`]）。
    fn name(&self) -> &str;

    /// 根据完整的 [`PolicyContext`] 同步给出局部表态。
    fn evaluate(&self, ctx: &PolicyContext<'_>) -> PolicyVerdict;
}

mod engine;
mod glob;
mod protected_path;
mod rules;
mod scoped_approval;
mod shell_lexer;
mod shell_policy;

#[cfg(test)]
mod tests;

pub use engine::{PolicyEngine, has_sandbox_overrides};
pub use glob::glob_match;
pub use protected_path::{ProtectedPathPolicy, is_protected_credential_path};
pub use rules::{
    DenyNestedSubagentPolicy, PolicyAction, PolicyConfig, PolicyRule, ReadOnlySubagentPolicy,
    RulePolicy,
};
pub use scoped_approval::{compute_approval_options, suggest_session_approval_scope};
pub use shell_policy::ShellPrefixPolicy;
