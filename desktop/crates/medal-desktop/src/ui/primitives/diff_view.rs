//! Placeholder for Wave 1 `prim-render`: word-level `similar` unified diff viewer.

use gpui::{
    ElementId, InteractiveElement as _, ParentElement as _, SharedString, Stateful, Styled as _,
    div,
};

use crate::theme::MedalTheme;

/// Render a unified diff with dual line-number gutters and word-level emphasis (stub replaced in Wave 1).
pub fn render_unified_diff(
    id: impl Into<ElementId>,
    diff_text: &str,
    max_lines: Option<usize>,
    theme: &MedalTheme,
) -> Stateful<gpui::Div> {
    let preview: String = match max_lines {
        Some(limit) => diff_text.lines().take(limit).collect::<Vec<_>>().join("\n"),
        None => diff_text.to_owned(),
    };
    div()
        .id(id)
        .w_full()
        .p(MedalTheme::space_2())
        .rounded(MedalTheme::radius_md())
        .bg(theme.bg_code)
        .border_1()
        .border_color(theme.border_subtle)
        .font_family(MedalTheme::mono_font())
        .text_size(MedalTheme::text_mono())
        .text_color(theme.text_secondary)
        .child(SharedString::from(preview))
}
