//! 自适应终端语义配色主题体系：支持 `Auto` / `Dark` / `Light` / `HighContrast` / `Truecolor` 预设、
//! `COLORFGBG` 亮暗自动探测、`[tui.theme]` 自定义覆写与 `NO_COLOR` 纯文本降级。

use medal_protocol::PolicyMode;
use ratatui::style::{Color, Modifier, Style};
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

/// 解析 `COLORFGBG` 环境变量值（如 `"0;15"` 或 `"15;default;0"`），返回是否为浅色背景。
///
/// 约定：末尾背景色索引为 `7`（浅灰）或 `15`（纯白）判定为浅色终端，`0..=6` 或 `8` 判定为深色终端。
pub fn parse_colorfgbg(raw: &str) -> Option<bool> {
    let bg_token = raw.trim().rsplit(';').next()?.trim();
    let bg: u8 = bg_token.parse().ok()?;
    match bg {
        7 | 15 => Some(true),
        0..=6 | 8 => Some(false),
        _ => None,
    }
}

/// 通过 `COLORFGBG` 探测当前终端是否处于浅色背景模式。
pub fn detect_terminal_light_background() -> Option<bool> {
    let raw = std::env::var("COLORFGBG").ok()?;
    parse_colorfgbg(&raw)
}

/// 检测终端是否声明 24-bit Truecolor 能力（`COLORTERM=truecolor|24bit`）。
pub fn detect_truecolor() -> bool {
    std::env::var("COLORTERM").is_ok_and(|v| {
        let low = v.trim().to_ascii_lowercase();
        low == "truecolor" || low == "24bit"
    })
}

/// 解析颜色配置字符串（支持 `#RRGGBB` 十六进制与常见 ANSI 命名色）。
pub fn parse_color_spec(raw: &str) -> Option<Color> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed.strip_prefix('#')
        && hex.len() == 6
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
        let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
        let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
        return Some(Color::Rgb(r, g, b));
    }
    match trimmed.to_ascii_lowercase().as_str() {
        "black" => Some(Color::Black),
        "red" => Some(Color::Red),
        "green" => Some(Color::Green),
        "yellow" => Some(Color::Yellow),
        "blue" => Some(Color::Blue),
        "magenta" => Some(Color::Magenta),
        "cyan" => Some(Color::Cyan),
        "gray" | "grey" => Some(Color::Gray),
        "dark_gray" | "darkgray" | "dark_grey" => Some(Color::DarkGray),
        "light_red" | "lightred" => Some(Color::LightRed),
        "light_green" | "lightgreen" => Some(Color::LightGreen),
        "light_yellow" | "lightyellow" => Some(Color::LightYellow),
        "light_blue" | "lightblue" => Some(Color::LightBlue),
        "light_magenta" | "lightmagenta" => Some(Color::LightMagenta),
        "light_cyan" | "lightcyan" => Some(Color::LightCyan),
        "white" => Some(Color::White),
        _ => None,
    }
}

