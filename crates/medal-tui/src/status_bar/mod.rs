//! 可自定义图形化底部状态栏：支持多布局、模块开关排序及条状图/圆圈图/圆点图仪表盘。

mod render;
#[cfg(test)]
mod tests;
mod widgets;

use medal_core::ThinkingMode;
use medal_protocol::{PolicyMode, SessionId, TokenUsage};
use serde::{Deserialize, Serialize};

pub use render::{desired_status_bar_height, render_status_bar, render_status_bar_preview};
pub use widgets::{
    effort_level_and_label, effort_level_from_str, render_context_widget, render_effort_widget,
    render_tokens_widget,
};

/// 状态栏行数布局模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusBarLayout {
    /// 单行紧凑布局（默认）。
    #[default]
    SingleLine,
    /// 双行丰富布局（上下四槽位展示工作区/Git/模式与图形指标）。
    TwoLine,
}

/// 上下文窗口占用指示图形样式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextChartStyle {
    /// 8 阶平滑块进度条（默认，例如 `███▌░░░░ 42%`）。
    #[default]
    Bar,
    /// 5 阶圆圈饼图（`○ ◔ ◑ ◕ ●`）。
    Ring,
    /// 5 枚圆点图（`●●●○○ 42%`）。
    Dots,
    /// 细线刻度条（`━━━╸──── 42%`）。
    Gauge,
    /// 极简纯文本百分比（`42% ctx`）。
    Text,
}

/// 推理 Effort 指示样式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffortChartStyle {
    /// 圆点强度指示（`●●●○○ high`）。
    #[default]
    Dots,
    /// 阶梯信号条（`▁▂▃ high`）。
    Bars,
    /// 纯文本标签（`high`）。
    Text,
}

/// Token 消耗展示样式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenChartStyle {
    /// 带缓存/输入/输出占比条状图（`↑12.4k ↓3.2k ▓▓▓▒░`）。
    Bar,
    /// 紧凑箭头摘要（默认，`↑12.4k ↓3.2k`）。
    #[default]
    Compact,
    /// 单值总量摘要（`15.6k tok`）。
    Total,
    /// 详细数字与缓存命中率（`in:12.4k out:3.2k 68%⚡`）。
    Detailed,
}

/// 可放入状态栏任意槽位的功能模块种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusItemKind {
    /// 权限策略模式徽标（`standard` / `plan` / `auto-edit` 等）。
    Mode,
    /// OS 沙箱关闭警告指示。
    Sandbox,
    /// 当前模型名（或未配置密钥提醒）。
    Model,
    /// 推理思考 Effort 图形或文字指示。
    Effort,
    /// 上下文窗口占用图形与百分比。
    Context,
    /// 累计 Token 消耗与缓存分布。
    Tokens,
    /// 累计预估美元费用。
    Cost,
    /// 当前工作区目录名。
    Workspace,
    /// 当前 Git 分支名。
    Git,
    /// 当前会话短 ID。
    Session,
    /// 当前画面模式徽标（`INLINE` / `FULL`）。
    ScreenMode,
    /// 活跃后台 Shell 任务数量或摘要（如 `⚙ 2 bg`）。
    BackgroundJobs,
    /// 已弃用的 `/help` 快捷键提示（仅保留反序列化兼容，不再渲染或展示于配置界面）。
    Help,
}

impl StatusItemKind {
    /// 全部可配置状态栏模块的稳定清单（供 `/statusbar` 界面枚举与排序）。
    pub const ALL: [Self; 12] = [
        Self::Mode,
        Self::Sandbox,
        Self::BackgroundJobs,
        Self::Model,
        Self::Effort,
        Self::Context,
        Self::Tokens,
        Self::Cost,
        Self::Workspace,
        Self::Git,
        Self::Session,
        Self::ScreenMode,
    ];

    /// 返回面向配置界面的可读名称。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Mode => "Policy Mode",
            Self::Sandbox => "Sandbox Warning",
            Self::BackgroundJobs => "Background Jobs",
            Self::Model => "Active Model",
            Self::Effort => "Thinking Effort",
            Self::Context => "Context Usage",
            Self::Tokens => "Token Usage",
            Self::Cost => "Estimated Cost",
            Self::Workspace => "Workspace Name",
            Self::Git => "Git Branch",
            Self::Session => "Session ID",
            Self::ScreenMode => "Screen Mode",
            Self::Help => "Help Shortcut",
        }
    }
}

