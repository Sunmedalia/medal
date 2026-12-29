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
    /// 引用块竖条与正文样式。
    pub quote: Style,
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
            quote: dim.add_modifier(Modifier::ITALIC),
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
        }
    }

    fn colored() -> Self {
        let dim = Style::default().fg(Color::DarkGray);
        let bold = Style::default().add_modifier(Modifier::BOLD);
        Self {
            use_color: true,
            brand: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            accent: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            normal: Style::default(),
            dim,
            bold,
            info: Style::default().fg(Color::Cyan),
            success: Style::default().fg(Color::Green),
            warn: Style::default().fg(Color::Yellow),
            error: Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            user_bar: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            user_text: Style::default().add_modifier(Modifier::BOLD),
            thinking: Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            heading_1: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            heading_2: Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
            heading_3: Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
            code_inline: Style::default().fg(Color::Cyan),
            code_fence: dim,
            code_lang: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            code_keyword: Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
            code_string: Style::default().fg(Color::Green),
            code_comment: Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
            code_number: Style::default().fg(Color::Yellow),
            code_type: Style::default().fg(Color::Cyan),
            quote: Style::default()
                .fg(Color::Gray)
                .add_modifier(Modifier::ITALIC),
            list_bullet: Style::default().fg(Color::Cyan),
            diff_add: Style::default().fg(Color::Green),
            diff_del: Style::default().fg(Color::Red),
            diff_hunk: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            diff_header: Style::default().add_modifier(Modifier::BOLD),
            diff_ctx: dim,
            tool_running: Style::default().fg(Color::Cyan),
            tool_ok: Style::default().fg(Color::Green),
            tool_err: Style::default().fg(Color::Red),
            tool_meta: dim,
            border: dim,
            border_focus: Style::default().fg(Color::Cyan),
            shell_accent: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            selection: Style::default()
                .add_modifier(Modifier::REVERSED)
                .add_modifier(Modifier::BOLD),
            match_highlight: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            ctx_ok: Style::default().fg(Color::Green),
            ctx_warn: Style::default().fg(Color::Yellow),
            ctx_danger: Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            key_hint: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            divider: dim,
            badge_ok: Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
            badge_warn: Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
            badge_err: Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            input_focus: Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            card_title: Style::default()
                .fg(Color::Blue)
                .add_modifier(Modifier::BOLD),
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