/// 供 Markdown、Diff、工具卡片、输入编辑器与浮窗复用的语义样式调色板。
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct ThemePalette {
    /// 是否启用 ANSI 色彩输出（受 `--no-color` 与 `NO_COLOR` 控制）。
    pub use_color: bool,
    /// 当前生效的主题预设。
    pub preset: ThemePreset,
    /// 当前调色板是否面向浅色终端背景。
    pub is_light: bool,
    /// 是否面向 24-bit Truecolor 终端渲染（供 `syntect` 真彩高亮选用）。
    pub truecolor: bool,
    /// 品牌标题主色。
    pub brand: Style,
    /// 强调亮色。
    pub accent: Style,
    /// 普通正文默认样式。
    pub normal: Style,
    /// 弱化灰字 / 次要信息。
    pub dim: Style,
    /// 纯加粗强调。
    pub bold: Style,
    /// 信息提示色。
    pub info: Style,
    /// 成功状态色。
    pub success: Style,
    /// 警告状态色。
    pub warn: Style,
    /// 错误状态色。
    pub error: Style,
    /// 用户消息左侧竖条样式。
    pub user_bar: Style,
    /// 用户消息正文样式。
    pub user_text: Style,
    /// 思考过程样式（斜体弱化）。
    pub thinking: Style,
    /// 一级标题样式。
    pub heading_1: Style,
    /// 二级标题样式。
    pub heading_2: Style,
    /// 三级及以下标题样式。
    pub heading_3: Style,
    /// Markdown 行内代码样式。
    pub code_inline: Style,
    /// 围栏代码块边框样式。
    pub code_fence: Style,
    /// 围栏代码块语言徽标样式。
    pub code_lang: Style,
    /// 代码高亮：关键字。
    pub code_keyword: Style,
    /// 代码高亮：字符串。
    pub code_string: Style,
    /// 代码高亮：注释。
    pub code_comment: Style,
    /// 代码高亮：数字常量。
    pub code_number: Style,
    /// 代码高亮：类型与宏。
    pub code_type: Style,
    /// 代码块行号槽与边线。
    pub code_gutter: Style,
    /// 代码高亮：函数/方法调用。
    pub code_fn: Style,
    /// 代码高亮：属性与装饰器（如 `#[...]` / `@...`）。
    pub code_attr: Style,
    /// 引用块竖条与正文样式。
    pub quote: Style,
    /// `[!NOTE]` 提示框边框与标题样式。
    pub callout_note: Style,
    /// `[!TIP]` 提示框边框与标题样式。
    pub callout_tip: Style,
    /// `[!IMPORTANT]` 提示框边框与标题样式。
    pub callout_important: Style,
    /// `[!WARNING]` 提示框边框与标题样式。
    pub callout_warn: Style,
    /// `[!CAUTION]` 提示框边框与标题样式。
    pub callout_caution: Style,
    /// Markdown 表格边框与分隔线样式。
    pub table_border: Style,
    /// Markdown 表格表头单元格样式。
    pub table_header: Style,
    /// Markdown 链接目标 URL 展示样式。
    pub link_url: Style,
    /// 列表项目符号样式。
    pub list_bullet: Style,
    /// Unified Diff 新增行 (`+`)。
    pub diff_add: Style,
    /// Unified Diff 新增行内的词级改动高亮强调。
    pub diff_add_inline: Style,
    /// Unified Diff 删除行 (`-`)。
    pub diff_del: Style,
    /// Unified Diff 删除行内的词级改动高亮强调。
    pub diff_del_inline: Style,
    /// Unified Diff Hunk 头 (`@@`)。
    pub diff_hunk: Style,
    /// Unified Diff 文件头 (`---` / `+++`)。
    pub diff_header: Style,
    /// Unified Diff 上下文行。
    pub diff_ctx: Style,
    /// 运行中工具圆点与 Spinner。
    pub tool_running: Style,
    /// 成功工具圆点。
    pub tool_ok: Style,
    /// 失败工具圆点。
    pub tool_err: Style,
    /// 工具参数与次要元数据。
    pub tool_meta: Style,
    /// 普通容器边框。
    pub border: Style,
    /// 输入框柔和灰白细边框。
    pub composer_border: Style,
    /// 激活态 / 弹窗边框。
    pub border_focus: Style,
    /// 本地 `!shell` 逃逸模式边框与提示符。
    pub shell_accent: Style,
    /// 列表/菜单选中行高亮样式。
    pub selection: Style,
    /// 模糊搜索命中字符高亮样式。
    pub match_highlight: Style,
    /// 上下文预算正常进度条样式。
    pub ctx_ok: Style,
    /// 上下文预算警告阈值（>= 70%）。
    pub ctx_warn: Style,
    /// 上下文预算危险阈值（>= 85%）。
    pub ctx_danger: Style,
    /// 快捷键键帽高亮样式（如 `Enter` / `Tab` / `Esc`）。
    pub key_hint: Style,
    /// 细分隔线样式。
    pub divider: Style,
    /// 就绪状态徽标样式。
    pub badge_ok: Style,
    /// 告警状态徽标样式。
    pub badge_warn: Style,
    /// 错误状态徽标样式。
    pub badge_err: Style,
    /// 表单激活输入框样式。
    pub input_focus: Style,
    /// 卡片/浮窗分组标题样式。
    pub card_title: Style,
    /// 进度条/圆点空轨道样式。
    pub gauge_track: Style,
    /// Token 指示：输入 Token 样式。
    pub token_in: Style,
    /// Token 指示：输出 Token 样式。
    pub token_out: Style,
    /// Token 指示：Prompt Cache 命中样式。
    pub token_cache: Style,
    /// 推理强度：`off`。
    pub effort_off: Style,
    /// 推理强度：`low`。
    pub effort_low: Style,
    /// 推理强度：`medium`。
    pub effort_medium: Style,
    /// 推理强度：`high`。
    pub effort_high: Style,
    /// 推理强度：`xhigh`。
    pub effort_xhigh: Style,
    /// 推理强度：`max`。
    pub effort_max: Style,
}

impl ThemePalette {
    /// 根据终端彩色能力构造自适应语义样式调色板（兼容既有默认行为，自动探测 `COLORFGBG`）。
    pub fn adaptive(use_color: bool) -> Self {
        Self::from_preset(ThemePreset::Auto, use_color)
    }

