//! Design system tokens, macOS Dark/Light palettes, and layout metrics for Medal Desktop.

use gpui::{Global, Hsla, Pixels, Point, SharedString, WindowAppearance, point, px, rgb, rgba};

use crate::state::types::ThemePreference;

/// Layout, typography, spacing, and corner-radius metrics shared across all desktop views.
pub mod metrics {
    use gpui::{Pixels, Point, point, px};

    /// Canonical GPUI cross-platform system UI font family (SF Pro on macOS).
    pub const FONT_UI: &str = ".SystemUIFont";
    /// Default monospace font family for code blocks, diffs, and metadata badges.
    pub const FONT_MONO: &str = "Menlo";

    /// Height of the custom transparent macOS titlebar.
    pub const TITLEBAR_HEIGHT: f32 = 40.0;
    /// Leading horizontal padding reserved for macOS traffic-light window controls.
    pub const TRAFFIC_LIGHT_INSET_LEFT: f32 = 78.0;
    /// Default top-left coordinate of the macOS traffic-light cluster.
    pub const TRAFFIC_LIGHT_X: f32 = 12.0;
    /// Vertical center offset of the macOS traffic-light cluster inside the 40px titlebar.
    pub const TRAFFIC_LIGHT_Y: f32 = 13.5;

    /// Default width of the collapsible left workspace/session sidebar.
    pub const SIDEBAR_DEFAULT_WIDTH: f32 = 248.0;
    /// Minimum width of the left sidebar.
    pub const SIDEBAR_MIN_WIDTH: f32 = 200.0;
    /// Maximum width of the left sidebar.
    pub const SIDEBAR_MAX_WIDTH: f32 = 420.0;

    /// Default width of the collapsible right inspector drawer.
    pub const INSPECTOR_DEFAULT_WIDTH: f32 = 420.0;
    /// Minimum width of the right inspector drawer.
    pub const INSPECTOR_MIN_WIDTH: f32 = 320.0;
    /// Maximum width of the right inspector drawer.
    pub const INSPECTOR_MAX_WIDTH: f32 = 680.0;

    /// Minimum chat width with both drawers visible and two four-pixel resize handles.
    pub const CHAT_MIN_WIDTH: f32 = 372.0;

    /// Default main window size.
    pub const WINDOW_DEFAULT_WIDTH: f32 = 1320.0;
    /// Default main window height.
    pub const WINDOW_DEFAULT_HEIGHT: f32 = 860.0;
    /// Minimum main window width.
    pub const WINDOW_MIN_WIDTH: f32 = 900.0;
    /// Minimum main window height.
    pub const WINDOW_MIN_HEIGHT: f32 = 600.0;

    /// Extra-small caption / keyboard shortcut hint text size.
    pub const FONT_SIZE_XS: f32 = 11.0;
    /// Secondary label / metadata / badge text size.
    pub const FONT_SIZE_SM: f32 = 12.0;
    /// Standard body / chat prose text size.
    pub const FONT_SIZE_MD: f32 = 13.5;
    /// Subheading / card title text size.
    pub const FONT_SIZE_LG: f32 = 15.0;
    /// Primary heading / modal title text size.
    pub const FONT_SIZE_XL: f32 = 18.0;
    /// Code block / diff monospace text size.
    pub const FONT_SIZE_MONO: f32 = 12.5;

    /// Small radius for inline pills, code tags, and compact buttons.
    pub const RADIUS_SM: f32 = 4.0;
    /// Medium radius for buttons, inputs, and list items.
    pub const RADIUS_MD: f32 = 6.0;
    /// Large radius for cards, composer container, and popovers.
    pub const RADIUS_LG: f32 = 10.0;
    /// Extra-large radius for modal sheets.
    pub const RADIUS_XL: f32 = 14.0;
    /// Full pill corner radius.
    pub const RADIUS_PILL: f32 = 9999.0;

    /// 4px base spacing unit.
    pub const SPACE_1: f32 = 4.0;
    /// 8px spacing unit.
    pub const SPACE_2: f32 = 8.0;
    /// 12px spacing unit.
    pub const SPACE_3: f32 = 12.0;
    /// 16px spacing unit.
    pub const SPACE_4: f32 = 16.0;
    /// 20px spacing unit.
    pub const SPACE_5: f32 = 20.0;
    /// 24px spacing unit.
    pub const SPACE_6: f32 = 24.0;

