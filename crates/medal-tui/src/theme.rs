//! 自适应终端语义配色主题（同时兼顾深色/浅色终端与 `NO_COLOR` 纯文本降级）。

use medal_protocol::PolicyMode;
use ratatui::style::{Color, Modifier, Style};

/// 供 Markdown、Diff、工具卡片、输入编辑器与浮窗复用的语义样式调色板。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemePalette {
    /// 是否启用 ANSI 色彩输出（受 `--no-color` 与 `NO_COLOR` 控制）。
    pub use_color: bool,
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
    /// Unified Diff 删除行 (`-`)。
    pub diff_del: Style,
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
    /// 根据终端彩色能力构造语义样式调色板。
    ///
    /// 使用标准 ANSI 语义色与修饰符（而非写死深色/浅色 RGB 背景），确保在深色与浅色终端主题下
    /// 均保持良好可读性；关闭色彩时自动降级为纯加粗/斜体/反白样式。
    pub fn adaptive(use_color: bool) -> Self {
        if use_color {
            Self::colored()
        } else {
            Self::monochrome()
        }
    }

    fn monochrome() -> Self {
        let dim = Style::default().add_modifier(Modifier::DIM);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let italic = Style::default().add_modifier(Modifier::ITALIC);
        let reversed = Style::default().add_modifier(Modifier::REVERSED);
        let underline = Style::default().add_modifier(Modifier::UNDERLINED);
        Self {
            use_color: false,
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
            diff_del: dim,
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

    fn colored() -> Self {
        let fg = |color: Color| Style::default().fg(color);
        let fg_bold = |color: Color| Style::default().fg(color).add_modifier(Modifier::BOLD);
        let dim = fg(Color::DarkGray);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let cyan_bold = fg_bold(Color::Cyan);
        Self {
            use_color: true,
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
            diff_del: fg(Color::Red),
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