    /// 按指定 [`ThemePreset`] 与彩色开关构造调色板。
    pub fn from_preset(preset: ThemePreset, use_color: bool) -> Self {
        if !use_color {
            return Self::monochrome(preset);
        }
        match preset {
            ThemePreset::Auto => {
                let is_light = detect_terminal_light_background().unwrap_or(false);
                if is_light {
                    let mut p = Self::light();
                    p.preset = ThemePreset::Auto;
                    p.truecolor = detect_truecolor();
                    p
                } else {
                    let mut p = Self::dark();
                    p.preset = ThemePreset::Auto;
                    p.truecolor = detect_truecolor();
                    p
                }
            }
            ThemePreset::Dark => Self::dark(),
            ThemePreset::Light => Self::light(),
            ThemePreset::HighContrast => Self::high_contrast(),
            ThemePreset::Truecolor => Self::truecolor_dark(),
        }
    }

    /// 按 `[tui.theme]` 配置构造调色板并应用自定义语义色覆写。
    pub fn from_config(cfg: &ThemeConfig, use_color: bool) -> Self {
        let mut palette = Self::from_preset(cfg.preset, use_color);
        if !use_color {
            return palette;
        }
        if let Some(c) = cfg.brand.as_deref().and_then(parse_color_spec) {
            palette.brand = Style::default().fg(c).add_modifier(Modifier::BOLD);
        }
        if let Some(c) = cfg.accent.as_deref().and_then(parse_color_spec) {
            let bold_c = Style::default().fg(c).add_modifier(Modifier::BOLD);
            palette.accent = bold_c;
            palette.user_bar = bold_c;
            palette.border_focus = Style::default().fg(c);
            palette.key_hint = bold_c;
            palette.input_focus = bold_c;
        }
        if let Some(c) = cfg.success.as_deref().and_then(parse_color_spec) {
            palette.success = Style::default().fg(c);
            palette.tool_ok = Style::default().fg(c);
            palette.ctx_ok = Style::default().fg(c);
            palette.badge_ok = Style::default().fg(c).add_modifier(Modifier::BOLD);
        }
        if let Some(c) = cfg.warn.as_deref().and_then(parse_color_spec) {
            palette.warn = Style::default().fg(c);
            palette.ctx_warn = Style::default().fg(c);
            palette.badge_warn = Style::default().fg(c).add_modifier(Modifier::BOLD);
        }
        if let Some(c) = cfg.error.as_deref().and_then(parse_color_spec) {
            let bold_c = Style::default().fg(c).add_modifier(Modifier::BOLD);
            palette.error = bold_c;
            palette.tool_err = Style::default().fg(c);
            palette.ctx_danger = bold_c;
            palette.badge_err = bold_c;
        }
        if let Some(c) = cfg.dim.as_deref().and_then(parse_color_spec) {
            let dim = Style::default().fg(c);
            palette.dim = dim;
            palette.tool_meta = dim;
            palette.border = dim;
            palette.divider = dim;
            palette.gauge_track = dim;
            palette.code_gutter = dim;
            palette.code_fence = dim;
        }
        palette
    }

    fn monochrome(preset: ThemePreset) -> Self {
        let dim = Style::default().add_modifier(Modifier::DIM);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let italic = Style::default().add_modifier(Modifier::ITALIC);
        let reversed = Style::default().add_modifier(Modifier::REVERSED);
        let underline = Style::default().add_modifier(Modifier::UNDERLINED);
        Self {
            use_color: false,
            preset,
            is_light: false,
            truecolor: false,
            brand: bold,
            accent: bold,
            normal: Style::default(),
            dim,
            bold,
            info: bold,
            success: bold,
            warn: bold,
            error: bold.patch(underline),
            user_bar: bold,
            user_text: bold,
            thinking: dim.add_modifier(Modifier::ITALIC),
            heading_1: bold.patch(underline),
            heading_2: bold,
            heading_3: bold,
            code_inline: italic,
            code_fence: dim,
            code_lang: bold,
            code_keyword: bold,
            code_string: italic,
            code_comment: dim,
            code_number: Style::default(),
            code_type: bold,
            code_gutter: dim,
            code_fn: Style::default(),
            code_attr: dim,
            quote: dim.add_modifier(Modifier::ITALIC),
            callout_note: bold,
            callout_tip: bold,
            callout_important: bold,
            callout_warn: bold,
            callout_caution: bold.patch(underline),
            table_border: dim,
            table_header: bold,
            link_url: dim,
            list_bullet: bold,
            diff_add: bold,
            diff_add_inline: bold.patch(reversed),
            diff_del: dim,
            diff_del_inline: dim.patch(reversed),
            diff_hunk: bold,
            diff_header: bold,
            diff_ctx: dim,
            tool_running: bold,
            tool_ok: bold,
            tool_err: bold.patch(underline),
            tool_meta: dim,
            border: dim,
            composer_border: dim,
            border_focus: bold,
            shell_accent: bold,
            selection: reversed,
            match_highlight: bold.patch(underline),
            ctx_ok: Style::default(),
            ctx_warn: bold,
            ctx_danger: bold.patch(reversed),
            key_hint: bold,
            divider: dim,
            badge_ok: bold,
            badge_warn: bold.patch(underline),
            badge_err: bold.patch(reversed),
            input_focus: bold.patch(underline),
            card_title: bold,
            gauge_track: dim,
            token_in: Style::default(),
            token_out: bold,
            token_cache: dim,
            effort_off: dim,
            effort_low: Style::default(),
            effort_medium: Style::default().add_modifier(Modifier::ITALIC),
            effort_high: bold,
            effort_xhigh: bold.patch(underline),
            effort_max: bold.patch(reversed),
        }
    }

