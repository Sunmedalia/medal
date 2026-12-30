//! 可自定义图形化底部状态栏：支持多布局、模块开关排序及条状图/圆圈图/圆点图仪表盘。

use medal_core::ThinkingMode;
use medal_protocol::{PolicyMode, SessionId, TokenUsage};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use serde::{Deserialize, Serialize};

use crate::theme::ThemePalette;
use crate::transcript::allocate_stacked_cells;
use crate::wrap::{
    compact_model_display, display_width, truncate_line_to_width, truncate_str_to_width,
};

const DEFAULT_MODEL_MAX_WIDTH: usize = 26;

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
                    StatusItemKind::Model,
                    StatusItemKind::Effort,
                    StatusItemKind::Context,
                    StatusItemKind::Tokens,
                    StatusItemKind::Cost,
                ],
                right: Vec::new(),
                second_left: vec![
                    StatusItemKind::Workspace,
                    StatusItemKind::Git,
                    StatusItemKind::Session,
                    StatusItemKind::ScreenMode,
                ],
                second_right: Vec::new(),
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
                    StatusItemKind::Model,
                    StatusItemKind::Effort,
                    StatusItemKind::Context,
                    StatusItemKind::Tokens,
                    StatusItemKind::Cost,
                ],
                right: Vec::new(),
                second_left: vec![
                    StatusItemKind::Workspace,
                    StatusItemKind::Git,
                    StatusItemKind::Session,
                    StatusItemKind::ScreenMode,
                ],
                second_right: Vec::new(),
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
                    StatusItemKind::Model,
                    StatusItemKind::Context,
                ],
                right: Vec::new(),
                second_left: vec![
                    StatusItemKind::Workspace,
                    StatusItemKind::Git,
                    StatusItemKind::ScreenMode,
                ],
                second_right: Vec::new(),
                context_style: ContextChartStyle::Ring,
                context_bar_width: 6,
                context_show_tokens: false,
                effort_style: EffortChartStyle::Text,
                tokens_style: TokenChartStyle::Total,
            },
            StatusBarPreset::Compact => Self {
                enabled: true,
                layout: StatusBarLayout::SingleLine,
                left: vec![
                    StatusItemKind::Mode,
                    StatusItemKind::Model,
                    StatusItemKind::Effort,
                    StatusItemKind::Context,
                    StatusItemKind::Tokens,
                    StatusItemKind::Cost,
                ],
                right: Vec::new(),
                second_left: vec![
                    StatusItemKind::Workspace,
                    StatusItemKind::Git,
                    StatusItemKind::Session,
                    StatusItemKind::ScreenMode,
                ],
                second_right: Vec::new(),
                context_style: ContextChartStyle::Dots,
                context_bar_width: 6,
                context_show_tokens: false,
                effort_style: EffortChartStyle::Dots,
                tokens_style: TokenChartStyle::Bar,
            },
        }
    }

    /// 识别当前配置所属的预设（兼容旧配置中拆分的 `right`/`second_right` 槽位）。
    pub fn matching_preset(&self) -> Option<StatusBarPreset> {
        let row1 = merged_row_items(&self.left, &self.right);
        let row2 = merged_row_items(&self.second_left, &self.second_right);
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
                || row2 == merged_row_items(&preset.second_left, &preset.second_right);
            self.enabled == preset.enabled
                && self.layout == preset.layout
                && row1 == merged_row_items(&preset.left, &preset.right)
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
    /// 累计预估费用（美元）。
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

/// 根据状态栏配置与当前交互状态计算应占终端行数（`0` / `1` / `2`）。
pub fn desired_status_bar_height(
    cfg: &StatusBarConfig,
    has_overlay: bool,
    ctrl_c_armed: bool,
    esc_armed: bool,
) -> u16 {
    if has_overlay {
        return 0;
    }
    if ctrl_c_armed || esc_armed {
        return 1;
    }
    if !cfg.enabled {
        return 0;
    }
    match cfg.layout {
        StatusBarLayout::SingleLine => 1,
        StatusBarLayout::TwoLine => 2,
    }
}

/// 将自定义底部状态栏渲染进给定 `area`（支持 1 行与 2 行自适应）。
pub fn render_status_bar(
    cfg: &StatusBarConfig,
    view: &StatusBarView<'_>,
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if view.ctrl_c_armed || view.esc_armed {
        let msg = if view.ctrl_c_armed {
            "  Ctrl+C again to exit"
        } else {
            "  Esc again to rewind"
        };
        truncate_line_to_width(&Line::from(Span::styled(msg, theme.warn)), area.width)
            .render(Rect::new(area.x, area.y, area.width, 1), buf);
        return;
    }
    if !cfg.enabled {
        return;
    }

    render_status_row(
        &cfg.left,
        &cfg.right,
        cfg,
        view,
        Rect::new(area.x, area.y, area.width, 1),
        buf,
        theme,
        false,
    );

    if cfg.layout == StatusBarLayout::TwoLine && area.height >= 2 {
        render_status_row(
            &cfg.second_left,
            &cfg.second_right,
            cfg,
            view,
            Rect::new(area.x, area.y.saturating_add(1), area.width, 1),
            buf,
            theme,
            false,
        );
    }
}

/// 在 `/statusbar` 定制浮窗顶部渲染实时预览效果（空闲零消耗时自动填充示例数据以便直观预览图表）。
pub fn render_status_bar_preview(
    cfg: &StatusBarConfig,
    live_view: &StatusBarView<'_>,
    area: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if !cfg.enabled {
        let msg = "  Status bar hidden (toggle Enabled below to show)";
        truncate_line_to_width(&Line::from(Span::styled(msg, theme.dim)), area.width)
            .render(Rect::new(area.x, area.y, area.width, 1), buf);
        return;
    }
    let sample_usage = if live_view.cumulative_usage.total_input_tokens() == 0
        && live_view.cumulative_usage.output_tokens == 0
    {
        TokenUsage {
            input_tokens: 4_000,
            cache_read_tokens: 8_400,
            cache_write_tokens: 0,
            output_tokens: 3_200,
        }
    } else {
        live_view.cumulative_usage
    };
    let preview_window = if live_view.context_window == 0 {
        200_000
    } else {
        live_view.context_window
    };
    let preview_pct = if live_view.context_utilization_percent == 0 {
        42
    } else {
        live_view.context_utilization_percent
    };
    let preview_est = if live_view.context_estimated_tokens == 0 {
        preview_window.saturating_mul(u64::from(preview_pct)) / 100
    } else {
        live_view.context_estimated_tokens
    };
    let preview = StatusBarView {
        context_utilization_percent: preview_pct,
        context_estimated_tokens: preview_est,
        context_window: preview_window,
        cumulative_usage: sample_usage,
        estimated_cost_usd: live_view
            .estimated_cost_usd
            .filter(|c| c.is_finite() && *c > 0.0)
            .or(Some(0.042)),
        ctrl_c_armed: false,
        esc_armed: false,
        ..live_view.clone()
    };

    render_status_row(
        &cfg.left,
        &cfg.right,
        cfg,
        &preview,
        Rect::new(area.x, area.y, area.width, 1),
        buf,
        theme,
        true,
    );
    if cfg.layout == StatusBarLayout::TwoLine && area.height >= 2 {
        render_status_row(
            &cfg.second_left,
            &cfg.second_right,
            cfg,
            &preview,
            Rect::new(area.x, area.y.saturating_add(1), area.width, 1),
            buf,
            theme,
            true,
        );
    }
}

#[expect(clippy::too_many_arguments, reason = "internal status row compositor")]
fn render_status_row(
    left_kinds: &[StatusItemKind],
    right_kinds: &[StatusItemKind],
    cfg: &StatusBarConfig,
    view: &StatusBarView<'_>,
    row_rect: Rect,
    buf: &mut Buffer,
    theme: &ThemePalette,
    is_preview: bool,
) {
    let w = usize::from(row_rect.width);
    if w == 0 {
        return;
    }
    let (mut line_spans, mut used, avail) = if w <= 8 {
        (Vec::new(), 0usize, w)
    } else {
        (vec![Span::raw("  ")], 2usize, w.saturating_sub(2))
    };
    let merged = merged_row_items(left_kinds, right_kinds);
    let model_budget = compute_row_model_budget(&merged, cfg, view, theme, is_preview, avail);

    let mut count = 0usize;
    for kind in merged {
        let Some(spans) = format_status_item(kind, cfg, view, theme, is_preview, model_budget)
        else {
            continue;
        };
        let block_w: usize = spans
            .iter()
            .map(|s| display_width(s.content.as_ref()))
            .sum();
        let needed = if count == 0 {
            block_w
        } else {
            2usize.saturating_add(block_w)
        };
        if count > 0 && used.saturating_add(needed) > avail {
            continue;
        }
        if count > 0 {
            line_spans.push(Span::styled("  ", theme.dim));
            used = used.saturating_add(2);
        }
        line_spans.extend(spans);
        used = used.saturating_add(block_w);
        count += 1;
    }
    if count == 0 {
        return;
    }

    truncate_line_to_width(&Line::from(line_spans), row_rect.width).render(row_rect, buf);
}

fn compute_row_model_budget(
    kinds: &[StatusItemKind],
    cfg: &StatusBarConfig,
    view: &StatusBarView<'_>,
    theme: &ThemePalette,
    is_preview: bool,
    avail: usize,
) -> usize {
    let Some(model_pos) = kinds.iter().position(|&k| k == StatusItemKind::Model) else {
        return DEFAULT_MODEL_MAX_WIDTH;
    };
    let mut widths: Vec<(usize, usize)> = Vec::new();
    for (idx, &k) in kinds.iter().enumerate() {
        if k == StatusItemKind::Model {
            continue;
        }
        if let Some(spans) =
            format_status_item(k, cfg, view, theme, is_preview, DEFAULT_MODEL_MAX_WIDTH)
        {
            let block_w: usize = spans
                .iter()
                .map(|s| display_width(s.content.as_ref()))
                .sum();
            widths.push((idx, block_w));
        }
    }

    loop {
        let non_model_sum: usize = widths.iter().map(|(_, w)| *w).sum();
        let visible_blocks = widths.len().saturating_add(1);
        let used_without_model = non_model_sum.saturating_add(visible_blocks.saturating_mul(2));
        let rem = avail.saturating_sub(used_without_model);
        if rem >= 8 {
            return DEFAULT_MODEL_MAX_WIDTH.min(rem);
        }
        if let Some((last_idx, _)) = widths.last().copied()
            && last_idx > model_pos
        {
            widths.pop();
            continue;
        }
        return DEFAULT_MODEL_MAX_WIDTH.min(rem.max(8));
    }
}

fn format_status_item(
    kind: StatusItemKind,
    cfg: &StatusBarConfig,
    view: &StatusBarView<'_>,
    theme: &ThemePalette,
    is_preview: bool,
    model_max_width: usize,
) -> Option<Vec<Span<'static>>> {
    match kind {
        StatusItemKind::Mode => {
            let (mode, style) = theme.policy_badge(view.policy_mode);
            Some(vec![Span::styled(mode, style)])
        }
        StatusItemKind::Sandbox => {
            if view.sandbox_enabled {
                None
            } else {
                Some(vec![Span::styled("sandbox off", theme.warn)])
            }
        }
        StatusItemKind::Model => {
            if view.provider_ready {
                Some(vec![Span::styled(
                    compact_model_display(view.model_id, model_max_width),
                    theme.dim,
                )])
            } else {
                Some(vec![Span::styled("No API key", theme.warn)])
            }
        }
        StatusItemKind::Effort => {
            if !view.provider_ready && !is_preview {
                return None;
            }
            Some(render_effort_widget(
                view.thinking,
                view.effort,
                cfg.effort_style,
                theme,
            ))
        }
        StatusItemKind::Context => {
            let pct = view.context_utilization_percent;
            if pct == 0 && !is_preview {
                return None;
            }
            Some(render_context_widget(
                pct,
                view.context_estimated_tokens,
                view.context_window,
                cfg,
                theme,
            ))
        }
        StatusItemKind::Tokens => {
            render_tokens_widget(view.cumulative_usage, cfg.tokens_style, theme)
        }
        StatusItemKind::Cost => view
            .estimated_cost_usd
            .filter(|c| c.is_finite() && *c > 0.0)
            .map(|cost| vec![Span::styled(format!("${cost:.3}"), theme.dim)]),
        StatusItemKind::Workspace => Some(vec![Span::styled(
            format!("⌂ {}", truncate_str_to_width(view.workspace_name, 18)),
            theme.dim,
        )]),
        StatusItemKind::Git => view
            .git_branch
            .filter(|b| !b.is_empty())
            .map(|b| vec![Span::styled(format!("⎇ {b}"), theme.dim)]),
        StatusItemKind::Session => {
            let s = view.session_id.to_string();
            Some(vec![Span::styled(
                format!("#{}", &s[..s.len().min(6)]),
                theme.dim,
            )])
        }
        StatusItemKind::ScreenMode => {
            let (lbl, st) = if view.is_fullscreen {
                ("FULL", theme.info)
            } else {
                ("INLINE", theme.dim)
            };
            Some(vec![Span::styled(lbl, st)])
        }
        StatusItemKind::BackgroundJobs => {
            if let Some(summary) = view.bg_jobs_summary.filter(|s| !s.trim().is_empty()) {
                Some(vec![Span::styled(
                    format!("⚙ {}", truncate_str_to_width(summary, 20)),
                    theme.info,
                )])
            } else if view.bg_job_count > 0 {
                let label = if view.bg_job_count == 1 {
                    "⚙ 1 bg".to_owned()
                } else {
                    format!("⚙ {} bg", view.bg_job_count)
                };
                Some(vec![Span::styled(label, theme.info)])
            } else {
                None
            }
        }
        StatusItemKind::Help => None,
    }
}

