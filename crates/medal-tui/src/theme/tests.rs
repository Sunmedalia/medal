use super::*;

#[test]
fn parses_colorfgbg_and_builds_distinct_theme_presets() {
    assert_eq!(parse_colorfgbg("0;15"), Some(true));
    assert_eq!(parse_colorfgbg("0;7"), Some(true));
    assert_eq!(parse_colorfgbg("15;0"), Some(false));
    assert_eq!(parse_colorfgbg("15;default;0"), Some(false));
    assert_eq!(parse_colorfgbg("invalid"), None);

    let dark = ThemePalette::from_preset(ThemePreset::Dark, true);
    let light = ThemePalette::from_preset(ThemePreset::Light, true);
    let hc = ThemePalette::from_preset(ThemePreset::HighContrast, true);
    let tc = ThemePalette::from_preset(ThemePreset::Truecolor, true);
    let mono = ThemePalette::from_preset(ThemePreset::Truecolor, false);

    assert!(!dark.is_light);
    assert!(light.is_light);
    assert_ne!(dark.brand, light.brand);
    assert_ne!(dark.accent, hc.accent);
    assert!(tc.truecolor);
    assert!(!mono.use_color);
    assert_eq!(mono.brand.fg, None);
}

#[test]
fn applies_custom_theme_config_overrides_and_parses_presets() {
    assert_eq!(ThemePreset::parse("dark"), Some(ThemePreset::Dark));
    assert_eq!(ThemePreset::parse("light"), Some(ThemePreset::Light));
    assert_eq!(
        ThemePreset::parse("high-contrast"),
        Some(ThemePreset::HighContrast)
    );
    assert_eq!(ThemePreset::parse("24bit"), Some(ThemePreset::Truecolor));
    assert_eq!(ThemePreset::parse("unknown"), None);

    let cfg = ThemeConfig {
        preset: ThemePreset::Dark,
        accent: Some("#ff8800".to_owned()),
        error: Some("light_red".to_owned()),
        ..ThemeConfig::default()
    };
    let palette = ThemePalette::from_config(&cfg, true);
    assert_eq!(palette.accent.fg, Some(Color::Rgb(0xff, 0x88, 0x00)));
    assert_eq!(palette.error.fg, Some(Color::LightRed));

    let dark = ThemePalette::from_preset(ThemePreset::Dark, true);
    let tc = ThemePalette::from_preset(ThemePreset::Truecolor, true);
    let hc = ThemePalette::from_preset(ThemePreset::HighContrast, true);
    assert_ne!(dark.cache_key(), palette.cache_key());
    assert_ne!(dark.cache_key(), tc.cache_key());
    assert_ne!(dark.cache_key(), hc.cache_key());
}

#[test]
fn parse_color_spec_rejects_multibyte_six_byte_hex_without_panicking() {
    assert_eq!(parse_color_spec("#你好"), None);
    assert_eq!(parse_color_spec("#a中bc"), None);
    assert_eq!(parse_color_spec("#zzzzzz"), None);
    assert_eq!(
        parse_color_spec("#ff8800"),
        Some(Color::Rgb(0xff, 0x88, 0x00))
    );
}

#[test]
fn resolve_auto_selects_truecolor_and_ansi_variants_cleanly() {
    let dark_tc = ThemePalette::resolve_auto(false, true);
    let light_tc = ThemePalette::resolve_auto(true, true);
    let dark_ansi = ThemePalette::resolve_auto(false, false);
    let light_ansi = ThemePalette::resolve_auto(true, false);

    assert_eq!(dark_tc.preset, ThemePreset::Auto);
    assert!(dark_tc.truecolor);
    assert!(!dark_tc.is_light);
    assert!(dark_tc.selection.bg.is_some());

    assert_eq!(light_tc.preset, ThemePreset::Auto);
    assert!(light_tc.truecolor);
    assert!(light_tc.is_light);
    assert!(light_tc.selection.bg.is_some());

    assert!(!dark_ansi.truecolor);
    assert!(!dark_ansi.is_light);
    assert!(!light_ansi.truecolor);
    assert!(light_ansi.is_light);

    assert_ne!(dark_tc.cache_key(), light_tc.cache_key());
    assert_ne!(dark_tc.cache_key(), dark_ansi.cache_key());
    assert_ne!(light_tc.cache_key(), light_ansi.cache_key());
}