    fn dark() -> Self {
        let fg = |color: Color| Style::default().fg(color);
        let fg_bold = |color: Color| Style::default().fg(color).add_modifier(Modifier::BOLD);
        let dim = fg(Color::DarkGray);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let cyan_bold = fg_bold(Color::Cyan);
        Self {
            use_color: true,
            preset: ThemePreset::Dark,
            is_light: false,
            truecolor: false,
            brand: cyan_bold,
            accent: cyan_bold,
            normal: Style::default(),
            dim,
            bold,
            info: fg(Color::Cyan),
            success: fg(Color::Green),
            warn: fg(Color::Yellow),
            error: fg_bold(Color::Red),
            user_bar: cyan_bold,
            user_text: bold,
            thinking: dim.add_modifier(Modifier::ITALIC),
            heading_1: cyan_bold.add_modifier(Modifier::UNDERLINED),
            heading_2: fg_bold(Color::Blue),
            heading_3: fg_bold(Color::Magenta),
            code_inline: fg(Color::Cyan),
            code_fence: dim,
            code_lang: fg_bold(Color::Yellow),
            code_keyword: fg_bold(Color::Magenta),
            code_string: fg(Color::Green),
            code_comment: dim.add_modifier(Modifier::ITALIC),
            code_number: fg(Color::Yellow),
            code_type: fg(Color::Cyan),
            code_gutter: dim,
            code_fn: fg_bold(Color::Blue),
            code_attr: fg(Color::Yellow),
            quote: fg(Color::Gray).add_modifier(Modifier::ITALIC),
            callout_note: cyan_bold,
            callout_tip: fg_bold(Color::Green),
            callout_important: fg_bold(Color::Magenta),
            callout_warn: fg_bold(Color::Yellow),
            callout_caution: fg_bold(Color::Red),
            table_border: dim,
            table_header: cyan_bold,
            link_url: dim,
            list_bullet: fg(Color::Cyan),
            diff_add: fg(Color::Green),
            diff_add_inline: fg_bold(Color::Green).add_modifier(Modifier::UNDERLINED),
            diff_del: fg(Color::Red),
            diff_del_inline: fg_bold(Color::Red).add_modifier(Modifier::UNDERLINED),
            diff_hunk: cyan_bold,
            diff_header: bold,
            diff_ctx: dim,
            tool_running: fg(Color::Cyan),
            tool_ok: fg(Color::Green),
            tool_err: fg(Color::Red),
            tool_meta: dim,
            border: dim,
            composer_border: fg(Color::Gray).add_modifier(Modifier::DIM),
            border_focus: fg(Color::Cyan),
            shell_accent: fg_bold(Color::Yellow),
            selection: bold.add_modifier(Modifier::REVERSED),
            match_highlight: fg_bold(Color::Yellow).add_modifier(Modifier::UNDERLINED),
            ctx_ok: fg(Color::Green),
            ctx_warn: fg(Color::Yellow),
            ctx_danger: fg_bold(Color::Red),
            key_hint: cyan_bold,
            divider: dim,
            badge_ok: fg_bold(Color::Green),
            badge_warn: fg_bold(Color::Yellow),
            badge_err: fg_bold(Color::Red),
            input_focus: cyan_bold,
            card_title: fg_bold(Color::Blue),
            gauge_track: dim,
            token_in: fg(Color::Cyan),
            token_out: fg(Color::Green),
            token_cache: fg(Color::Yellow),
            effort_off: dim,
            effort_low: fg(Color::Green),
            effort_medium: fg(Color::Cyan),
            effort_high: fg_bold(Color::Yellow),
            effort_xhigh: fg_bold(Color::Magenta),
            effort_max: fg_bold(Color::Red),
        }
    }

    /// 返回指定推理强度档位（`0=off, 1=low, 2=medium, 3=high, 4=xhigh, 5=max`）的图标、度量条样式与标签样式。
    pub const fn effort_badge(&self, level: usize) -> (&'static str, Style, Style) {
        match level {
            0 => ("◌", self.gauge_track, self.effort_off),
            1 => ("◔", self.effort_low, self.effort_low),
            2 => ("◑", self.effort_medium, self.effort_medium),
            3 => ("◕", self.effort_high, self.effort_high),
            4 => ("●", self.effort_xhigh, self.effort_xhigh),
            _ => ("✦", self.effort_max, self.effort_max),
        }
    }

