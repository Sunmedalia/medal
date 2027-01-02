//! Bare-GPUI design system chrome controls for Medal Desktop.
//!
//! All controls are pure stateless builders taking [`MedalTheme`] so Wave 2 views share crisp
//! macOS typography, hover/active/focus states, hairline borders, and Medal neutral CTA emphasis
//! without pulling in any external component library.

use gpui::{
    BoxShadow, Div, ElementId, FontWeight, Hsla, InteractiveElement as _, ParentElement as _,
    SharedString, Stateful, StatefulInteractiveElement as _, Styled as _, div, hsla, point, px,
};

use crate::theme::MedalTheme;
use crate::ui::primitives::{BadgeTone, ButtonSize, ButtonVariant};

#[derive(Clone, Copy)]
pub(crate) enum ToolbarIcon {
    Plus,
    Branch,
    Folder,
    Permissions,
    Chevron(bool),
    Check,
}

/// Draw small controls at a fixed size, independent of the platform's symbol fallback font.
pub(crate) fn toolbar_icon(icon: ToolbarIcon, color: Hsla) -> impl gpui::IntoElement {
    let width = if matches!(icon, ToolbarIcon::Chevron(_)) {
        10.
    } else {
        14.
    };
    gpui::canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let at = |x, y| bounds.origin + point(px(x), px(y));
            let mut path = gpui::PathBuilder::stroke(px(1.35));
            let circle = |path: &mut gpui::PathBuilder, x: f32, y: f32| {
                let r = 1.75;
                path.move_to(at(x + r, y));
                for i in 1..=16_u8 {
                    let a = f32::from(i) * std::f32::consts::TAU / 16.;
                    path.line_to(at(x + r * a.cos(), y + r * a.sin()));
                }
                path.close();
            };
            match icon {
                ToolbarIcon::Plus => {
                    path.move_to(at(1.5, 7.));
                    path.line_to(at(12.5, 7.));
                    path.move_to(at(7., 1.5));
                    path.line_to(at(7., 12.5));
                }
                ToolbarIcon::Branch => {
                    path.move_to(at(3., 1.));
                    path.line_to(at(3., 9.));
                    path.move_to(at(3., 9.));
                    path.cubic_bezier_to(at(11., 5.), at(3., 6.), at(11., 9.));
                    circle(&mut path, 3., 11.);
                    circle(&mut path, 11., 3.);
                }
                ToolbarIcon::Folder => {
                    path.move_to(at(1., 3.));
                    path.curve_to(at(2., 2.), at(1., 2.));
                    path.line_to(at(5., 2.));
                    path.line_to(at(7., 4.));
                    path.line_to(at(12., 4.));
                    path.curve_to(at(13., 5.), at(13., 4.));
                    path.line_to(at(13., 11.));
                    path.curve_to(at(12., 12.), at(13., 12.));
                    path.line_to(at(2., 12.));
                    path.curve_to(at(1., 11.), at(1., 12.));
                    path.close();
                }
                ToolbarIcon::Permissions => {
                    for (x, y) in [(5., 4.), (9., 10.)] {
                        path.move_to(at(1., y));
                        path.line_to(at(x - 1.75, y));
                        circle(&mut path, x, y);
                        path.move_to(at(x + 1.75, y));
                        path.line_to(at(13., y));
                    }
                }
                ToolbarIcon::Chevron(open) => {
                    let (edge, tip) = if open { (8.5, 5.5) } else { (5.5, 8.5) };
                    path.add_polygon(&[at(1.5, edge), at(5., tip), at(8.5, edge)], false);
                }
                ToolbarIcon::Check => {
                    path.add_polygon(&[at(1.5, 7.), at(5.5, 11.), at(12.5, 3.)], false);
                }
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        },
    )
    .w(px(width))
    .h(px(14.))
    .flex_shrink_0()
}

