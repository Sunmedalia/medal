//! Shared serialized preferences for terminal clients.
use serde::{Deserialize, Serialize};
/// 内置终端配色主题预设（可序列化至 `~/.medal/config.toml` `[tui.theme]`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreset {
    /// 自动根据终端 `COLORFGBG` / `COLORTERM` 探测亮暗与真彩能力。
    #[default]
    Auto,
    /// 深色背景终端优化主题。
    Dark,
    /// 浅色背景终端优化主题（深蓝/深青/暗绿/暗红提升对比度）。
    Light,
    /// 高对比度无障碍主题（粗体强调 + 明亮语义色）。
    HighContrast,
    /// 24-bit Truecolor 柔和现代配色主题。
    Truecolor,
}

impl ThemePreset {
    /// 全部内置预设枚举（供配置面板与命令行补全）。
    pub const ALL: [Self; 5] = [
        Self::Auto,
        Self::Dark,
        Self::Light,
        Self::HighContrast,
        Self::Truecolor,
    ];

    /// 从字符串解析主题预设名。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "default" => Some(Self::Auto),
            "dark" => Some(Self::Dark),
            "light" => Some(Self::Light),
            "high_contrast" | "high-contrast" | "hc" => Some(Self::HighContrast),
            "truecolor" | "true_color" | "true-color" | "24bit" => Some(Self::Truecolor),
            _ => None,
        }
    }

    /// 返回面向界面的可读预设名称。
    pub const fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Dark => "Dark",
            Self::Light => "Light",
            Self::HighContrast => "High Contrast",
            Self::Truecolor => "Truecolor",
        }
    }
}

/// `[tui.theme]` 可序列化自定义配色配置。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeConfig {
    /// 基础预设方案。
    pub preset: ThemePreset,
    /// 可选主强调色覆写（支持 `#RRGGBB` 或 ANSI 颜色名）。
    pub accent: Option<String>,
    /// 可选品牌主色覆写。
    pub brand: Option<String>,
    /// 可选成功语义色覆写。
    pub success: Option<String>,
    /// 可选告警语义色覆写。
    pub warn: Option<String>,
    /// 可选错误语义色覆写。
    pub error: Option<String>,
    /// 可选弱化次要文本色覆写。
    pub dim: Option<String>,
}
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
    /// 带缓存/输入/输出占比条状图（`12.4k in 3.2k out ▓▓▓▒░`）。
    Bar,
    /// 紧凑用量摘要（默认，`12.4k in 3.2k out`）。
    #[default]
    Compact,
    /// 单值总量摘要（`15.6k tok`）。
    Total,
    /// 详细数字与缓存命中率（`in:12.4k out:3.2k cache:68%`）。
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
    /// 活跃后台 Shell 任务数量或摘要（如 `2 jobs`）。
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
    /// 均衡单行布局（文字指标与 Token 总量）。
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
    /// 第一行 A 组模块列表（按渲染顺序）。
    #[serde(deserialize_with = "deserialize_status_items")]
    pub left: Vec<StatusItemKind>,
    /// 第一行 B 组模块列表（紧接 A 组）。
    #[serde(deserialize_with = "deserialize_status_items")]
    pub right: Vec<StatusItemKind>,
    /// 第二行 A 组模块列表（仅 `TwoLine` 生效）。
    #[serde(deserialize_with = "deserialize_status_items")]
    pub second_left: Vec<StatusItemKind>,
    /// 第二行 B 组模块列表（仅 `TwoLine` 生效）。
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
                    StatusItemKind::Workspace,
                    StatusItemKind::Git,
                ],
                right: vec![
                    StatusItemKind::Model,
                    StatusItemKind::Effort,
                    StatusItemKind::Context,
                    StatusItemKind::Tokens,
                    StatusItemKind::Cost,
                ],
                second_left: vec![StatusItemKind::Session],
                second_right: vec![StatusItemKind::ScreenMode],
                context_style: ContextChartStyle::Text,
                context_bar_width: 8,
                context_show_tokens: false,
                effort_style: EffortChartStyle::Text,
                tokens_style: TokenChartStyle::Total,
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

    /// 识别当前配置所属的预设（精确比对各组顺序，并自动过滤已弃用的 `Help` 项）。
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
const fn default_peek_command_lines() -> usize {
    10
}

const fn default_peek_output_lines() -> usize {
    24
}

const fn default_peek_output_step() -> usize {
    30
}

const fn default_peek_output_max_lines() -> usize {
    120
}

/// 渐进式工具命令与输出展开行数配置（可序列化并在运行期动态更新）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExpandConfig {
    /// Stage 1 Peek 模式下命令区最大显示行数（默认 10）。
    #[serde(default = "default_peek_command_lines")]
    pub peek_command_lines: usize,
    /// Stage 1 Peek 模式下初始输出显示行数（默认 24）。
    #[serde(default = "default_peek_output_lines")]
    pub peek_output_lines: usize,
    /// 点击 `[+N more]` 每次追加的输出行数步长（默认 30）。
    #[serde(default = "default_peek_output_step")]
    pub peek_output_step: usize,
    /// Stage 1 Peek 模式下输出最大展开行数上限（超过后引导打开 Stage 2 抽屉，默认 120）。
    #[serde(default = "default_peek_output_max_lines")]
    pub peek_output_max_lines: usize,
}

impl Default for ExpandConfig {
    fn default() -> Self {
        Self {
            peek_command_lines: default_peek_command_lines(),
            peek_output_lines: default_peek_output_lines(),
            peek_output_step: default_peek_output_step(),
            peek_output_max_lines: default_peek_output_max_lines(),
        }
    }
}

impl ExpandConfig {
    /// 返回边界安全归一化后的展开配置，防止零值配置导致下溢或停滞。
    #[must_use]
    pub fn sanitized(&self) -> Self {
        let peek_command_lines = self.peek_command_lines.max(3);
        let peek_output_lines = self.peek_output_lines.max(1);
        let peek_output_step = self.peek_output_step.max(1);
        let peek_output_max_lines = self.peek_output_max_lines.max(peek_output_lines);
        Self {
            peek_command_lines,
            peek_output_lines,
            peek_output_step,
            peek_output_max_lines,
        }
    }
}