    fn light() -> Self {
        let fg = |color: Color| Style::default().fg(color);
        let fg_bold = |color: Color| Style::default().fg(color).add_modifier(Modifier::BOLD);
        let dim = fg(Color::DarkGray);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let blue_bold = fg_bold(Color::Blue);
        Self {
            use_color: true,
            preset: ThemePreset::Light,
            is_light: true,
            truecolor: false,
            brand: blue_bold,
            accent: blue_bold,
            normal: Style::default(),
            dim,
            bold,
            info: fg(Color::Blue),
            success: fg(Color::Green),
            warn: fg(Color::Magenta),
            error: fg_bold(Color::Red),
            user_bar: blue_bold,
            user_text: bold,
            thinking: dim.add_modifier(Modifier::ITALIC),
            heading_1: blue_bold.add_modifier(Modifier::UNDERLINED),
            heading_2: fg_bold(Color::Cyan),
            heading_3: fg_bold(Color::Magenta),
            code_inline: fg(Color::Blue),
            code_fence: dim,
            code_lang: fg_bold(Color::Magenta),
            code_keyword: fg_bold(Color::Magenta),
            code_string: fg(Color::Green),
            code_comment: dim.add_modifier(Modifier::ITALIC),
            code_number: fg(Color::Blue),
            code_type: fg(Color::Cyan),
            code_gutter: dim,
            code_fn: fg_bold(Color::Blue),
            code_attr: fg(Color::Magenta),
            quote: dim.add_modifier(Modifier::ITALIC),
            callout_note: blue_bold,
            callout_tip: fg_bold(Color::Green),
            callout_important: fg_bold(Color::Magenta),
            callout_warn: fg_bold(Color::Red),
            callout_caution: fg_bold(Color::Red),
            table_border: dim,
            table_header: blue_bold,
            link_url: dim,
            list_bullet: fg(Color::Blue),
            diff_add: fg(Color::Green),
            diff_add_inline: fg_bold(Color::Green).add_modifier(Modifier::UNDERLINED),
            diff_del: fg(Color::Red),
            diff_del_inline: fg_bold(Color::Red).add_modifier(Modifier::UNDERLINED),
            diff_hunk: blue_bold,
            diff_header: bold,
            diff_ctx: dim,
            tool_running: fg(Color::Blue),
            tool_ok: fg(Color::Green),
            tool_err: fg(Color::Red),
            tool_meta: dim,
            border: dim,
            composer_border: fg(Color::DarkGray),
            border_focus: fg(Color::Blue),
            shell_accent: fg_bold(Color::Magenta),
            selection: bold.add_modifier(Modifier::REVERSED),
            match_highlight: fg_bold(Color::Magenta).add_modifier(Modifier::UNDERLINED),
            ctx_ok: fg(Color::Green),
            ctx_warn: fg(Color::Magenta),
            ctx_danger: fg_bold(Color::Red),
            key_hint: blue_bold,
            divider: dim,
            badge_ok: fg_bold(Color::Green),
            badge_warn: fg_bold(Color::Magenta),
            badge_err: fg_bold(Color::Red),
            input_focus: blue_bold,
            card_title: blue_bold,
            gauge_track: dim,
            token_in: fg(Color::Blue),
            token_out: fg(Color::Green),
            token_cache: fg(Color::Magenta),
            effort_off: dim,
            effort_low: fg(Color::Green),
            effort_medium: fg(Color::Cyan),
            effort_high: fg(Color::Blue),
            effort_xhigh: fg(Color::Magenta),
            effort_max: fg_bold(Color::Red),
        }
    }