/// Styled interactive button builder with hover, active, and focus states.
///
/// Note: GPUI disallows calling `.hover(...)` twice on the same element; attach `.on_click(...)`
/// directly to the returned [`Stateful<Div>`].
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    size: ButtonSize,
    theme: &MedalTheme,
) -> Stateful<Div> {
    let (height, pad_x, text_size, radius) = match size {
        ButtonSize::Sm => (
            px(24.0),
            px(8.0),
            MedalTheme::text_xs(),
            MedalTheme::radius_sm(),
        ),
        ButtonSize::Md => (
            px(30.0),
            MedalTheme::space_3(),
            MedalTheme::text_sm(),
            MedalTheme::radius_md(),
        ),
        ButtonSize::Lg => (
            px(36.0),
            MedalTheme::space_4(),
            MedalTheme::text_md(),
            MedalTheme::radius_md(),
        ),
    };

    let palette = button_palette(variant, theme);
    let focus_border = theme.border_focus;

    let mut el = div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap(MedalTheme::space_1())
        .h(height)
        .px(pad_x)
        .rounded(radius)
        .bg(palette.bg)
        .border_1()
        .border_color(palette.border)
        .text_color(palette.text)
        .text_size(text_size)
        .font_weight(palette.weight)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |s| {
            s.bg(palette.hover_bg)
                .text_color(palette.hover_text)
                .border_color(palette.hover_border)
        })
        .active(move |s| s.bg(palette.active_bg))
        .focus(move |s| s.border_color(focus_border));

    if matches!(variant, ButtonVariant::Primary) {
        el = el.shadow(vec![BoxShadow {
            color: if theme.is_dark {
                hsla(0.0, 0.0, 0.0, 0.28)
            } else {
                hsla(0.0, 0.0, 0.0, 0.10)
            },
            offset: point(px(0.0), px(1.0)),
            blur_radius: px(2.0),
            spread_radius: px(0.0),
        }]);
    }

    el.child(label.into())
}

/// Compact square interactive icon button builder with variant-matched hover/active/focus states.
pub fn icon_button(
    id: impl Into<ElementId>,
    icon: impl Into<SharedString>,
    variant: ButtonVariant,
    theme: &MedalTheme,
) -> Stateful<Div> {
    let palette = button_palette(variant, theme);
    let focus_border = theme.border_focus;

    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .size(px(26.0))
        .rounded(MedalTheme::radius_md())
        .bg(palette.bg)
        .border_1()
        .border_color(palette.border)
        .text_color(palette.text)
        .text_size(MedalTheme::text_sm())
        .cursor_pointer()
        .hover(move |s| {
            s.bg(palette.hover_bg)
                .text_color(palette.hover_text)
                .border_color(palette.hover_border)
        })
        .active(move |s| s.bg(palette.active_bg))
        .focus(move |s| s.border_color(focus_border))
        .child(icon.into())
}

/// Compact status badge with semantic tone styling.
pub fn badge(label: impl Into<SharedString>, tone: BadgeTone, theme: &MedalTheme) -> Div {
    let colors = tone_colors(tone, theme);
    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .px(px(6.0))
        .py(px(2.0))
        .rounded(MedalTheme::radius_sm())
        .bg(colors.bg)
        .border_1()
        .border_color(colors.border)
        .text_color(colors.text)
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .child(label.into())
}

/// Rounded metadata pill with semantic tone styling.
pub fn pill(label: impl Into<SharedString>, tone: BadgeTone, theme: &MedalTheme) -> Div {
    let colors = tone_colors(tone, theme);
    div()
        .flex()
        .flex_shrink_0()
        .items_center()
        .px(px(8.0))
        .py(px(2.0))
        .rounded_full()
        .bg(colors.bg)
        .border_1()
        .border_color(colors.border)
        .text_color(colors.text)
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::MEDIUM)
        .whitespace_nowrap()
        .child(label.into())
}

