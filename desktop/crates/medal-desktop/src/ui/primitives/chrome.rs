//! Bare-GPUI design system chrome controls for Medal Desktop.
//!
//! All controls are pure stateless builders taking [`MedalTheme`] so Wave 2 views share crisp
//! macOS typography, hover/active/focus states, hairline borders, and Medal neutral CTA emphasis
//! without pulling in any external component library.

use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, BorrowAppContext as _, BoxShadow, ClipboardItem, Div, ElementId, FontWeight, Global, Hsla,
    InteractiveElement as _, IntoElement, ParentElement as _, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Window, div, hsla, point, px,
};

use crate::theme::MedalTheme;
use crate::ui::primitives::icons::{self, IconName};
use crate::ui::primitives::{BadgeTone, ButtonSize, ButtonVariant};

/// Duration that [`copy_button_with_feedback`] displays its emerald `Copied` confirmation state.
pub const COPY_FEEDBACK_DURATION: Duration = Duration::from_millis(1_500);

/// Optional callback invoked alongside clipboard writes by [`copy_button_with_handler`].
pub type CopyFeedbackHandler = Arc<dyn Fn(&str, &mut Window, &mut App) + Send + Sync>;

/// Lightweight GPUI [`Global`] tracking the most recently clicked copy button for transient
/// `"Copied"` feedback without allocating per-button entities.
#[derive(Debug, Default, Clone)]
pub struct CopyFeedbackState {
    active: Option<(ElementId, Instant)>,
}

impl Global for CopyFeedbackState {}

impl CopyFeedbackState {
    /// Return `true` when `id` was copied within [`COPY_FEEDBACK_DURATION`].
    pub fn is_copied(&self, id: &ElementId, now: Instant) -> bool {
        self.active.as_ref().is_some_and(|(active_id, copied_at)| {
            active_id == id && now.saturating_duration_since(*copied_at) < COPY_FEEDBACK_DURATION
        })
    }

    fn mark_copied(&mut self, id: ElementId, now: Instant) {
        self.active = Some((id, now));
    }

    /// Record `id` as copied at `now` for lazy copy button handlers.
    pub(crate) fn mark_copied_now(&mut self, id: ElementId, now: Instant) {
        self.mark_copied(id, now);
    }

    fn clear_if_matching(&mut self, id: &ElementId, stamped_at: Instant) -> bool {
        let matches = self
            .active
            .as_ref()
            .is_some_and(|(active_id, copied_at)| active_id == id && *copied_at == stamped_at);
        if matches {
            self.active = None;
        }
        matches
    }