    /// Titlebar height as GPUI [`Pixels`].
    pub const fn titlebar_height() -> Pixels {
        px(TITLEBAR_HEIGHT)
    }

    /// Leading left inset reserved for macOS traffic-light buttons.
    pub const fn traffic_light_inset_left() -> Pixels {
        px(TRAFFIC_LIGHT_INSET_LEFT)
    }

    /// macOS traffic-light button origin for [`gpui::TitlebarOptions`].
    pub const fn traffic_light_position() -> Point<Pixels> {
        point(px(TRAFFIC_LIGHT_X), px(TRAFFIC_LIGHT_Y))
    }
}

/// Complete semantic color palette and typography tokens for Medal Desktop.
///
/// Stored as a GPUI [`Global`] (updated whenever window appearance or [`ThemePreference`] changes)
/// and also passed directly by reference to stateless primitive render functions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MedalTheme {
    /// Whether this theme uses a dark background (used by syntax highlighting & contrast helpers).
    pub is_dark: bool,

    // --- Surfaces ---
    /// Primary content canvas background (`#141414` dark / `#FFFFFF` light).
    pub bg_canvas: Hsla,
    /// Sidebar, titlebar, and inspector chrome surface (`#191919` dark / `#F6F6F6` light).
    pub bg_sidebar: Hsla,
    /// Elevated cards, composer shell, popovers, and modal panels (`#222222` dark / `#FFFFFF` light).
    pub bg_elevated: Hsla,
    /// Subtle interactive hover background.
    pub bg_surface_hover: Hsla,
    /// Active / selected row or tab fill.
    pub bg_surface_active: Hsla,
    /// Code block and inline code chip background.
    pub bg_code: Hsla,
    /// User message bubble fill.
    pub bg_user_bubble: Hsla,
    /// Text input well background.
    pub bg_input: Hsla,
    /// Modal overlay backdrop scrim.
    pub bg_backdrop: Hsla,

    // --- Borders ---
    /// Primary hairline border.
    pub border: Hsla,
    /// Subtle inner divider line.
    pub border_subtle: Hsla,
    /// Emphasized border for hovered controls or active cards.
    pub border_strong: Hsla,
    /// Focus ring border color.
    pub border_focus: Hsla,

    // --- Typography ---
    /// High-contrast primary foreground text.
    pub text_primary: Hsla,
    /// Secondary descriptive text.
    pub text_secondary: Hsla,
    /// Muted captions, timestamps, and placeholders.
    pub text_muted: Hsla,
    /// Inverse foreground text rendered atop solid accent fills.
    pub text_inverse: Hsla,

    // --- Medal Brand Accent (Neutral) ---
    /// Primary Medal neutral accent (`#F4F4F4` dark / `#191919` light).
    pub accent: Hsla,
    /// Accent hover fill.
    pub accent_hover: Hsla,
    /// Soft translucent neutral tint for selected pills and callouts.
    pub accent_subtle: Hsla,
    /// Translucent neutral border.
    pub accent_border: Hsla,

    // --- Semantic Status ---
    /// Positive / completed / approved emerald accent.
    pub success: Hsla,
    /// Subtle emerald background tint.
    pub success_subtle: Hsla,
    /// Caution / waiting / warning amber accent.
    pub warning: Hsla,
    /// Subtle amber warning background tint.
    pub warning_subtle: Hsla,
    /// Destructive / error / denied coral-red accent.
    pub danger: Hsla,
    /// Subtle destructive background tint.
    pub danger_subtle: Hsla,
    /// Informational sky-blue accent.
    pub info: Hsla,
    /// Subtle informational background tint.
    pub info_subtle: Hsla,

    // --- Diff Highlights (Emerald / Coral) ---
    /// Added diff line background.
    pub diff_add_bg: Hsla,
    /// Added word-level inline emphasis background.
    pub diff_add_word_bg: Hsla,
    /// Added diff line gutter & marker foreground.
    pub diff_add_fg: Hsla,
    /// Removed diff line background.
    pub diff_del_bg: Hsla,
    /// Removed word-level inline emphasis background.
    pub diff_del_word_bg: Hsla,
    /// Removed diff line gutter & marker foreground.
    pub diff_del_fg: Hsla,
    /// Diff hunk header background.
    pub diff_hunk_bg: Hsla,
    /// Diff hunk header foreground.
    pub diff_hunk_fg: Hsla,

    // --- Text Editing & Selection ---
    /// Text selection highlight fill.
    pub selection_bg: Hsla,
    /// Caret / insertion cursor color.
    pub cursor: Hsla,
    /// IME preedit / marked text underline color.
    pub ime_underline: Hsla,
}