/// 渲染上下文窗口占用图形指示器（支持条状图、圆圈图、圆点图、刻度条与纯文本）。
pub fn render_context_widget(
    pct: u8,
    estimated_tokens: u64,
    window: u64,
    cfg: &StatusBarConfig,
    theme: &ThemePalette,
) -> Vec<Span<'static>> {
    let clamped = pct.min(100);
    let fill_style = if clamped >= 85 {
        theme.ctx_danger
    } else if clamped >= 70 {
        theme.ctx_warn
    } else {
        theme.ctx_ok
    };
    let bar_w = usize::from(cfg.context_bar_width.clamp(4, 16));
    let mut spans = match cfg.context_style {
        ContextChartStyle::Bar => render_smooth_bar(clamped, bar_w, fill_style, theme),
        ContextChartStyle::Ring => {
            let glyph = match clamped {
                0 => "○",
                1..=30 => "◔",
                31..=60 => "◑",
                61..=89 => "◕",
                _ => "●",
            };
            vec![
                Span::styled(glyph, fill_style),
                Span::styled(format!(" {clamped}%"), theme.dim),
            ]
        }
        ContextChartStyle::Dots => {
            let filled = if clamped == 0 {
                0
            } else {
                usize::from(clamped).div_ceil(20).min(5)
            };
            let empty = 5usize.saturating_sub(filled);
            vec![
                Span::styled("●".repeat(filled), fill_style),
                Span::styled("○".repeat(empty), theme.gauge_track),
                Span::styled(format!(" {clamped}%"), theme.dim),
            ]
        }
        ContextChartStyle::Gauge => {
            let filled = usize::from(clamped) * bar_w / 100;
            let rem = (usize::from(clamped) * bar_w) % 100;
            let has_tip = clamped > 0 && filled < bar_w && (filled == 0 || rem >= 50);
            let empty = bar_w
                .saturating_sub(filled)
                .saturating_sub(usize::from(has_tip));
            let mut v = Vec::new();
            if filled > 0 {
                v.push(Span::styled("━".repeat(filled), fill_style));
            }
            if has_tip {
                v.push(Span::styled("╸", fill_style));
            }
            if empty > 0 {
                v.push(Span::styled("─".repeat(empty), theme.gauge_track));
            }
            v.push(Span::styled(format!(" {clamped}%"), theme.dim));
            v
        }
        ContextChartStyle::Text => vec![Span::styled(format!("{clamped}% ctx"), fill_style)],
    };

    if cfg.context_show_tokens && window > 0 {
        spans.push(Span::styled(
            format!(
                " ({}/{})",
                compact_tokens(estimated_tokens),
                compact_tokens(window)
            ),
            theme.dim,
        ));
    }
    spans
}