    /// Clear transient copy feedback if `id` still matches `stamped_at`.
    pub(crate) fn clear_if_stamped(&mut self, id: &ElementId, stamped_at: Instant) -> bool {
        self.clear_if_matching(id, stamped_at)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ToolbarIcon {
    Plus,
    Folder,
    Permissions,
    Chevron(bool),
    Check,
}

/// Render legacy `ToolbarIcon` variants via crisp GPU-cached SVG assets.
pub(crate) fn toolbar_icon(icon: ToolbarIcon, color: Hsla) -> impl IntoElement {
    match icon {
        ToolbarIcon::Plus => icons::icon_sm(IconName::Plus, color).into_any_element(),
        ToolbarIcon::Folder => icons::icon_sm(IconName::Folder, color).into_any_element(),
        ToolbarIcon::Permissions => {
            icons::icon_sm(IconName::SlidersHorizontal, color).into_any_element()
        }
        ToolbarIcon::Chevron(open) => {
            let name = if open {
                IconName::ChevronUp
            } else {
                IconName::ChevronDown
            };
            div()
                .w(px(10.0))
                .h(px(14.0))
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .child(icons::icon_xs(name, color))
                .into_any_element()
        }
        ToolbarIcon::Check => icons::icon_sm(IconName::Check, color).into_any_element(),
    }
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

/// Compact square interactive SVG icon button (`26×26`) rendering a `14px` [`IconName`] with
/// variant-matched hover, active, and focus states.
pub fn svg_icon_button(
    id: impl Into<ElementId>,
    name: IconName,
    variant: ButtonVariant,
    theme: &MedalTheme,
) -> Stateful<Div> {
    svg_icon_button_sized(id, name, px(icons::ICON_SIZE_SM), variant, theme)
}

/// Compact square interactive SVG icon button with an explicit `icon_size` in logical pixels.
pub fn svg_icon_button_sized(
    id: impl Into<ElementId>,
    name: IconName,
    icon_size: gpui::Pixels,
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
        .cursor_pointer()
        .hover(move |s| {
            s.bg(palette.hover_bg)
                .text_color(palette.hover_text)
                .border_color(palette.hover_border)
        })
        .active(move |s| s.bg(palette.active_bg))
        .focus(move |s| s.border_color(focus_border))
        .child(icons::icon(name, icon_size, palette.text))
}

/// Dark- and light-mode high-contrast toggle switch track (`34×20px` pill with `14px` thumb).
///
/// Uses `theme.accent` + `theme.text_inverse` thumb when checked (`>15:1` contrast in both Dark
/// and Light themes) and a subtly bordered recessed surface track when unchecked.
pub fn toggle_switch_track(checked: bool, theme: &MedalTheme) -> Div {
    let (track_bg, track_border, knob_bg) = if checked {
        (theme.accent, theme.accent, theme.text_inverse)
    } else {
        let knob = if theme.is_dark {
            theme.text_secondary
        } else {
            gpui::white()
        };
        (theme.bg_surface_active, theme.border_strong, knob)
    };

    let knob_shadow = BoxShadow {
        color: if theme.is_dark {
            hsla(0.0, 0.0, 0.0, 0.35)
        } else {
            hsla(0.0, 0.0, 0.0, 0.16)
        },
        offset: point(px(0.0), px(1.0)),
        blur_radius: px(2.0),
        spread_radius: px(0.0),
    };

    div()
        .w(px(34.0))
        .h(px(20.0))
        .flex_shrink_0()
        .rounded_full()
        .bg(track_bg)
        .border_1()
        .border_color(track_border)
        .px(px(2.0))
        .flex()
        .items_center()
        .when(checked, gpui::Styled::justify_end)
        .child(
            div()
                .size(px(14.0))
                .rounded_full()
                .bg(knob_bg)
                .shadow(vec![knob_shadow]),
        )
}

/// Interactive dark- and light-safe toggle switch control ready for `.on_click(...)`.
pub fn toggle_switch(id: impl Into<ElementId>, checked: bool, theme: &MedalTheme) -> Stateful<Div> {
    let focus_border = theme.border_focus;
    let hover_bg = theme.hover_overlay();

    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .p(px(2.0))
        .rounded_full()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .focus(move |s| s.border_1().border_color(focus_border))
        .child(toggle_switch_track(checked, theme))
}

/// Compact 1-click clipboard copy button showing a transient emerald `Check` + `"Copied"` state
/// for [`COPY_FEEDBACK_DURATION`] after click.
///
/// Pass an empty `label` (`""`) for an icon-only copy button that expands cleanly to show the
/// checkmark confirmation when clicked.
pub fn copy_button_with_feedback(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    text_to_copy: impl Into<String>,
    theme: &MedalTheme,
    cx: &App,
) -> Stateful<Div> {
    copy_button_with_handler(id, label, text_to_copy, None, theme, cx)
}

/// Clipboard copy button with transient `"Copied"` feedback and an optional post-copy callback.
pub fn copy_button_with_handler(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    text_to_copy: impl Into<String>,
    on_copy: Option<CopyFeedbackHandler>,
    theme: &MedalTheme,
    cx: &App,
) -> Stateful<Div> {
    let element_id: ElementId = id.into();
    let base_label: SharedString = label.into();
    let payload = text_to_copy.into();
    let now = Instant::now();
    let is_copied = cx
        .try_global::<CopyFeedbackState>()
        .is_some_and(|state| state.is_copied(&element_id, now));

    let (bg, border, text_color, hover_bg, hover_text, icon_name) = if is_copied {
        (
            theme.success_subtle,
            theme.success.opacity(0.40),
            theme.success,
            theme.success_subtle,
            theme.success,
            IconName::Check,
        )
    } else {
        (
            theme.bg_elevated,
            theme.border_subtle,
            theme.text_secondary,
            theme.bg_surface_hover,
            theme.text_primary,
            IconName::Copy,
        )
    };
    let active_bg = theme.bg_surface_active;
    let id_for_click = element_id.clone();

    let mut btn = div()
        .id(element_id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap(px(4.0))
        .px(px(7.0))
        .py(px(2.0))
        .rounded(MedalTheme::radius_sm())
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(MedalTheme::text_xs())
        .font_weight(FontWeight::MEDIUM)
        .text_color(text_color)
        .whitespace_nowrap()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg).text_color(hover_text))
        .active(move |s| s.bg(active_bg))
        .on_click(move |_event, window, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(payload.clone()));
            if let Some(callback) = &on_copy {
                callback(&payload, window, cx);
            }
            let stamped_at = Instant::now();
            cx.update_default_global::<CopyFeedbackState, _>(|state, _cx| {
                state.mark_copied(id_for_click.clone(), stamped_at);
            });
            window.refresh();

            let clear_id = id_for_click.clone();
            window
                .spawn(cx, async move |cx| {
                    cx.background_executor().timer(COPY_FEEDBACK_DURATION).await;
                    let _ = cx.update(|window, cx| {
                        let cleared = cx.try_global::<CopyFeedbackState>().is_some()
                            && cx.update_global::<CopyFeedbackState, _>(|state, _cx| {
                                state.clear_if_matching(&clear_id, stamped_at)
                            });
                        if cleared {
                            window.refresh();
                        }
                    });
                })
                .detach();
        })
        .child(icons::icon_xs(icon_name, text_color));

