//! Placeholder for Wave 1 `prim-render`: cached `pulldown-cmark` + `syntect` Markdown renderer.

use gpui::{
    App, ElementId, InteractiveElement as _, IntoElement, ParentElement as _, SharedString,
    Stateful, Styled as _, div,
};

use crate::theme::MedalTheme;

/// Render Markdown content as bare-GPUI styled blocks (placeholder replaced in Wave 1).
pub fn render_markdown_blocks(
    id: impl Into<ElementId>,
    markdown: &str,
    theme: &MedalTheme,
    _cx: &App,
) -> Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_col()
        .gap(MedalTheme::space_2())
        .text_color(theme.text_primary)
        .text_size(MedalTheme::text_md())
        .child(SharedString::from(markdown.to_owned()).into_any_element())
}