impl Global for MedalTheme {}

impl Default for MedalTheme {
    fn default() -> Self {
        Self::dark()
    }
}

impl MedalTheme {
    /// Construct the macOS Dark palette (`#141414` / `#191919` / `#222222`, neutral `#F4F4F4`).
    #[allow(clippy::unreadable_literal)]
    pub fn dark() -> Self {
        Self {
            is_dark: true,

            bg_canvas: rgb(0x141414).into(),
            bg_sidebar: rgb(0x191919).into(),
            bg_elevated: rgb(0x222222).into(),
            bg_surface_hover: rgb(0x2B2B2B).into(),
            bg_surface_active: rgb(0x333333).into(),
            bg_code: rgb(0x171717).into(),
            bg_user_bubble: rgb(0x272727).into(),
            bg_input: rgb(0x191919).into(),
            bg_backdrop: rgba(0x0000_0099).into(),

            border: rgb(0x323232).into(),
            border_subtle: rgb(0x282828).into(),
            border_strong: rgb(0x494949).into(),
            border_focus: rgb(0x888888).into(),

            text_primary: rgb(0xF6F6F6).into(),
            text_secondary: rgb(0xC6C6C6).into(),
            text_muted: rgb(0xA2A2A2).into(),
            text_inverse: rgb(0x141414).into(),

            accent: rgb(0xF4F4F4).into(),
            accent_hover: rgb(0xD6D6D6).into(),
            accent_subtle: rgba(0xFFFF_FF24).into(),
            accent_border: rgba(0xFFFF_FF66).into(),

            success: rgb(0x10B981).into(),
            success_subtle: rgba(0x10B9_8124).into(),
            warning: rgb(0xF59E0B).into(),
            warning_subtle: rgba(0xF59E_0B24).into(),
            danger: rgb(0xF87171).into(),
            danger_subtle: rgba(0xEF44_4428).into(),
            info: rgb(0x38BDF8).into(),
            info_subtle: rgba(0x38BD_F824).into(),

            diff_add_bg: rgba(0x10B9_811C).into(),
            diff_add_word_bg: rgba(0x10B9_8147).into(),
            diff_add_fg: rgb(0x34D399).into(),
            diff_del_bg: rgba(0xF43F_5E1F).into(),
            diff_del_word_bg: rgba(0xF43F_5E4A).into(),
            diff_del_fg: rgb(0xFB7185).into(),
            diff_hunk_bg: rgba(0x38BD_F814).into(),
            diff_hunk_fg: rgb(0x7DD3FC).into(),

            selection_bg: rgba(0xFFFF_FF3D).into(),
            cursor: rgb(0xF4F4F4).into(),
            ime_underline: rgb(0xF4F4F4).into(),
        }
    }