    fn high_contrast() -> Self {
        let fg_bold = |color: Color| Style::default().fg(color).add_modifier(Modifier::BOLD);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let bright_cyan = fg_bold(Color::LightCyan);
        let bright_white = Style::default().fg(Color::White);
        let gray = Style::default().fg(Color::Gray);
        Self {
            use_color: true,
            preset: ThemePreset::HighContrast,
            is_light: false,
            truecolor: false,
            brand: bright_cyan,
            accent: bright_cyan,
            normal: bright_white,
            dim: gray,
            bold: bold.fg(Color::White),
            info: bright_cyan,
            success: fg_bold(Color::LightGreen),
            warn: fg_bold(Color::LightYellow),
            error: fg_bold(Color::LightRed).add_modifier(Modifier::UNDERLINED),
            user_bar: bright_cyan,
            user_text: bold.fg(Color::White),
            thinking: gray.add_modifier(Modifier::ITALIC),
            heading_1: bright_cyan.add_modifier(Modifier::UNDERLINED),
            heading_2: fg_bold(Color::LightYellow),
            heading_3: fg_bold(Color::LightMagenta),
            code_inline: fg_bold(Color::LightCyan),
            code_fence: gray,
            code_lang: fg_bold(Color::LightYellow),
            code_keyword: fg_bold(Color::LightMagenta),
            code_string: fg_bold(Color::LightGreen),
            code_comment: gray.add_modifier(Modifier::ITALIC),
            code_number: fg_bold(Color::LightYellow),
            code_type: fg_bold(Color::LightCyan),
            code_gutter: gray,
            code_fn: fg_bold(Color::LightBlue),
            code_attr: fg_bold(Color::LightYellow),
            quote: bright_white.add_modifier(Modifier::ITALIC),
            callout_note: bright_cyan,
            callout_tip: fg_bold(Color::LightGreen),
            callout_important: fg_bold(Color::LightMagenta),
            callout_warn: fg_bold(Color::LightYellow),
            callout_caution: fg_bold(Color::LightRed),
            table_border: gray,
            table_header: bright_cyan,
            link_url: gray.add_modifier(Modifier::UNDERLINED),
            list_bullet: bright_cyan,
            diff_add: fg_bold(Color::LightGreen),
            diff_add_inline: fg_bold(Color::LightGreen).add_modifier(Modifier::REVERSED),
            diff_del: fg_bold(Color::LightRed),
            diff_del_inline: fg_bold(Color::LightRed).add_modifier(Modifier::REVERSED),
            diff_hunk: bright_cyan,
            diff_header: bold.fg(Color::White),
            diff_ctx: gray,
            tool_running: bright_cyan,
            tool_ok: fg_bold(Color::LightGreen),
            tool_err: fg_bold(Color::LightRed),
            tool_meta: gray,
            border: gray,
            composer_border: gray,
            border_focus: bright_cyan,
            shell_accent: fg_bold(Color::LightYellow),
            selection: bold.add_modifier(Modifier::REVERSED),
            match_highlight: fg_bold(Color::LightYellow).add_modifier(Modifier::REVERSED),
            ctx_ok: fg_bold(Color::LightGreen),
            ctx_warn: fg_bold(Color::LightYellow),
            ctx_danger: fg_bold(Color::LightRed).add_modifier(Modifier::REVERSED),
            key_hint: bright_cyan,
            divider: gray,
            badge_ok: fg_bold(Color::LightGreen),
            badge_warn: fg_bold(Color::LightYellow),
            badge_err: fg_bold(Color::LightRed),
            input_focus: bright_cyan.add_modifier(Modifier::UNDERLINED),
            card_title: fg_bold(Color::LightYellow),
            gauge_track: gray,
            token_in: fg_bold(Color::LightCyan),
            token_out: fg_bold(Color::LightGreen),
            token_cache: fg_bold(Color::LightYellow),
            effort_off: gray,
            effort_low: fg_bold(Color::LightGreen),
            effort_medium: fg_bold(Color::LightCyan),
            effort_high: fg_bold(Color::LightYellow),
            effort_xhigh: fg_bold(Color::LightMagenta),
            effort_max: fg_bold(Color::LightRed),
        }
    }

