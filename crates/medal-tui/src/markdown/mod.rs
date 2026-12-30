//! 流式块级 Markdown 渲染器（基于 `pulldown-cmark`）、对齐换行表格、行号代码块、Callout 与多语言高亮。

mod code_block;
mod highlight;
mod renderer;
mod stream;
mod table;
#[cfg(test)]
mod tests;

use ratatui::text::Line;

use crate::theme::ThemePalette;

pub(crate) use highlight::highlight_lines_untruncated;
pub(crate) use renderer::render_markdown_with_meta;
pub use stream::{IncrementalMarkdownCache, MarkdownStreamCollector};

/// Markdown 渲染可选项（例如是否显示代码块行号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkdownRenderOptions {
    /// 是否在代码块左侧渲染弱化行号槽。
    pub show_line_numbers: bool,
}

impl Default for MarkdownRenderOptions {
    fn default() -> Self {
        Self {
            show_line_numbers: true,
        }
    }
}

/// 将完整 Markdown 文本按指定列宽渲染为带样式的 [`Line`] 列表（默认显示代码块行号）。
pub fn render_markdown(input: &str, width: u16, theme: &ThemePalette) -> Vec<Line<'static>> {
    render_markdown_with_options(input, width, theme, MarkdownRenderOptions::default())
}

/// 按自定义 [`MarkdownRenderOptions`] 渲染完整 Markdown 文本。
pub fn render_markdown_with_options(
    input: &str,
    width: u16,
    theme: &ThemePalette,
    render_opts: MarkdownRenderOptions,
) -> Vec<Line<'static>> {
    render_markdown_with_meta(input, width, theme, render_opts)
        .into_iter()
        .map(|(l, _)| l)
        .collect()
}