    /// Construct the macOS Light palette (`#FFFFFF` / `#F6F6F6` / `#FFFFFF`, neutral `#191919`).
    #[allow(clippy::unreadable_literal)]
    pub fn light() -> Self {
        Self {
            is_dark: false,

            bg_canvas: rgb(0xFFFFFF).into(),
            bg_sidebar: rgb(0xF6F6F6).into(),
            bg_elevated: rgb(0xFFFFFF).into(),
            bg_surface_hover: rgb(0xEFEFEF).into(),
            bg_surface_active: rgb(0xE6E6E6).into(),
            bg_code: rgb(0xF5F5F5).into(),
            bg_user_bubble: rgb(0xF2F2F2).into(),
            bg_input: rgb(0xFFFFFF).into(),
            bg_backdrop: rgba(0x0F17_2A59).into(),

            border: rgb(0xE1E1E1).into(),
            border_subtle: rgb(0xEEEEEE).into(),
            border_strong: rgb(0xCACACA).into(),
            border_focus: rgb(0x8A8A8A).into(),

            text_primary: rgb(0x161616).into(),
            text_secondary: rgb(0x383838).into(),
            text_muted: rgb(0x676767).into(),
            text_inverse: rgb(0xFFFFFF).into(),

            accent: rgb(0x191919).into(),
            accent_hover: rgb(0x363636).into(),
            accent_subtle: rgba(0x0000_000E).into(),
            accent_border: rgba(0x0000_0038).into(),

            success: rgb(0x059669).into(),
            success_subtle: rgba(0x0596_691A).into(),
            warning: rgb(0xB45309).into(),
            warning_subtle: rgba(0xD977_061A).into(),
            danger: rgb(0xDC2626).into(),
            danger_subtle: rgba(0xDC26_261A).into(),
            info: rgb(0x0284C7).into(),
            info_subtle: rgba(0x0284_C71A).into(),

            diff_add_bg: rgba(0x0596_6916).into(),
            diff_add_word_bg: rgba(0x0596_6938).into(),
            diff_add_fg: rgb(0x047857).into(),
            diff_del_bg: rgba(0xE11D_4816).into(),
            diff_del_word_bg: rgba(0xE11D_4838).into(),
            diff_del_fg: rgb(0xBE123C).into(),
            diff_hunk_bg: rgba(0x0284_C712).into(),
            diff_hunk_fg: rgb(0x0369A1).into(),

            selection_bg: rgba(0x0000_0029).into(),
            cursor: rgb(0x191919).into(),
            ime_underline: rgb(0x191919).into(),
        }
    }

    /// Map an OS [`WindowAppearance`] directly to the matching dark or light palette.
    pub fn for_appearance(appearance: WindowAppearance) -> Self {
        match appearance {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Self::dark(),
            WindowAppearance::Light | WindowAppearance::VibrantLight => Self::light(),
        }
    }

    /// Resolve a user [`ThemePreference`] against the current window [`WindowAppearance`].
    pub fn resolve(preference: ThemePreference, appearance: WindowAppearance) -> Self {
        match preference {
            ThemePreference::System => Self::for_appearance(appearance),
            ThemePreference::Light => Self::light(),
            ThemePreference::Dark => Self::dark(),
        }
    }

    /// Canonical system UI font family for GPUI text styling.
    pub fn ui_font() -> SharedString {
        SharedString::new_static(metrics::FONT_UI)
    }

    /// Canonical monospace font family for code blocks and diffs.
    pub fn mono_font() -> SharedString {
        SharedString::new_static(metrics::FONT_MONO)
    }

    /// Standard titlebar height.
    pub const fn titlebar_height() -> Pixels {
        metrics::titlebar_height()
    }

    /// Standard leading inset reserved for macOS traffic-light controls.
    pub const fn traffic_light_inset_left() -> Pixels {
        metrics::traffic_light_inset_left()
    }

    /// Standard macOS traffic-light control coordinates.
    pub const fn traffic_light_position() -> Point<Pixels> {
        metrics::traffic_light_position()
    }

    /// Small spacing helper (`4px`).
    pub const fn space_1() -> Pixels {
        px(metrics::SPACE_1)
    }

    /// Medium-small spacing helper (`8px`).
    pub const fn space_2() -> Pixels {
        px(metrics::SPACE_2)
    }

    /// Medium spacing helper (`12px`).
    pub const fn space_3() -> Pixels {
        px(metrics::SPACE_3)
    }

    /// Standard section padding helper (`16px`).
    pub const fn space_4() -> Pixels {
        px(metrics::SPACE_4)
    }

    /// Small corner radius (`4px`).
    pub const fn radius_sm() -> Pixels {
        px(metrics::RADIUS_SM)
    }

    /// Medium corner radius (`6px`).
    pub const fn radius_md() -> Pixels {
        px(metrics::RADIUS_MD)
    }

    /// Large corner radius (`10px`).
    pub const fn radius_lg() -> Pixels {
        px(metrics::RADIUS_LG)
    }

    /// Modal sheet corner radius (`14px`).
    pub const fn radius_xl() -> Pixels {
        px(metrics::RADIUS_XL)
    }

    /// Extra-small text size (`11px`).
    pub const fn text_xs() -> Pixels {
        px(metrics::FONT_SIZE_XS)
    }

    /// Small text size (`12px`).
    pub const fn text_sm() -> Pixels {
        px(metrics::FONT_SIZE_SM)
    }