    fn truecolor_dark() -> Self {
        let rgb = |r: u8, g: u8, b: u8| Style::default().fg(Color::Rgb(r, g, b));
        let rgb_bold = |r: u8, g: u8, b: u8| {
            Style::default()
                .fg(Color::Rgb(r, g, b))
                .add_modifier(Modifier::BOLD)
        };
        let dim = rgb(122, 134, 154);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let sky = rgb_bold(125, 207, 255);
        let green = rgb(158, 206, 106);
        let red = rgb(247, 118, 142);
        let amber = rgb(224, 175, 104);
        let purple = rgb(187, 154, 247);
        let blue = rgb(122, 162, 247);
        Self {
            use_color: true,
            preset: ThemePreset::Truecolor,
            is_light: false,
            truecolor: true,
            brand: sky,
            accent: sky,
            normal: Style::default(),
            dim,
            bold,
            info: rgb(125, 207, 255),
            success: green,
            warn: amber,
            error: red.add_modifier(Modifier::BOLD),
            user_bar: sky,
            user_text: bold,
            thinking: dim.add_modifier(Modifier::ITALIC),
            heading_1: sky.add_modifier(Modifier::UNDERLINED),
            heading_2: blue.add_modifier(Modifier::BOLD),
            heading_3: purple.add_modifier(Modifier::BOLD),
            code_inline: rgb(115, 218, 202),
            code_fence: dim,
            code_lang: amber.add_modifier(Modifier::BOLD),
            code_keyword: purple.add_modifier(Modifier::BOLD),
            code_string: green,
            code_comment: dim.add_modifier(Modifier::ITALIC),
            code_number: rgb(255, 158, 100),
            code_type: rgb(42, 195, 222),
            code_gutter: dim,
            code_fn: blue.add_modifier(Modifier::BOLD),
            code_attr: amber,
            quote: rgb(169, 177, 214).add_modifier(Modifier::ITALIC),
            callout_note: sky,
            callout_tip: green.add_modifier(Modifier::BOLD),
            callout_important: purple.add_modifier(Modifier::BOLD),
            callout_warn: amber.add_modifier(Modifier::BOLD),
            callout_caution: red.add_modifier(Modifier::BOLD),
            table_border: dim,
            table_header: sky,
            link_url: dim,
            list_bullet: rgb(125, 207, 255),
            diff_add: green,
            diff_add_inline: green
                .bg(Color::Rgb(34, 66, 44))
                .add_modifier(Modifier::BOLD),
            diff_del: red,
            diff_del_inline: red.bg(Color::Rgb(78, 32, 42)).add_modifier(Modifier::BOLD),
            diff_hunk: sky,
            diff_header: bold,
            diff_ctx: dim,
            tool_running: rgb(125, 207, 255),
            tool_ok: green,
            tool_err: red,
            tool_meta: dim,
            border: dim,
            composer_border: rgb(148, 158, 178),
            border_focus: rgb(125, 207, 255),
            shell_accent: amber.add_modifier(Modifier::BOLD),
            selection: bold.add_modifier(Modifier::REVERSED),
            match_highlight: amber
                .add_modifier(Modifier::BOLD)
                .add_modifier(Modifier::UNDERLINED),
            ctx_ok: green,
            ctx_warn: amber,
            ctx_danger: red.add_modifier(Modifier::BOLD),
            key_hint: sky,
            divider: dim,
            badge_ok: green.add_modifier(Modifier::BOLD),
            badge_warn: amber.add_modifier(Modifier::BOLD),
            badge_err: red.add_modifier(Modifier::BOLD),
            input_focus: sky,
            card_title: blue.add_modifier(Modifier::BOLD),
            gauge_track: dim,
            token_in: rgb(125, 207, 255),
            token_out: green,
            token_cache: amber,
            effort_off: dim,
            effort_low: green,
            effort_medium: rgb(115, 218, 202),
            effort_high: amber,
            effort_xhigh: purple,
            effort_max: red.add_modifier(Modifier::BOLD),
        }
    }

    /// 计算涵盖色彩能力、主题预设与全部自定义覆写色的稳定缓存指纹（供渲染缓存失效判定）。
    pub fn cache_key(&self) -> u64 {
        let mut h = 0xcbf2_9ce4_8422_2325_u64;
        fnv_mix_u8(&mut h, u8::from(self.use_color));
        fnv_mix_u8(&mut h, u8::from(self.is_light));
        fnv_mix_u8(&mut h, u8::from(self.truecolor));
        let preset_tag = match self.preset {
            ThemePreset::Auto => 0,
            ThemePreset::Dark => 1,
            ThemePreset::Light => 2,
            ThemePreset::HighContrast => 3,
            ThemePreset::Truecolor => 4,
        };
        fnv_mix_u8(&mut h, preset_tag);
        for style in [
            self.brand,
            self.accent,
            self.normal,
            self.dim,
            self.success,
            self.warn,
            self.error,
            self.thinking,
            self.heading_1,
            self.code_inline,
            self.table_header,
            self.diff_add,
            self.diff_del,
        ] {
            fnv_mix_style(&mut h, style);
        }
        h
    }

    /// 返回指定 [`PolicyMode`] 在状态栏中的徽标文本与对应语义样式。
    pub fn policy_badge(&self, mode: PolicyMode) -> (&'static str, Style) {
        if mode == PolicyMode::Standard {
            ("standard", self.info)
        } else if mode == PolicyMode::Plan {
            ("⏸ plan", self.warn.add_modifier(Modifier::BOLD))
        } else if mode == PolicyMode::AutoEdit {
            ("⏵⏵ auto-edit", self.success.add_modifier(Modifier::BOLD))
        } else if mode == PolicyMode::BypassApprovals {
            (
                "⚡ bypass-approvals",
                self.warn.add_modifier(Modifier::BOLD),
            )
        } else if mode == PolicyMode::DangerouslyBypassAll {
            ("⚠ yolo-bypass", self.error)
        } else {
            ("custom", self.dim)
        }
    }
}

fn fnv_mix_u8(hash: &mut u64, byte: u8) {
    *hash ^= u64::from(byte);
    *hash = hash.wrapping_mul(0x0100_0000_01b3);
}