fn render_smooth_bar(
    pct: u8,
    bar_w: usize,
    fill_style: ratatui::style::Style,
    theme: &ThemePalette,
) -> Vec<Span<'static>> {
    const PARTIALS: [&str; 8] = ["", "▏", "▎", "▍", "▌", "▋", "▊", "▉"];
    let total_eighths = bar_w.saturating_mul(8);
    let mut filled_eighths = usize::from(pct).saturating_mul(total_eighths) / 100;
    if pct > 0 && filled_eighths == 0 {
        filled_eighths = 1;
    }
    let full = (filled_eighths / 8).min(bar_w);
    let partial = if full < bar_w { filled_eighths % 8 } else { 0 };
    let has_partial = partial > 0;
    let empty = bar_w
        .saturating_sub(full)
        .saturating_sub(usize::from(has_partial));

    let mut spans = Vec::new();
    if full > 0 {
        spans.push(Span::styled("█".repeat(full), fill_style));
    }
    if has_partial {
        spans.push(Span::styled(PARTIALS[partial], fill_style));
    }
    if empty > 0 {
        spans.push(Span::styled("░".repeat(empty), theme.gauge_track));
    }
    spans.push(Span::styled(format!(" {pct}%"), theme.dim));
    spans
}

/// 将推理强度字符串解析为 `0..=5` 档位（`0=off`, `1=low`, `2=medium`, `3=high`, `4=xhigh`, `5=max`）。
pub fn effort_level_from_str(raw: &str) -> usize {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" | "disabled" | "none" => 0,
        "low" => 1,
        "high" => 3,
        "xhigh" | "x-high" => 4,
        "max" => 5,
        // medium / med / fallback
        _ => 2,
    }
}