    /// Standard body text size (`13.5px`).
    pub const fn text_md() -> Pixels {
        px(metrics::FONT_SIZE_MD)
    }

    /// Subheading text size (`15px`).
    pub const fn text_lg() -> Pixels {
        px(metrics::FONT_SIZE_LG)
    }

    /// Heading text size (`18px`).
    pub const fn text_xl() -> Pixels {
        px(metrics::FONT_SIZE_XL)
    }

    /// Monospace text size (`12.5px`).
    pub const fn text_mono() -> Pixels {
        px(metrics::FONT_SIZE_MONO)
    }

    /// Convenience helper for subtle borderless highlight matching light/dark contrast.
    pub fn subtle_hairline(&self) -> Hsla {
        self.border_subtle
    }

    /// Helper returning a readable label color for status pills against subtle tinted backgrounds.
    pub fn on_accent_subtle(&self) -> Hsla {
        self.accent
    }

    /// Helper returning the recommended `syntect` built-in theme name for this palette.
    pub const fn syntect_theme_name(&self) -> &'static str {
        if self.is_dark {
            "base16-ocean.dark"
        } else {
            "InspiredGitHub"
        }
    }

    /// Helper for consistent macOS translucent hover overlay over any surface.
    pub fn hover_overlay(&self) -> Hsla {
        if self.is_dark {
            rgba(0xFFFF_FF0F).into()
        } else {
            rgba(0x0000_000A).into()
        }
    }

    /// Helper for consistent pressed overlay over any surface.
    pub fn active_overlay(&self) -> Hsla {
        if self.is_dark {
            rgba(0xFFFF_FF1A).into()
        } else {
            rgba(0x0000_0014).into()
        }
    }

    /// Convert a [`Point<Pixels>`] offset relative to window origin for custom titlebars.
    pub const fn titlebar_traffic_lights() -> Point<Pixels> {
        point(px(metrics::TRAFFIC_LIGHT_X), px(metrics::TRAFFIC_LIGHT_Y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_resolves_appearance_and_preference() {
        assert!(MedalTheme::for_appearance(WindowAppearance::Dark).is_dark);
        assert!(MedalTheme::for_appearance(WindowAppearance::VibrantDark).is_dark);
        assert!(!MedalTheme::for_appearance(WindowAppearance::Light).is_dark);
        assert!(!MedalTheme::for_appearance(WindowAppearance::VibrantLight).is_dark);

        assert!(MedalTheme::resolve(ThemePreference::Dark, WindowAppearance::Light).is_dark);
        assert!(!MedalTheme::resolve(ThemePreference::Light, WindowAppearance::Dark).is_dark);
        assert!(MedalTheme::resolve(ThemePreference::System, WindowAppearance::Dark).is_dark);
        assert!(!MedalTheme::resolve(ThemePreference::System, WindowAppearance::Light).is_dark);
    }

    fn relative_luminance(color: Hsla) -> f32 {
        let rgba: gpui::Rgba = color.into();
        let linear = |c: f32| {
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * linear(rgba.r) + 0.7152 * linear(rgba.g) + 0.0722 * linear(rgba.b)
    }

    fn contrast_ratio(fg: Hsla, bg: Hsla) -> f32 {
        let l1 = relative_luminance(fg);
        let l2 = relative_luminance(bg);
        let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn warning_tokens_are_distinct_amber_with_wcag_aa_contrast() {
        for theme in [MedalTheme::dark(), MedalTheme::light()] {
            // Warning must be saturated amber rather than flat neutral gray.
            assert!(
                theme.warning.s > 0.7,
                "warning color should be saturated amber, got {:?}",
                theme.warning
            );
            assert_ne!(theme.warning, theme.accent);
            assert_ne!(theme.warning_subtle, theme.accent_subtle);

            // Warning foreground must achieve WCAG AA (>= 4.5:1) against canvas and elevated cards.
            assert!(
                contrast_ratio(theme.warning, theme.bg_canvas) >= 4.5,
                "warning contrast on bg_canvas too low for is_dark={}",
                theme.is_dark
            );
            assert!(
                contrast_ratio(theme.warning, theme.bg_elevated) >= 4.5,
                "warning contrast on bg_elevated too low for is_dark={}",
                theme.is_dark
            );
        }
    }
}