/// Interactive toggle/filter pill supporting an `active` selection state with hover/active polish.
pub fn interactive_pill(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    tone: BadgeTone,
    active: bool,
    theme: &MedalTheme,
) -> Stateful<Div> {
    let (bg, text, border, hover_bg, hover_text, weight) = if active {
        let colors = tone_colors(tone, theme);
        (
            colors.bg,
            colors.text,
            colors.border,
            colors.bg,
            colors.text,
            FontWeight::SEMIBOLD,
        )
    } else {
        (
            theme.bg_canvas.opacity(0.0),
            theme.text_secondary,
            theme.border_subtle,
            theme.bg_surface_hover,
            theme.text_primary,
            FontWeight::MEDIUM,
        )
    };
    let active_bg = theme.bg_surface_active;
    let focus_border = theme.border_focus;

    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .px(px(10.0))
        .py(px(3.0))
        .rounded_full()
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_color(text)
        .text_size(MedalTheme::text_xs())
        .font_weight(weight)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_text))
        .active(move |s| s.bg(active_bg))
        .focus(move |s| s.border_color(focus_border))
        .child(label.into())
}

/// 1px horizontal hairline divider.
pub fn divider(theme: &MedalTheme) -> Div {
    div()
        .w_full()
        .h(px(1.0))
        .flex_shrink_0()
        .bg(theme.border_subtle)
}

/// 1px vertical hairline divider for toolbars and split headers.
pub fn vertical_divider(theme: &MedalTheme) -> Div {
    div()
        .w(px(1.0))
        .h_full()
        .flex_shrink_0()
        .bg(theme.border_subtle)
}

/// Full-viewport dimmed modal overlay backdrop with centered child container.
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

/// Elevated card surface with 1px hairline border, large corner radius, and subtle macOS shadow.
pub fn card_shell(theme: &MedalTheme) -> Div {
    let shadow_color = if theme.is_dark {
        hsla(0.0, 0.0, 0.0, 0.28)
    } else {
        hsla(0.0, 0.0, 0.0, 0.06)
    };
    div()
        .flex()
        .flex_col()
        .rounded(MedalTheme::radius_lg())
        .bg(theme.bg_elevated)
        .border_1()
        .border_color(theme.border)
        .shadow(vec![BoxShadow {
            color: shadow_color,
            offset: point(px(0.0), px(2.0)),
            blur_radius: px(8.0),
            spread_radius: px(0.0),
        }])
}

/// Compact section header row for sidebar groups, inspector panels, and settings sheets.
pub fn section_header(title: impl Into<SharedString>, theme: &MedalTheme) -> Div {
    div()
        .w_full()
        .flex()
        .items_center()
        .justify_between()
        .px(MedalTheme::space_2())
        .py(MedalTheme::space_1())
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.text_muted)
        .child(title.into())
}

/// Centered calm empty-state placeholder for lists, drawers, and unconfigured workspaces.
pub fn empty_state(
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    theme: &MedalTheme,
) -> Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(MedalTheme::space_2())
        .px(MedalTheme::space_4())
        .py(px(32.0))
        .child(
            div()
                .text_size(MedalTheme::text_md())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.text_primary)
                .child(title.into()),
        )
        .child(
            div()
                .text_size(MedalTheme::text_sm())
                .text_color(theme.text_muted)
                .child(description.into()),
        )
}

/// Circular 7px semantic status indicator dot for tabs, sessions, and provider health rows.
pub fn status_dot(tone: BadgeTone, theme: &MedalTheme) -> Div {
    let color = match tone {
        BadgeTone::Neutral => theme.text_muted,
        BadgeTone::Accent => theme.accent,
        BadgeTone::Success => theme.success,
        BadgeTone::Warning => theme.warning,
        BadgeTone::Danger => theme.danger,
        BadgeTone::Info => theme.info,
    };
    div().size(px(7.0)).flex_shrink_0().rounded_full().bg(color)
}

#[derive(Clone, Copy)]
struct ButtonPalette {
    bg: Hsla,
    text: Hsla,
    border: Hsla,
    hover_bg: Hsla,
    hover_text: Hsla,
    hover_border: Hsla,
    active_bg: Hsla,
    weight: FontWeight,
}

#[derive(Clone, Copy)]
struct ToneColors {
    bg: Hsla,
    text: Hsla,
    border: Hsla,
}