/// 解析思考模式与强度文本为 `(档位 0..=5, 展示标签)`。
pub fn effort_level_and_label(thinking: ThinkingMode, effort: Option<&str>) -> (usize, String) {
    match thinking {
        ThinkingMode::Disabled => (0, "off".to_owned()),
        ThinkingMode::Budget { budget_tokens } => {
            let lvl = if budget_tokens < 2_048 {
                1
            } else if budget_tokens < 8_192 {
                2
            } else if budget_tokens < 16_384 {
                3
            } else if budget_tokens < 32_768 {
                4
            } else {
                5
            };
            (lvl, format!("b:{budget_tokens}"))
        }
        ThinkingMode::Adaptive { .. } => {
            let text = effort.unwrap_or("medium");
            (effort_level_from_str(text), text.to_owned())
        }
    }
}

/// 渲染推理 Effort 图形指示（按不同档位区分颜色、修饰符与图形徽标）。
pub fn render_effort_widget(
    thinking: ThinkingMode,
    effort: Option<&str>,
    style: EffortChartStyle,
    theme: &ThemePalette,
) -> Vec<Span<'static>> {
    let (level, label) = effort_level_and_label(thinking, effort);
    let (icon, meter_style, label_style) = theme.effort_badge(level);

    match style {
        EffortChartStyle::Dots => {
            let mut v = Vec::new();
            if level > 0 {
                v.push(Span::styled("●".repeat(level), meter_style));
            }
            if level < 5 {
                v.push(Span::styled("○".repeat(5 - level), theme.gauge_track));
            }
            v.push(Span::styled(format!(" {label}"), label_style));
            v
        }
        EffortChartStyle::Bars => {
            const BARS: [&str; 5] = ["▁", "▂", "▃", "▄", "▅"];
            let mut v = Vec::new();
            let active: String = BARS[..level].concat();
            let rest: String = BARS[level..].concat();
            if !active.is_empty() {
                v.push(Span::styled(active, meter_style));
            }
            if !rest.is_empty() {
                v.push(Span::styled(rest, theme.gauge_track));
            }
            v.push(Span::styled(format!(" {label}"), label_style));
            v
        }
        EffortChartStyle::Text => vec![Span::styled(format!("{icon} {label}"), label_style)],
    }
}