fn fnv_mix_color(hash: &mut u64, color: Option<Color>) {
    match color {
        None => fnv_mix_u8(hash, 0),
        Some(Color::Reset) => fnv_mix_u8(hash, 1),
        Some(Color::Black) => fnv_mix_u8(hash, 2),
        Some(Color::Red) => fnv_mix_u8(hash, 3),
        Some(Color::Green) => fnv_mix_u8(hash, 4),
        Some(Color::Yellow) => fnv_mix_u8(hash, 5),
        Some(Color::Blue) => fnv_mix_u8(hash, 6),
        Some(Color::Magenta) => fnv_mix_u8(hash, 7),
        Some(Color::Cyan) => fnv_mix_u8(hash, 8),
        Some(Color::Gray) => fnv_mix_u8(hash, 9),
        Some(Color::DarkGray) => fnv_mix_u8(hash, 10),
        Some(Color::LightRed) => fnv_mix_u8(hash, 11),
        Some(Color::LightGreen) => fnv_mix_u8(hash, 12),
        Some(Color::LightYellow) => fnv_mix_u8(hash, 13),
        Some(Color::LightBlue) => fnv_mix_u8(hash, 14),
        Some(Color::LightMagenta) => fnv_mix_u8(hash, 15),
        Some(Color::LightCyan) => fnv_mix_u8(hash, 16),
        Some(Color::White) => fnv_mix_u8(hash, 17),
        Some(Color::Indexed(idx)) => {
            fnv_mix_u8(hash, 18);
            fnv_mix_u8(hash, idx);
        }
        Some(Color::Rgb(r, g, b)) => {
            fnv_mix_u8(hash, 19);
            fnv_mix_u8(hash, r);
            fnv_mix_u8(hash, g);
            fnv_mix_u8(hash, b);
        }
    }
}

fn fnv_mix_style(hash: &mut u64, style: Style) {
    fnv_mix_color(hash, style.fg);
    fnv_mix_color(hash, style.bg);
    for byte in style.add_modifier.bits().to_le_bytes() {
        fnv_mix_u8(hash, byte);
    }
    for byte in style.sub_modifier.bits().to_le_bytes() {
        fnv_mix_u8(hash, byte);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_colorfgbg_and_builds_distinct_theme_presets() {
        assert_eq!(parse_colorfgbg("0;15"), Some(true));
        assert_eq!(parse_colorfgbg("0;7"), Some(true));
        assert_eq!(parse_colorfgbg("15;0"), Some(false));
        assert_eq!(parse_colorfgbg("15;default;0"), Some(false));
        assert_eq!(parse_colorfgbg("invalid"), None);

        let dark = ThemePalette::from_preset(ThemePreset::Dark, true);
        let light = ThemePalette::from_preset(ThemePreset::Light, true);
        let hc = ThemePalette::from_preset(ThemePreset::HighContrast, true);
        let tc = ThemePalette::from_preset(ThemePreset::Truecolor, true);
        let mono = ThemePalette::from_preset(ThemePreset::Truecolor, false);

        assert!(!dark.is_light);
        assert!(light.is_light);
        assert_ne!(dark.brand, light.brand);
        assert_ne!(dark.accent, hc.accent);
        assert!(tc.truecolor);
        assert!(!mono.use_color);
        assert_eq!(mono.brand.fg, None);
    }

    #[test]
    fn applies_custom_theme_config_overrides_and_parses_presets() {
        assert_eq!(ThemePreset::parse("dark"), Some(ThemePreset::Dark));
        assert_eq!(ThemePreset::parse("light"), Some(ThemePreset::Light));
        assert_eq!(
            ThemePreset::parse("high-contrast"),
            Some(ThemePreset::HighContrast)
        );
        assert_eq!(ThemePreset::parse("24bit"), Some(ThemePreset::Truecolor));
        assert_eq!(ThemePreset::parse("unknown"), None);

        let cfg = ThemeConfig {
            preset: ThemePreset::Dark,
            accent: Some("#ff8800".to_owned()),
            error: Some("light_red".to_owned()),
            ..ThemeConfig::default()
        };
        let palette = ThemePalette::from_config(&cfg, true);
        assert_eq!(palette.accent.fg, Some(Color::Rgb(0xff, 0x88, 0x00)));
        assert_eq!(palette.error.fg, Some(Color::LightRed));

        let dark = ThemePalette::from_preset(ThemePreset::Dark, true);
        let tc = ThemePalette::from_preset(ThemePreset::Truecolor, true);
        let hc = ThemePalette::from_preset(ThemePreset::HighContrast, true);
        assert_ne!(dark.cache_key(), palette.cache_key());
        assert_ne!(dark.cache_key(), tc.cache_key());
        assert_ne!(dark.cache_key(), hc.cache_key());
    }

    #[test]
    fn parse_color_spec_rejects_multibyte_six_byte_hex_without_panicking() {
        assert_eq!(parse_color_spec("#你好"), None);
        assert_eq!(parse_color_spec("#a中bc"), None);
        assert_eq!(parse_color_spec("#zzzzzz"), None);
        assert_eq!(
            parse_color_spec("#ff8800"),
            Some(Color::Rgb(0xff, 0x88, 0x00))
        );
    }
}
