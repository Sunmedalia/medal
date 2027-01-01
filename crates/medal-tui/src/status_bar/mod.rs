//! 可自定义图形化底部状态栏：支持多布局、模块开关排序及条状图/圆圈图/圆点图仪表盘。

mod render;
#[cfg(test)]
mod tests;
mod widgets;

use medal_core::ThinkingMode;
use medal_protocol::{PolicyMode, SessionId, TokenUsage};

pub use render::{desired_status_bar_height, render_status_bar, render_status_bar_preview};
pub use widgets::{
    effort_level_and_label, effort_level_from_str, render_context_widget, render_effort_widget,
    render_tokens_widget,
};

pub use medal_protocol::preferences::{
    ContextChartStyle, EffortChartStyle, StatusBarConfig, StatusBarLayout, StatusBarPreset,
    StatusItemKind, TokenChartStyle,
};

/// 供状态栏渲染器读取的只读快照视图（解耦纯渲染与完整状态机）。
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct StatusBarView<'a> {
    pub approver: Option<&'a str>,
    /// 策略模式。
    pub policy_mode: PolicyMode,
    /// OS 沙箱开关。
    pub sandbox_enabled: bool,
    /// 当前模型 ID。
    pub model_id: &'a str,
    /// 凭据是否就绪。
    pub provider_ready: bool,
    /// 思考配置模式。
    pub thinking: ThinkingMode,
    /// 推理深度文本。
    pub effort: Option<&'a str>,
    /// 上下文占比（`0..=100`）。
    pub context_utilization_percent: u8,
    /// 当前上下文估算 Token 数。
    pub context_estimated_tokens: u64,
    /// 当前上下文窗口上限。
    pub context_window: u64,
    /// 会话累计 Token 用量。
    pub cumulative_usage: TokenUsage,
    /// 累计预估美元费用（美元）。
    pub estimated_cost_usd: Option<f64>,
    /// 工作区展示名。
    pub workspace_name: &'a str,
    /// 当前 Git 分支名。
    pub git_branch: Option<&'a str>,
    /// 当前会话 ID。
    pub session_id: SessionId,
    /// 当前活跃后台 Shell 任务数（为 `0` 时隐藏）。
    pub bg_job_count: usize,
    /// 可选后台任务自定义摘要文本（优先于纯数量展示）。
    pub bg_jobs_summary: Option<&'a str>,
    /// 是否处于全屏工作区模式。
    pub is_fullscreen: bool,
    /// 是否处于双击 Ctrl+C 确认窗。
    pub ctrl_c_armed: bool,
    /// 是否处于双击 Esc 确认窗。
    pub esc_armed: bool,
}