/// 渲染累计 Token 消耗指示（支持缓存/输入/输出占比条、紧凑模式、总量与详情）。
pub fn render_tokens_widget(
    usage: TokenUsage,
    style: TokenChartStyle,
    theme: &ThemePalette,
) -> Option<Vec<Span<'static>>> {
    let total_in = usage.total_input_tokens();
    let total_out = usage.output_tokens;
    let total = total_in.saturating_add(total_out);
    if total == 0 {
        return None;
    }
    let hit_pct = usage
        .cache_read_tokens
        .saturating_mul(100)
        .checked_div(total_in)
        .unwrap_or(0);

    let spans = match style {
        TokenChartStyle::Bar => {
            let mut v = vec![Span::styled(
                format!(
                    "↑{} ↓{} ",
                    compact_tokens(total_in),
                    compact_tokens(total_out)
                ),
                theme.dim,
            )];
            v.extend(render_token_stacked_bar(usage, 6, theme));
            v
        }
        TokenChartStyle::Compact => {
            let text = if usage.cache_read_tokens > 0 {
                format!(
                    "↑{} ↓{} ({hit_pct}%⚡)",
                    compact_tokens(total_in),
                    compact_tokens(total_out)
                )
            } else {
                format!(
                    "↑{} ↓{}",
                    compact_tokens(total_in),
                    compact_tokens(total_out)
                )
            };
            vec![Span::styled(text, theme.dim)]
        }
        TokenChartStyle::Total => vec![Span::styled(
            format!("{} tok", compact_tokens(total)),
            theme.dim,
        )],
        TokenChartStyle::Detailed => {
            let text = if usage.cache_read_tokens > 0 {
                format!(
                    "in:{} out:{} {hit_pct}%⚡",
                    compact_tokens(total_in),
                    compact_tokens(total_out)
                )
            } else {
                format!(
                    "in:{} out:{}",
                    compact_tokens(total_in),
                    compact_tokens(total_out)
                )
            };
            vec![Span::styled(text, theme.dim)]
        }
    };
    Some(spans)
}

fn render_token_stacked_bar(
    usage: TokenUsage,
    width: usize,
    theme: &ThemePalette,
) -> Vec<Span<'static>> {
    let cached = usage.cache_read_tokens;
    let uncached_in = usage.input_tokens.saturating_add(usage.cache_write_tokens);
    let out = usage.output_tokens;
    let [c_len, i_len, o_len] = allocate_stacked_cells(&[cached, uncached_in, out], width);

    let mut spans = Vec::new();
    if c_len > 0 {
        spans.push(Span::styled("▓".repeat(c_len), theme.token_cache));
    }
    if i_len > 0 {
        spans.push(Span::styled("█".repeat(i_len), theme.token_in));
    }
    if o_len > 0 {
        spans.push(Span::styled("▒".repeat(o_len), theme.token_out));
    }
    let rem = width.saturating_sub(c_len + i_len + o_len);
    if rem > 0 {
        spans.push(Span::styled("░".repeat(rem), theme.gauge_track));
    }
    spans
}