/// 一键预设样式方案。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusBarPreset {
    /// 均衡单行布局（条状上下文 + 圆点 Effort）。
    Balanced,
    /// 丰富双行布局（含堆叠 Token 条、工作区、Git、会话 ID 与模式徽标）。
    Rich,
    /// 极简圆圈单行布局（圆圈图上下文 + 核心字段）。
    Minimal,
    /// 紧凑图形单行布局（圆点上下文 + 堆叠 Token 条）。
    Compact,
}

impl StatusBarPreset {
    /// 解析预设名。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "balanced" | "default" => Some(Self::Balanced),
            "rich" | "full" | "two_line" | "twoline" => Some(Self::Rich),
            "minimal" | "min" => Some(Self::Minimal),
            "compact" => Some(Self::Compact),
            _ => None,
        }
    }

    /// 预设展示名称。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Balanced => "Balanced",
            Self::Rich => "Rich (2-row)",
            Self::Minimal => "Minimal",
            Self::Compact => "Compact",
        }
    }
}

fn deserialize_status_items<'de, D>(deserializer: D) -> Result<Vec<StatusItemKind>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let mut items = Vec::<StatusItemKind>::deserialize(deserializer)?;
    items.retain(|&k| k != StatusItemKind::Help);
    Ok(items)
}

/// 底部状态栏完整用户配置（可序列化至 `~/.medal/config.toml` `[tui.status_bar]`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatusBarConfig {
    /// 是否显示底部状态栏。
    pub enabled: bool,
    /// 单行或双行布局。
    pub layout: StatusBarLayout,
    /// 第一行左侧模块列表（按渲染顺序）。
    #[serde(deserialize_with = "deserialize_status_items")]
    pub left: Vec<StatusItemKind>,
    /// 第一行右侧模块列表（按渲染顺序）。
    #[serde(deserialize_with = "deserialize_status_items")]
    pub right: Vec<StatusItemKind>,
    /// 第二行左侧模块列表（仅 `TwoLine` 生效）。
    #[serde(deserialize_with = "deserialize_status_items")]
    pub second_left: Vec<StatusItemKind>,
    /// 第二行右侧模块列表（仅 `TwoLine` 生效）。
    #[serde(deserialize_with = "deserialize_status_items")]
    pub second_right: Vec<StatusItemKind>,
    /// 上下文窗口占用指示图样式。
    pub context_style: ContextChartStyle,
    /// 条状图 / 刻度条宽度（4..=16 列）。
    pub context_bar_width: u8,
    /// 是否在上下文占用旁附带具体 Token 比值（如 `84k/200k`）。
    pub context_show_tokens: bool,
    /// 推理 Effort 指示图样式。
    pub effort_style: EffortChartStyle,
    /// Token 消耗展示样式。
    pub tokens_style: TokenChartStyle,
}

impl Default for StatusBarConfig {
    fn default() -> Self {
        Self::from_preset(StatusBarPreset::Balanced)
    }
}

