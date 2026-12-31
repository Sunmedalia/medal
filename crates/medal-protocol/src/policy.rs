//! 权限策略判定结果、分级 Bypass 模式与人工审批（Human-in-the-Loop）决策模型。

use serde::{Deserialize, Serialize};

const fn default_true() -> bool {
    true
}

/// 会话级策略评估模式（支持分级 Bypass，兼顾便利性与硬安全红线）。
///
/// 采用 `#[non_exhaustive]` 预留未来扩展模式，外部匹配需保留兜底分支。
#[non_exhaustive]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyMode {
    /// 标准模式（默认）：严格按策略链评估（`HardDeny` > `Deny` > 会话放行 > 首条匹配 > 兜底 `Ask`）。
    #[default]
    Standard,
    /// 只读规划模式：仅允许 `Pure` 与 `FsRead`（读取/搜索代码），拦截一切写文件、Shell、网络、MCP 与子代理。
    Plan,
    /// 自动编辑模式：自动放行工作区内的文件读写（`FsRead` / `FsWrite`），
    /// 仍受 `Deny` / `HardDeny` 约束，Shell、网络与 MCP 等高危能力继续走审批链。
    AutoEdit,
    /// 自动审批模式（`auto` / 兼容别名 `bypass-approvals`）：在 OS 沙箱保护下跳过所有 `Ask` 人工确认弹窗，
    /// 但策略链产出的 `Deny`、`HardDeny` 与沙箱越权/重试审批依然严格拦截。
    BypassApprovals,
    /// 真 YOLO 模式（`yolo`，对标 Codex `--yolo` / `--dangerously-bypass-approvals-and-sandbox`）：
    /// 跳过所有 `Ask` 与普通软 `Deny`，且彻底解除 OS 进程沙箱限制（仍保留内核级 `HardDeny` 灾难防误删红线）。
    /// 历史 JSONL 中的 `"dangerously_bypass_all"` 通过 serde 别名无缝兼容反序列化为本模式。
    #[serde(alias = "dangerously_bypass_all")]
    Yolo,
}

/// 策略引擎在工具执行前给出的判定结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum PolicyDecision {
    /// 直接放行，无需打扰用户。
    Allow,
    /// 挂起当前工具调用，向外发射 `ApprovalRequested` 事件等待人类确认。
    Ask {
        /// 展示给用户的审批提示原因。
        reason: String,
    },
    /// 明确拒绝，并将拒绝原因以可恢复工具错误反馈给模型，帮助模型调整方案。
    Deny {
        /// 返回给模型并写入审计日志的拒绝说明。
        reason: String,
    },
}

/// 操作员（或上层自动化审批器）在收到 `ApprovalRequested` 后给出的审批决议。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum ApprovalDecision {
    /// 仅放行本次调用。
    ApproveOnce,
    /// 放行本次调用，并在当前会话内后续自动放行同名工具（仍受显式 `Deny` / `HardDeny` 约束）。
    ApproveForSession,
    /// 放行本次调用，并在当前会话内后续自动放行同一工具下匹配指定作用域模式的调用
    /// （例如 `shell_exec` 仅放行 `"cargo test *"`，仍受 `Deny` / `HardDeny` 与无链式元字符约束）。
    ApprovePatternForSession {
        /// 会话级作用域模式（例如 `"cargo test *"`）。
        pattern: String,
    },
    /// 拒绝本次调用，并可附带原因引导模型修正下一步行为。
    Deny {
        /// 可选的补充说明，会作为错误上下文反馈给模型。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
}

/// 由执行内核针对单次人工审批请求统一计算出的可用审批选项与会话授权范围。
///
/// 前端（TUI / REPL / SDK）只需直接渲染这些选项并回传用户选择，无需再自行判断工具类型或构造作用域。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalOptions {
    /// 允许会话级放行时对应的决议（`ApproveForSession` 或细粒度 `ApprovePatternForSession`）；
    /// 若该调用不支持会话级放行（如复合/联网/解释器 Shell 命令），为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_decision: Option<ApprovalDecision>,
    /// 细粒度会话级授权作用域标签（例如 `"cargo test *"`），用于前端展示。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_scope: Option<String>,
    /// 是否允许通过本次审批切换到 `PolicyMode::AutoEdit` 并放行本次调用（只读锁定会话为 `false`）。
    #[serde(default = "default_true")]
    pub allow_auto_edit: bool,
}

impl Default for ApprovalOptions {
    fn default() -> Self {
        Self {
            session_decision: Some(ApprovalDecision::ApproveForSession),
            session_scope: None,
            allow_auto_edit: true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_mode_defaults_to_standard_and_round_trips() {
        assert_eq!(PolicyMode::default(), PolicyMode::Standard);

        for mode in [
            PolicyMode::Standard,
            PolicyMode::Plan,
            PolicyMode::AutoEdit,
            PolicyMode::BypassApprovals,
            PolicyMode::Yolo,
        ] {
            let encoded = serde_json::to_string(&mode).unwrap();
            let decoded: PolicyMode = serde_json::from_str(&encoded).unwrap();
            assert_eq!(mode, decoded);
        }

        // 历史 JSONL 兼容："dangerously_bypass_all" 反序列化为 PolicyMode::Yolo
        let legacy: PolicyMode = serde_json::from_str(r#""dangerously_bypass_all""#).unwrap();
        assert_eq!(legacy, PolicyMode::Yolo);
    }

    #[test]
    fn approval_decision_pattern_variant_round_trips_cleanly() {
        for decision in [
            ApprovalDecision::ApproveOnce,
            ApprovalDecision::ApproveForSession,
            ApprovalDecision::ApprovePatternForSession {
                pattern: "cargo test *".to_owned(),
            },
            ApprovalDecision::Deny {
                reason: Some("nope".to_owned()),
            },
        ] {
            let encoded = serde_json::to_string(&decision).unwrap();
            let decoded: ApprovalDecision = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decision, decoded);
        }
    }
}

/// Delegated review metadata. The final operator decision may differ on fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewAudit {
    pub approval_id: crate::ApprovalId,
    pub reviewer: String,
    pub kind: ApprovalKind,
    pub outcome: ReviewOutcome,
    pub reason: String,
    pub latency_ms: u64,
    pub usage: crate::TokenUsage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalKind {
    ToolCall,
    NetworkAccess,
    ProtectedPath,
    SandboxOverride,
    SandboxRetry,
    SandboxBypass,
    Restricted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewOutcome {
    ApproveOnce,
    Deny,
    Escalate,
    Timeout,
    Error,
    Restricted,
    Stale,
}

impl std::fmt::Display for ReviewAudit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} · {:?} ({}ms) {}",
            self.reviewer, self.outcome, self.latency_ms, self.reason
        )
    }
}
