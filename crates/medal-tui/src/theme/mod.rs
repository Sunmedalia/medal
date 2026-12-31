//! 自适应终端语义配色主题体系：支持 `Auto` / `Dark` / `Light` / `HighContrast` / `Truecolor` 预设、
//! `COLORFGBG` 亮暗自动探测、`[tui.theme]` 自定义覆写与 `NO_COLOR` 纯文本降级。

mod presets;
#[cfg(test)]
mod tests;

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
    /// 极简上下细线（`─`）分隔样式（用于输入框、欢迎卡与浮窗顶底边）。
    pub rule: Style,
    /// 列表选中行左侧箭头（`▸ `）样式。
    pub selection_marker: Style,
    /// 全屏卡片次要内联操作胶囊样式。
    pub pill_muted: Style,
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
                let is_truecolor = detect_truecolor();
                Self::resolve_auto(is_light, is_truecolor)
            }
            ThemePreset::Dark => Self::dark(),
            ThemePreset::Light => Self::light(),
            ThemePreset::HighContrast => Self::high_contrast(),
            ThemePreset::Truecolor => Self::truecolor_dark(),
        }
    }

    /// 按显式亮暗与 Truecolor 能力解析 `Auto` 主题调色板（便于确定性测试）。
    pub fn resolve_auto(is_light: bool, is_truecolor: bool) -> Self {
        let mut p = match (is_light, is_truecolor) {
            (true, true) => Self::truecolor_light(),
            (true, false) => Self::light(),
            (false, true) => Self::truecolor_dark(),
            (false, false) => Self::dark(),
        };
        p.preset = ThemePreset::Auto;
        // 蓝色引导阅读，青绿标出代码与正常状态，暖金用于品牌。
        let accent = match (is_light, is_truecolor) {
            (true, true) => Color::Rgb(44, 90, 139),
            (false, true) => Color::Rgb(158, 190, 220),
            (true, false) => Color::Blue,
            (false, false) => Color::Cyan,
        };
        if is_truecolor && !is_light {
            p.dim = p.normal.fg(Color::Rgb(150, 158, 169));
            p.diff_add = p.normal.fg(Color::Rgb(151, 193, 164));
            p.diff_del = p.normal.fg(Color::Rgb(219, 151, 155));
            p.diff_add_inline = p.diff_add_inline.patch(p.diff_add);
            p.diff_del_inline = p.diff_del_inline.patch(p.diff_del);
        }
        p.accent = p.bold.fg(accent);
        p.info = p.normal.fg(accent);
        p.brand = p.bold.fg(match (is_light, is_truecolor) {
            (true, true) => Color::Rgb(161, 99, 18),
            (false, true) => Color::Rgb(241, 190, 101),
            (true, false) => Color::Blue,
            (false, false) => Color::Yellow,
        });
        let mint = p.normal.fg(match (is_light, is_truecolor) {
            (true, true) => Color::Rgb(17, 111, 98),
            (false, true) => Color::Rgb(135, 203, 184),
            (_, false) => Color::Green,
        });
        p.border_focus = p.rule;
        p.card_title = p.bold.fg(Color::Reset);
        p.key_hint = p.normal.fg(Color::Reset);
        p.selection_marker = p.accent;
        p.match_highlight = p.accent;
        p.input_focus = p.accent;
        p.shell_accent = p.accent;
        p.user_bar = p.accent;
        p.heading_1 = p.accent;
        p.heading_2 = p.accent;
        p.heading_3 = p.bold;
        p.list_bullet = p.info;
        p.code_inline = mint;
        p.code_lang = p.normal.fg(match (is_light, is_truecolor) {
            (true, true) => Color::Rgb(107, 79, 149),
            (false, true) => Color::Rgb(191, 174, 221),
            (_, false) => Color::Magenta,
        });
        p.code_gutter = p.dim;
        p.diff_header = p.dim;
        p.diff_hunk = p.dim;
        p.tool_running = p.info;
        p.tool_ok = mint;
        p.ctx_ok = mint;
        p.token_in = p.dim;
        p.token_out = p.dim;
        p.token_cache = p.dim;
        p.effort_off = p.dim;
        p.effort_low = p.dim;
        p.effort_medium = p.dim;
        p.effort_high = p.dim;
        p.effort_xhigh = p.dim;
        p.effort_max = p.dim;
        p
    }

    /// 真彩自动主题使用有明确前景色的输入区，避免终端默认前景与底色相同。
    pub(crate) fn composer_surface(&self) -> Option<Style> {
        if self.preset != ThemePreset::Auto || !self.truecolor {
            return None;
        }
        Some(if self.is_light {
            Style::default()
                .fg(Color::Rgb(32, 36, 42))
                .bg(Color::Rgb(239, 241, 244))
        } else {
            Style::default()
                .fg(Color::Rgb(232, 234, 237))
                .bg(Color::Rgb(38, 41, 46))
        })
    }

    /// 按 `[tui.theme]` 配置构造调色板并应用自定义语义色覆写。
    pub fn from_config(cfg: &ThemeConfig, use_color: bool) -> Self {
        let mut palette = Self::from_preset(cfg.preset, use_color);
        if !use_color {
            return palette;
        }
        palette.apply_overrides(cfg);
        palette
    }

    /// 返回指定推理强度档位（`0=off, 1=low, 2=medium, 3=high, 4=xhigh, 5=max`）的图标、度量条样式与标签样式。
    pub const fn effort_badge(&self, level: usize) -> (&'static str, Style, Style) {
        match level {
            0 => ("◌", self.gauge_track, self.effort_off),
            1 => ("◔", self.effort_low, self.effort_low),
            2 => ("◑", self.effort_medium, self.effort_medium),
            3 => ("◕", self.effort_high, self.effort_high),
            4 => ("●", self.effort_xhigh, self.effort_xhigh),
            _ => ("●", self.effort_max, self.effort_max),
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
            self.rule,
            self.selection,
            self.selection_marker,
            self.pill_muted,
        ] {
            fnv_mix_style(&mut h, style);
        }
        h
    }

    /// 返回指定 [`PolicyMode`] 在状态栏中的徽标文本与对应语义样式。
    pub fn policy_badge(&self, mode: PolicyMode) -> (&'static str, Style) {
        if mode == PolicyMode::Standard {
            ("standard", self.dim)
        } else if mode == PolicyMode::Plan {
            ("plan", self.accent)
        } else if mode == PolicyMode::AutoEdit {
            ("auto-edit", self.accent)
        } else if mode == PolicyMode::BypassApprovals {
            ("auto", self.warn.add_modifier(Modifier::BOLD))
        } else if mode == PolicyMode::DangerouslyBypassAll {
            ("sandbox-yolo", self.warn.add_modifier(Modifier::BOLD))
        } else if mode == PolicyMode::Yolo {
            ("YOLO", self.error.add_modifier(Modifier::BOLD))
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
