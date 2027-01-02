//! Bare-GPUI lightweight chrome builders (expanded with hover/focus polish in Wave 1 `prim-render`).

use gpui::{
    Div, ElementId, InteractiveElement as _, ParentElement as _, SharedString, Stateful,
    Styled as _, div, px,
};

use crate::theme::MedalTheme;
use crate::ui::primitives::{BadgeTone, ButtonVariant};

/// Styled interactive button builder.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    theme: &MedalTheme,
) -> Stateful<Div> {
    let (bg, fg, border) = match variant {
        ButtonVariant::Primary => (theme.accent, theme.text_inverse, theme.accent),
        ButtonVariant::Secondary => (theme.bg_elevated, theme.text_primary, theme.border),
        ButtonVariant::Ghost => (
            theme.bg_canvas.opacity(0.0),
            theme.text_secondary,
            theme.border_subtle.opacity(0.0),
        ),
        ButtonVariant::Danger => (theme.danger, theme.text_inverse, theme.danger),
    };

    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .h(px(30.0))
        .px(MedalTheme::space_3())
        .rounded(MedalTheme::radius_md())
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_color(fg)
        .text_size(MedalTheme::text_sm())
        .cursor_pointer()
        .child(label.into())
}

/// Compact square interactive icon button builder.
pub fn icon_button(
    id: impl Into<ElementId>,
    icon: impl Into<SharedString>,
    variant: ButtonVariant,
    theme: &MedalTheme,
) -> Stateful<Div> {
    let (bg, fg) = match variant {
        ButtonVariant::Primary => (theme.accent, theme.text_inverse),
        ButtonVariant::Secondary => (theme.bg_elevated, theme.text_primary),
        ButtonVariant::Ghost => (theme.bg_canvas.opacity(0.0), theme.text_secondary),
        ButtonVariant::Danger => (theme.danger, theme.text_inverse),
    };

    div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(px(26.0))
        .rounded(MedalTheme::radius_md())
        .bg(bg)
        .text_color(fg)
        .text_size(MedalTheme::text_sm())
        .cursor_pointer()
        .child(icon.into())
}

/// Compact status badge with semantic tone styling.
pub fn badge(label: impl Into<SharedString>, tone: BadgeTone, theme: &MedalTheme) -> Div {
    let (bg, fg) = tone_colors(tone, theme);
    div()
        .flex()
        .items_center()
        .px(px(6.0))
        .py(px(2.0))
        .rounded(MedalTheme::radius_sm())
        .bg(bg)
        .text_color(fg)
        .text_size(MedalTheme::text_xs())
        .child(label.into())
}

/// Rounded metadata pill with semantic tone styling.
pub fn pill(label: impl Into<SharedString>, tone: BadgeTone, theme: &MedalTheme) -> Div {
    let (bg, fg) = tone_colors(tone, theme);
    div()
        .flex()
        .items_center()
        .px(px(8.0))
        .py(px(2.0))
        .rounded_full()
        .bg(bg)
        .text_color(fg)
        .text_size(MedalTheme::text_xs())
        .child(label.into())
}

/// Horizontal hairline divider.
pub fn divider(theme: &MedalTheme) -> Div {
    div().w_full().h(px(1.0)).bg(theme.border_subtle)
}

/// Full-viewport modal overlay backdrop scrim.
pub fn modal_backdrop(id: impl Into<ElementId>, theme: &MedalTheme) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .bg(theme.bg_backdrop)
}

/// Elevated bordered card container.
pub fn card_shell(theme: &MedalTheme) -> Div {
    div()
        .flex()
        .flex_col()
        .rounded(MedalTheme::radius_lg())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border)
}

/// Keyboard shortcut hint badge (e.g. `⌘P`, `⇧Tab`).
pub fn kbd_hint(keys: impl Into<SharedString>, theme: &MedalTheme) -> Div {
    div()
        .flex()
        .items_center()
        .px(px(5.0))
        .py(px(1.0))
        .rounded(MedalTheme::radius_sm())
        .bg(theme.bg_code)
        .border_1()
        .border_color(theme.border_subtle)
        .font_family(MedalTheme::mono_font())
        .text_size(MedalTheme::text_xs())
        .text_color(theme.text_muted)
        .child(keys.into())
}

fn tone_colors(tone: BadgeTone, theme: &MedalTheme) -> (gpui::Hsla, gpui::Hsla) {
    match tone {
        BadgeTone::Neutral => (theme.bg_surface_active, theme.text_secondary),
        BadgeTone::Accent => (theme.accent_subtle, theme.accent),
        BadgeTone::Success => (theme.success_subtle, theme.success),
        BadgeTone::Warning => (theme.warning_subtle, theme.warning),
        BadgeTone::Danger => (theme.danger_subtle, theme.danger),
        BadgeTone::Info => (theme.info_subtle, theme.info),
    }
}