    if is_copied {
        btn = btn.child("Copied");
    } else if !base_label.is_empty() {
        btn = btn.child(base_label);
    }

    btn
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
                let _ = svg_icon_button("svg-icon-btn", IconName::X, variant, &theme);
            }

            let _ = toggle_switch("toggle-on", true, &theme);
            let _ = toggle_switch("toggle-off", false, &theme);
            let _ = toggle_switch_track(true, &theme);
            let _ = toggle_switch_track(false, &theme);

            for icon_kind in [
                ToolbarIcon::Plus,
                ToolbarIcon::Folder,
                ToolbarIcon::Permissions,
                ToolbarIcon::Chevron(false),
                ToolbarIcon::Chevron(true),
                ToolbarIcon::Check,
            ] {
                let _ = toolbar_icon(icon_kind, theme.text_primary);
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

    #[test]
    fn copy_feedback_state_tracks_active_id_and_expires() {
        let mut state = CopyFeedbackState::default();
        let id_a = ElementId::Name(SharedString::new_static("copy-a"));
        let id_b = ElementId::Name(SharedString::new_static("copy-b"));
        let t0 = Instant::now();

        assert!(!state.is_copied(&id_a, t0));
        state.mark_copied(id_a.clone(), t0);
        assert!(state.is_copied(&id_a, t0));
        assert!(!state.is_copied(&id_b, t0));
        assert!(!state.is_copied(&id_a, t0 + COPY_FEEDBACK_DURATION));

        // Mismatched ID does not clear active feedback.
        assert!(!state.clear_if_matching(&id_b, t0));
        assert!(state.is_copied(&id_a, t0));

        // Matching ID and timestamp clears cleanly.
        assert!(state.clear_if_matching(&id_a, t0));
        assert!(!state.is_copied(&id_a, t0));
    }

    #[gpui::test]
    fn copy_button_with_feedback_writes_clipboard_and_updates_global_state(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::{Context, Render};

        struct CopyHost {
            theme: MedalTheme,
        }

        impl Render for CopyHost {
            fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                copy_button_with_feedback("test-copy-btn", "Copy", "hello world", &self.theme, cx)
                    .debug_selector(|| "test-copy-btn".into())
            }
        }

        let (_host, vcx) = cx.add_window_view(|_window, _cx| CopyHost {
            theme: MedalTheme::dark(),
        });
        vcx.run_until_parked();

        let bounds = vcx.debug_bounds("test-copy-btn");
        assert!(bounds.is_some());
        if let Some(rect) = bounds {
            vcx.simulate_click(rect.center(), gpui::Modifiers::none());
        }
        vcx.run_until_parked();

        assert_eq!(
            vcx.read_from_clipboard().and_then(|item| item.text()),
            Some("hello world".to_owned())
        );

        let id = ElementId::Name(SharedString::new_static("test-copy-btn"));
        let is_active = vcx.update(|_window, cx| {
            cx.try_global::<CopyFeedbackState>()
                .is_some_and(|s| s.is_copied(&id, Instant::now()))
        });
        assert!(is_active);
    }
}