impl StatusBarConfig {
    /// 根据命名预设生成状态栏配置。
    #[allow(clippy::too_many_lines)]
    pub fn from_preset(preset: StatusBarPreset) -> Self {
        match preset {
            StatusBarPreset::Balanced => Self {
                enabled: true,
                layout: StatusBarLayout::SingleLine,
                left: vec![
                    StatusItemKind::Mode,
                    StatusItemKind::Sandbox,
                    StatusItemKind::BackgroundJobs,
                    StatusItemKind::Git,
                ],
                right: vec![
                    StatusItemKind::Model,
                    StatusItemKind::Effort,
                    StatusItemKind::Context,
                    StatusItemKind::Tokens,
                    StatusItemKind::Cost,
                ],
                second_left: vec![StatusItemKind::Workspace, StatusItemKind::Session],
                second_right: vec![StatusItemKind::ScreenMode],
                context_style: ContextChartStyle::Bar,
                context_bar_width: 8,
                context_show_tokens: false,
                effort_style: EffortChartStyle::Dots,
                tokens_style: TokenChartStyle::Compact,
            },
            StatusBarPreset::Rich => Self {
                enabled: true,
                layout: StatusBarLayout::TwoLine,
                left: vec![
                    StatusItemKind::Mode,
                    StatusItemKind::Sandbox,
                    StatusItemKind::BackgroundJobs,
                ],
                right: vec![
                    StatusItemKind::Model,
                    StatusItemKind::Effort,
                    StatusItemKind::Context,
                ],
                second_left: vec![
                    StatusItemKind::Workspace,
                    StatusItemKind::Git,
                    StatusItemKind::Session,
                ],
                second_right: vec![
                    StatusItemKind::Tokens,
                    StatusItemKind::Cost,
                    StatusItemKind::ScreenMode,
                ],
                context_style: ContextChartStyle::Bar,
                context_bar_width: 10,
                context_show_tokens: true,
                effort_style: EffortChartStyle::Bars,
                tokens_style: TokenChartStyle::Bar,
            },
            StatusBarPreset::Minimal => Self {
                enabled: true,
                layout: StatusBarLayout::SingleLine,
                left: vec![
                    StatusItemKind::Mode,
                    StatusItemKind::Workspace,
                    StatusItemKind::Git,
                ],
                right: vec![StatusItemKind::Model, StatusItemKind::Context],
                second_left: vec![StatusItemKind::Session],
                second_right: vec![StatusItemKind::ScreenMode],
                context_style: ContextChartStyle::Ring,
                context_bar_width: 6,
                context_show_tokens: false,
                effort_style: EffortChartStyle::Text,
                tokens_style: TokenChartStyle::Total,
            },
            StatusBarPreset::Compact => Self {
                enabled: true,
                layout: StatusBarLayout::SingleLine,
                left: vec![StatusItemKind::Mode, StatusItemKind::Workspace],
                right: vec![
                    StatusItemKind::Model,
                    StatusItemKind::Effort,
                    StatusItemKind::Context,
                    StatusItemKind::Tokens,
                    StatusItemKind::Cost,
                ],
                second_left: vec![StatusItemKind::Git, StatusItemKind::Session],
                second_right: vec![StatusItemKind::ScreenMode],
                context_style: ContextChartStyle::Dots,
                context_bar_width: 6,
                context_show_tokens: false,
                effort_style: EffortChartStyle::Dots,
                tokens_style: TokenChartStyle::Bar,
            },
        }
    }

    /// 识别当前配置所属的预设（精确比对左右槽位，并自动过滤已弃用的 `Help` 项）。
    pub fn matching_preset(&self) -> Option<StatusBarPreset> {
        let clean = |items: &[StatusItemKind]| -> Vec<StatusItemKind> {
            let mut out = Vec::with_capacity(items.len());
            for &k in items {
                if k != StatusItemKind::Help && !out.contains(&k) {
                    out.push(k);
                }
            }
            out
        };
        let l1 = clean(&self.left);
        let r1 = clean(&self.right);
        let l2 = clean(&self.second_left);
        let r2 = clean(&self.second_right);
        [
            StatusBarPreset::Balanced,
            StatusBarPreset::Rich,
            StatusBarPreset::Minimal,
            StatusBarPreset::Compact,
        ]
        .into_iter()
        .find(|&p| {
            let preset = Self::from_preset(p);
            let row2_matches = self.layout == StatusBarLayout::SingleLine
                || (l2 == clean(&preset.second_left) && r2 == clean(&preset.second_right));
            self.enabled == preset.enabled
                && self.layout == preset.layout
                && l1 == clean(&preset.left)
                && r1 == clean(&preset.right)
                && row2_matches
                && self.context_style == preset.context_style
                && self.context_bar_width == preset.context_bar_width
                && self.context_show_tokens == preset.context_show_tokens
                && self.effort_style == preset.effort_style
                && self.tokens_style == preset.tokens_style
        })
    }
}

pub(crate) fn merged_row_items(
    left: &[StatusItemKind],
    right: &[StatusItemKind],
) -> Vec<StatusItemKind> {
    let mut out = Vec::with_capacity(left.len().saturating_add(right.len()));
    for &kind in left.iter().chain(right.iter()) {
        if kind != StatusItemKind::Help && !out.contains(&kind) {
            out.push(kind);
        }
    }
    out
}

/// 供状态栏渲染器读取的只读快照视图（解耦纯渲染与完整状态机）。
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct StatusBarView<'a> {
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