#[allow(clippy::cast_precision_loss)]
fn compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", (n as f64) / 1_000.0)
    } else {
        n.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_view() -> StatusBarView<'static> {
        StatusBarView {
            policy_mode: PolicyMode::AutoEdit,
            sandbox_enabled: true,
            model_id: "claude-sonnet-5-6",
            provider_ready: true,
            thinking: ThinkingMode::Adaptive {
                display: medal_core::ThinkingDisplay::Summarized,
            },
            effort: Some("high"),
            context_utilization_percent: 42,
            context_estimated_tokens: 84_000,
            context_window: 200_000,
            cumulative_usage: TokenUsage {
                input_tokens: 4_000,
                cache_read_tokens: 8_400,
                cache_write_tokens: 0,
                output_tokens: 3_200,
            },
            estimated_cost_usd: Some(0.042),
            workspace_name: "medal",
            git_branch: Some("main"),
            session_id: SessionId::new(),
            bg_job_count: 0,
            bg_jobs_summary: None,
            is_fullscreen: false,
            ctrl_c_armed: false,
            esc_armed: false,
        }
    }

    fn render_row_text(
        cfg: &StatusBarConfig,
        view: &StatusBarView<'_>,
        w: u16,
        h: u16,
        color: bool,
    ) -> Vec<String> {
        let theme = ThemePalette::adaptive(color);
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        render_status_bar(cfg, view, area, &mut buf, &theme);
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf.cell((x, y)).map_or(" ", ratatui::buffer::Cell::symbol))
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    #[test]
    fn renders_all_chart_styles_monochrome_and_two_line_without_overflow() {
        let view = test_view();
        for style in [
            ContextChartStyle::Bar,
            ContextChartStyle::Ring,
            ContextChartStyle::Dots,
            ContextChartStyle::Gauge,
            ContextChartStyle::Text,
        ] {
            let mut cfg = StatusBarConfig {
                context_style: style,
                effort_style: EffortChartStyle::Bars,
                tokens_style: TokenChartStyle::Bar,
                ..StatusBarConfig::from_preset(StatusBarPreset::Rich)
            };
            for color in [true, false] {
                for w in [36u16, 52, 80, 120] {
                    let rows = render_row_text(&cfg, &view, w, 2, color);
                    assert_eq!(rows.len(), 2);
                    for row in rows {
                        assert!(display_width(&row) <= usize::from(w));
                    }
                }
            }
            cfg.layout = StatusBarLayout::SingleLine;
            let row = &render_row_text(&cfg, &view, 100, 1, true)[0];
            assert!(row.contains("42%"), "{row}");
            assert!(row.contains("▁▂▃"), "{row}");
        }
    }

    #[test]
    fn config_roundtrips_json_and_matches_presets() {
        for preset in [
            StatusBarPreset::Balanced,
            StatusBarPreset::Rich,
            StatusBarPreset::Minimal,
            StatusBarPreset::Compact,
        ] {
            let cfg = StatusBarConfig::from_preset(preset);
            assert_eq!(cfg.matching_preset(), Some(preset));
            let json = serde_json::to_string(&cfg).unwrap();
            let decoded: StatusBarConfig = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, cfg);
        }
    }

    #[test]
    fn disabled_status_bar_still_shows_double_tap_prompts_and_preview_notice() {
        let cfg = StatusBarConfig {
            enabled: false,
            ..StatusBarConfig::default()
        };
        assert_eq!(desired_status_bar_height(&cfg, false, false, false), 0);
        assert_eq!(desired_status_bar_height(&cfg, false, true, false), 1);
        assert_eq!(desired_status_bar_height(&cfg, false, false, true), 1);

        let mut view = test_view();
        view.ctrl_c_armed = true;
        let ctrl_c = render_row_text(&cfg, &view, 60, 1, false);
        assert!(ctrl_c[0].contains("Ctrl+C again"), "{ctrl_c:?}");

        view.ctrl_c_armed = false;
        view.esc_armed = true;
        let esc = render_row_text(&cfg, &view, 60, 1, false);
        assert!(esc[0].contains("Esc again"), "{esc:?}");

        let area = Rect::new(0, 0, 72, 1);
        let mut buf = Buffer::empty(area);
        render_status_bar_preview(
            &cfg,
            &test_view(),
            area,
            &mut buf,
            &ThemePalette::adaptive(false),
        );
        let preview: String = (0..area.width)
            .filter_map(|x| buf.cell((x, 0)).map(ratatui::buffer::Cell::symbol))
            .collect();
        assert!(preview.contains("Status bar hidden"), "{preview}");
    }

    #[test]
    fn narrow_width_prunes_right_before_left_and_ignores_non_finite_cost() {
        let cfg = StatusBarConfig {
            left: vec![StatusItemKind::Workspace],
            right: vec![
                StatusItemKind::Context,
                StatusItemKind::Cost,
                StatusItemKind::ScreenMode,
            ],
            ..StatusBarConfig::default()
        };
        let mut view = test_view();
        view.estimated_cost_usd = Some(f64::INFINITY);
        let row = &render_row_text(&cfg, &view, 32, 1, false)[0];
        assert!(row.contains("medal"), "{row}");
        assert!(row.contains("42%"), "{row}");
        assert!(!row.contains("INLINE"), "{row}");
        assert!(!row.contains("inf"), "{row}");
    }

    #[test]
    fn high_cache_hit_token_bar_preserves_nonzero_uncached_and_help_is_omitted() {
        assert!(!StatusItemKind::ALL.contains(&StatusItemKind::Help));
        for preset in [
            StatusBarPreset::Balanced,
            StatusBarPreset::Rich,
            StatusBarPreset::Minimal,
            StatusBarPreset::Compact,
        ] {
            let cfg = StatusBarConfig::from_preset(preset);
            assert!(
                !cfg.left
                    .iter()
                    .chain(cfg.right.iter())
                    .chain(cfg.second_left.iter())
                    .chain(cfg.second_right.iter())
                    .any(|&k| k == StatusItemKind::Help)
            );
        }

        let legacy_json = r#"{
            "right": ["context", "tokens", "cost", "help"]
        }"#;
        let parsed: StatusBarConfig = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.matching_preset(), Some(StatusBarPreset::Balanced));
        let view = test_view();
        let parsed_row = &render_row_text(&parsed, &view, 100, 1, false)[0];
        assert!(!parsed_row.contains("/help"), "{parsed_row}");

        let explicit_help = StatusBarConfig {
            right: vec![StatusItemKind::Help],
            ..StatusBarConfig::default()
        };
        let explicit_row = &render_row_text(&explicit_help, &view, 100, 1, false)[0];
        assert!(!explicit_row.contains("/help"), "{explicit_row}");

        let bar = render_token_stacked_bar(
            TokenUsage {
                input_tokens: 1_000,
                cache_read_tokens: 95_000,
                cache_write_tokens: 0,
                output_tokens: 1_000,
            },
            5,
            &ThemePalette::adaptive(false),
        );
        let glyphs: String = bar.iter().map(|s| s.content.as_ref()).collect();
        assert!(glyphs.contains('▓'), "{glyphs}");
        assert!(glyphs.contains('█'), "{glyphs}");
        assert!(glyphs.contains('▒'), "{glyphs}");
    }

    #[test]
    fn git_branch_renders_in_full_without_18_char_truncation() {
        let mut view = test_view();
        let branch = "feat/tui-fullscreen-statusbar-slash-ux";
        view.git_branch = Some(branch);

        let single_cfg = StatusBarConfig {
            left: vec![
                StatusItemKind::Mode,
                StatusItemKind::Model,
                StatusItemKind::Effort,
                StatusItemKind::Git,
                StatusItemKind::Workspace,
            ],
            right: vec![StatusItemKind::Context],
            effort_style: EffortChartStyle::Bars,
            ..StatusBarConfig::default()
        };
        let single_row = &render_row_text(&single_cfg, &view, 140, 1, false)[0];
        assert!(single_row.contains(&format!("⎇ {branch}")), "{single_row}");
        assert!(single_row.contains("⌂ medal"), "{single_row}");
        assert!(!single_row.contains("/help"), "{single_row}");

        let rich_cfg = StatusBarConfig::from_preset(StatusBarPreset::Rich);
        let rich_rows = render_row_text(&rich_cfg, &view, 100, 2, false);
        assert!(
            rich_rows[1].contains(&format!("⎇ {branch}")),
            "{rich_rows:?}"
        );
        assert!(rich_rows[1].contains("⌂ medal"), "{rich_rows:?}");
        assert!(!rich_rows.join("\n").contains("/help"), "{rich_rows:?}");

        let narrow_row = &render_row_text(&single_cfg, &view, 40, 1, false)[0];
        assert!(display_width(narrow_row) <= 40, "{narrow_row}");
    }

    #[test]
    fn long_vendor_prefixed_model_strips_vendor_to_preserve_model_and_effort() {
        let cfg = StatusBarConfig::default();
        let mut view = test_view();
        view.model_id = "workbuddy-ai/deepseek-v4.1-flash";
        let wide_row = &render_row_text(&cfg, &view, 100, 1, false)[0];
        assert!(wide_row.contains("deepseek-v4.1-flash"), "{wide_row}");
        assert!(!wide_row.contains("workbuddy-ai/"), "{wide_row}");

        view.model_id = "openai/gpt-6.3-astra";
        view.cumulative_usage = TokenUsage::default();
        view.estimated_cost_usd = None;
        let mid_row = &render_row_text(&cfg, &view, 58, 1, false)[0];
        assert!(mid_row.contains("gpt-6.3-astra"), "{mid_row}");
        assert!(!mid_row.contains("openai/"), "{mid_row}");
        assert!(mid_row.contains("high"), "{mid_row}");

        let tight_view = test_view();
        let narrow_row = &render_row_text(
            &cfg,
            &StatusBarView {
                model_id: "openai/gpt-6.3-astra",
                ..tight_view
            },
            56,
            1,
            false,
        )[0];
        assert!(narrow_row.contains("gp"), "{narrow_row}");
        assert!(!narrow_row.contains("openai/"), "{narrow_row}");

        view.model_id = "openai/gpt-5";
        let short_row = &render_row_text(&cfg, &view, 100, 1, false)[0];
        assert!(short_row.contains("openai/gpt-5"), "{short_row}");
    }

    #[test]
    fn effort_levels_render_with_pairwise_distinct_styles_and_badges() {
        let levels = ["off", "low", "medium", "high", "xhigh", "max"];
        for color in [true, false] {
            let theme = ThemePalette::adaptive(color);
            for style in [
                EffortChartStyle::Dots,
                EffortChartStyle::Bars,
                EffortChartStyle::Text,
            ] {
                let mut rendered = Vec::new();
                for effort in levels {
                    let mode = if effort == "off" {
                        ThinkingMode::Disabled
                    } else {
                        ThinkingMode::Adaptive {
                            display: medal_core::ThinkingDisplay::Summarized,
                        }
                    };
                    let spans = render_effort_widget(mode, Some(effort), style, &theme);
                    let label_span = spans.last().unwrap();
                    let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
                    rendered.push((effort, text, label_span.style));
                }

                for i in 0..rendered.len() {
                    for j in (i + 1)..rendered.len() {
                        assert_ne!(
                            rendered[i].1, rendered[j].1,
                            "text must differ between {} and {} ({style:?})",
                            rendered[i].0, rendered[j].0
                        );
                        if color {
                            assert_ne!(
                                rendered[i].2, rendered[j].2,
                                "color style must differ between {} and {} ({style:?})",
                                rendered[i].0, rendered[j].0
                            );
                        }
                    }
                }
            }

            // Text 样式使用唯一几何徽标区分 6 档
            let badges: Vec<String> = levels
                .iter()
                .map(|&e| {
                    let mode = if e == "off" {
                        ThinkingMode::Disabled
                    } else {
                        ThinkingMode::Adaptive {
                            display: medal_core::ThinkingDisplay::Summarized,
                        }
                    };
                    render_effort_widget(mode, Some(e), EffortChartStyle::Text, &theme)
                        .into_iter()
                        .map(|s| s.content.into_owned())
                        .collect()
                })
                .collect();
            for (expected, got) in ["◌ off", "◔ low", "◑ medium", "◕ high", "● xhigh", "✦ max"]
                .iter()
                .zip(&badges)
            {
                assert_eq!(got, expected);
            }
        }
    }

    #[test]
    fn items_flow_left_to_right_without_right_edge_gap_including_legacy_right_slot() {
        let view = test_view();
        let cfg = StatusBarConfig::default();
        let row = render_row_text(&cfg, &view, 120, 1, false)[0].clone();

        let effort_pos = row.find("high").expect("effort missing");
        let ctx_pos = row.find("42%").expect("context missing");
        let tok_pos = row.find("↑").expect("tokens missing");
        let cost_pos = row.find("$0.042").expect("cost missing");

        assert!(effort_pos < ctx_pos, "{row}");
        assert!(ctx_pos < tok_pos, "{row}");
        assert!(tok_pos < cost_pos, "{row}");
        // Context 紧跟在 Effort 之后（双空格分隔），不再被推到最右端留出大段空白
        assert!(row[effort_pos..ctx_pos].chars().count() < 20, "{row}");
        assert!(display_width(&row) < 96, "expected trailing space: {row}");

        // 旧配置中把 context/tokens/cost 放在 right 槽位时也按相同顺序靠左依次排列，且不重复
        let legacy = StatusBarConfig {
            left: vec![
                StatusItemKind::Mode,
                StatusItemKind::Sandbox,
                StatusItemKind::BackgroundJobs,
                StatusItemKind::Model,
                StatusItemKind::Effort,
            ],
            right: vec![
                StatusItemKind::Context,
                StatusItemKind::Tokens,
                StatusItemKind::Cost,
            ],
            ..StatusBarConfig::default()
        };
        assert_eq!(legacy.matching_preset(), Some(StatusBarPreset::Balanced));
        let legacy_row = render_row_text(&legacy, &view, 120, 1, false)[0].clone();
        assert_eq!(legacy_row, row);
    }

    #[test]
    fn single_line_preset_narrow_eight_cols_overflow_continue_and_mono_effort() {
        let mut sl = StatusBarConfig::from_preset(StatusBarPreset::Balanced);
        sl.second_left.clear();
        sl.second_right.push(StatusItemKind::Cost);
        assert_eq!(sl.matching_preset(), Some(StatusBarPreset::Balanced));

        // 宽度 8 时不留 2 格左边距；前置超宽项溢出后继续保留后续可放下的短项
        let mut view = test_view();
        view.git_branch = Some("feature/very-long-branch-name-for-overflow");
        let narrow = StatusBarConfig {
            left: vec![StatusItemKind::ScreenMode],
            right: Vec::new(),
            ..StatusBarConfig::default()
        };
        let mut view_fs = test_view();
        view_fs.is_fullscreen = true;
        let row8 = render_row_text(&narrow, &view_fs, 8, 1, false)[0].clone();
        assert_eq!(row8, "FULL");

        let overflow_cfg = StatusBarConfig {
            left: vec![
                StatusItemKind::Model,
                StatusItemKind::Git,
                StatusItemKind::Cost,
            ],
            right: Vec::new(),
            ..StatusBarConfig::default()
        };
        let row36 = render_row_text(&overflow_cfg, &view, 36, 1, false)[0].clone();
        assert!(!row36.contains("very-long-branch"), "{row36:?}");
        assert!(row36.contains("$0.042"), "{row36:?}");

        let mono = ThemePalette::adaptive(false);
        assert_ne!(mono.effort_low, mono.effort_medium);
    }
}