fn button_palette(variant: ButtonVariant, theme: &MedalTheme) -> ButtonPalette {
    match variant {
        ButtonVariant::Primary => ButtonPalette {
            bg: theme.accent,
            text: theme.text_inverse,
            border: theme.accent,
            hover_bg: theme.accent_hover,
            hover_text: theme.text_inverse,
            hover_border: theme.accent_hover,
            active_bg: theme.accent.opacity(0.86),
            weight: FontWeight::SEMIBOLD,
        },
        ButtonVariant::Secondary => ButtonPalette {
            bg: theme.bg_elevated,
            text: theme.text_primary,
            border: theme.border,
            hover_bg: theme.bg_surface_hover,
            hover_text: theme.text_primary,
            hover_border: theme.border_strong,
            active_bg: theme.bg_surface_active,
            weight: FontWeight::MEDIUM,
        },
        ButtonVariant::Ghost => {
            let transparent = theme.bg_canvas.opacity(0.0);
            ButtonPalette {
                bg: transparent,
                text: theme.text_secondary,
                border: transparent,
                hover_bg: theme.bg_surface_hover,
                hover_text: theme.text_primary,
                hover_border: transparent,
                active_bg: theme.bg_surface_active,
                weight: FontWeight::MEDIUM,
            }
        }
        ButtonVariant::Danger => ButtonPalette {
            bg: theme.danger,
            text: theme.text_inverse,
            border: theme.danger,
            hover_bg: theme.danger.opacity(0.90),
            hover_text: theme.text_inverse,
            hover_border: theme.danger.opacity(0.90),
            active_bg: theme.danger.opacity(0.80),
            weight: FontWeight::SEMIBOLD,
        },
    }
}

fn tone_colors(tone: BadgeTone, theme: &MedalTheme) -> ToneColors {
    match tone {
        BadgeTone::Neutral => ToneColors {
            bg: theme.bg_surface_active,
            text: theme.text_secondary,
            border: theme.border,
        },
        BadgeTone::Accent => ToneColors {
            bg: theme.accent_subtle,
            text: theme.accent,
            border: theme.accent_border,
        },
        BadgeTone::Success => ToneColors {
            bg: theme.success_subtle,
            text: theme.success,
            border: theme.success.opacity(0.35),
        },
        BadgeTone::Warning => ToneColors {
            bg: theme.warning_subtle,
            text: theme.warning,
            border: theme.warning.opacity(0.35),
        },
        BadgeTone::Danger => ToneColors {
            bg: theme.danger_subtle,
            text: theme.danger,
            border: theme.danger.opacity(0.35),
        },
        BadgeTone::Info => ToneColors {
            bg: theme.info_subtle,
            text: theme.info,
            border: theme.info.opacity(0.35),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_all_chrome_primitives_across_variants_sizes_and_themes() {
        for theme in [MedalTheme::dark(), MedalTheme::light()] {
            for variant in [
                ButtonVariant::Primary,
                ButtonVariant::Secondary,
                ButtonVariant::Ghost,
                ButtonVariant::Danger,
            ] {
                for size in [ButtonSize::Sm, ButtonSize::Md, ButtonSize::Lg] {
                    let _ = button("btn", "Action", variant, size, &theme);
                }
                let _ = icon_button("icon-btn", "×", variant, &theme);
            }

            for tone in [
                BadgeTone::Neutral,
                BadgeTone::Accent,
                BadgeTone::Success,
                BadgeTone::Warning,
                BadgeTone::Danger,
                BadgeTone::Info,
            ] {
                let _ = badge("Label", tone, &theme);
                let _ = pill("Tag", tone, &theme);
                let _ = interactive_pill("ipill-on", "Active", tone, true, &theme);
                let _ = interactive_pill("ipill-off", "Inactive", tone, false, &theme);
                let _ = status_dot(tone, &theme);
            }

            let _ = divider(&theme);
            let _ = vertical_divider(&theme);
            let _ = card_shell(&theme);
            let _ = modal_backdrop("modal", &theme);
            let _ = section_header("WORKSPACES", &theme);
            let _ = empty_state("No changes", "Your working tree is clean.", &theme);
        }
    }
}
