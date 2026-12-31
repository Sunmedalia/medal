use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use crate::theme::ThemePalette;
use crate::wrap::display_width;

use super::widgets::render_token_stacked_bar;
use super::*;

fn test_view() -> StatusBarView<'static> {
    StatusBarView {
        policy_mode: PolicyMode::AutoEdit,
        sandbox_enabled: true,
        model_id: "claude-sonnet-5-6",
        provider_ready: true,
        thinking: ThinkingMode::Adaptive {
            display: medal_core::ThinkingDisplay::Summarized,
        },
        effort: Some("high"),
        context_utilization_percent: 42,
        context_estimated_tokens: 84_000,
        context_window: 200_000,
        cumulative_usage: TokenUsage {
            input_tokens: 4_000,
            cache_read_tokens: 8_400,
            cache_write_tokens: 0,
            output_tokens: 3_200,
        },
        estimated_cost_usd: Some(0.042),
        workspace_name: "medal",
        git_branch: Some("main"),
        session_id: SessionId::new(),
        bg_job_count: 0,
        bg_jobs_summary: None,
        is_fullscreen: false,
        ctrl_c_armed: false,
        esc_armed: false,
    }
}

fn render_row_text(
    cfg: &StatusBarConfig,
    view: &StatusBarView<'_>,
    w: u16,
    h: u16,
    color: bool,
) -> Vec<String> {
    let theme = ThemePalette::adaptive(color);
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    render_status_bar(cfg, view, area, &mut buf, &theme);
    (0..h)
        .map(|y| {
            (0..w)
                .map(|x| buf.cell((x, y)).map_or(" ", ratatui::buffer::Cell::symbol))
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

#[test]
fn renders_all_chart_styles_monochrome_and_two_line_without_overflow() {
    let view = test_view();
    for style in [
        ContextChartStyle::Bar,
        ContextChartStyle::Ring,
        ContextChartStyle::Dots,
        ContextChartStyle::Gauge,
        ContextChartStyle::Text,
    ] {
        let mut cfg = StatusBarConfig {
            context_style: style,
            effort_style: EffortChartStyle::Bars,
            tokens_style: TokenChartStyle::Bar,
            ..StatusBarConfig::from_preset(StatusBarPreset::Rich)
        };
        for color in [true, false] {
            for w in [36u16, 52, 80, 120] {
                let rows = render_row_text(&cfg, &view, w, 2, color);
                assert_eq!(rows.len(), 2);
                for row in rows {
                    assert!(display_width(&row) <= usize::from(w));
                }
            }
        }
        cfg.layout = StatusBarLayout::SingleLine;
        let row = &render_row_text(&cfg, &view, 100, 1, true)[0];
        assert!(row.contains("42%"), "{row}");
        assert!(row.contains("▁▂▃"), "{row}");
    }
}

#[test]
fn config_roundtrips_json_and_matches_presets() {
    for preset in [
        StatusBarPreset::Balanced,
        StatusBarPreset::Rich,
        StatusBarPreset::Minimal,
        StatusBarPreset::Compact,
    ] {
        let cfg = StatusBarConfig::from_preset(preset);
        assert_eq!(cfg.matching_preset(), Some(preset));
        let json = serde_json::to_string(&cfg).unwrap();
        let decoded: StatusBarConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, cfg);
    }
}

#[test]
fn disabled_status_bar_still_shows_double_tap_prompts_and_preview_notice() {
    let cfg = StatusBarConfig {
        enabled: false,
        ..StatusBarConfig::default()
    };
    assert_eq!(desired_status_bar_height(&cfg, false, false, false), 0);
    assert_eq!(desired_status_bar_height(&cfg, false, true, false), 1);
    assert_eq!(desired_status_bar_height(&cfg, false, false, true), 1);

    let mut view = test_view();
    view.ctrl_c_armed = true;
    let ctrl_c = render_row_text(&cfg, &view, 60, 1, false);
    assert!(ctrl_c[0].contains("Ctrl+C again"), "{ctrl_c:?}");

    view.ctrl_c_armed = false;
    view.esc_armed = true;
    let esc = render_row_text(&cfg, &view, 60, 1, false);
    assert!(esc[0].contains("Esc again"), "{esc:?}");

    let area = Rect::new(0, 0, 72, 1);
    let mut buf = Buffer::empty(area);
    render_status_bar_preview(
        &cfg,
        &test_view(),
        area,
        &mut buf,
        &ThemePalette::adaptive(false),
    );
    let preview: String = (0..area.width)
        .filter_map(|x| buf.cell((x, 0)).map(ratatui::buffer::Cell::symbol))
        .collect();
    assert!(preview.contains("Status bar hidden"), "{preview}");
}

#[test]
fn narrow_width_prunes_low_priority_items_and_ignores_non_finite_cost() {
    let cfg = StatusBarConfig {
        left: vec![StatusItemKind::Workspace],
        right: vec![
            StatusItemKind::Context,
            StatusItemKind::Cost,
            StatusItemKind::ScreenMode,
        ],
        ..StatusBarConfig::default()
    };
    let mut view = test_view();
    view.estimated_cost_usd = Some(f64::INFINITY);
    let row = &render_row_text(&cfg, &view, 26, 1, false)[0];
    assert!(row.contains("medal"), "{row}");
    assert!(row.contains("42%"), "{row}");
    assert!(!row.contains("INLINE"), "{row}");
    assert!(!row.contains("inf"), "{row}");
}

#[test]
fn high_cache_hit_token_bar_preserves_nonzero_uncached_and_help_is_omitted() {
    assert!(!StatusItemKind::ALL.contains(&StatusItemKind::Help));
    for preset in [
        StatusBarPreset::Balanced,
        StatusBarPreset::Rich,
        StatusBarPreset::Minimal,
        StatusBarPreset::Compact,
    ] {
        let cfg = StatusBarConfig::from_preset(preset);
        assert!(
            !cfg.left
                .iter()
                .chain(cfg.right.iter())
                .chain(cfg.second_left.iter())
                .chain(cfg.second_right.iter())
                .any(|&k| k == StatusItemKind::Help)
        );
    }

    let legacy_json = r#"{
            "right": ["model", "effort", "context", "tokens", "cost", "help"]
        }"#;
    let parsed: StatusBarConfig = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(parsed.matching_preset(), Some(StatusBarPreset::Balanced));
    let view = test_view();
    let parsed_row = &render_row_text(&parsed, &view, 100, 1, false)[0];
    assert!(!parsed_row.contains("/help"), "{parsed_row}");

    let explicit_help = StatusBarConfig {
        right: vec![StatusItemKind::Help],
        ..StatusBarConfig::default()
    };
    let explicit_row = &render_row_text(&explicit_help, &view, 100, 1, false)[0];
    assert!(!explicit_row.contains("/help"), "{explicit_row}");

    let bar = render_token_stacked_bar(
        TokenUsage {
            input_tokens: 1_000,
            cache_read_tokens: 95_000,
            cache_write_tokens: 0,
            output_tokens: 1_000,
        },
        5,
        &ThemePalette::adaptive(false),
    );
    let glyphs: String = bar.iter().map(|s| s.content.as_ref()).collect();
    assert!(glyphs.contains('▓'), "{glyphs}");
    assert!(glyphs.contains('█'), "{glyphs}");
    assert!(glyphs.contains('▒'), "{glyphs}");
}

#[test]
fn git_branch_renders_in_full_without_18_char_truncation() {
    let mut view = test_view();
    let branch = "feat/tui-fullscreen-statusbar-slash-ux";
    view.git_branch = Some(branch);

    let single_cfg = StatusBarConfig {
        left: vec![
            StatusItemKind::Mode,
            StatusItemKind::Model,
            StatusItemKind::Effort,
            StatusItemKind::Git,
            StatusItemKind::Workspace,
        ],
        right: vec![StatusItemKind::Context],
        effort_style: EffortChartStyle::Bars,
        ..StatusBarConfig::default()
    };
    let single_row = &render_row_text(&single_cfg, &view, 140, 1, false)[0];
    assert!(single_row.contains(&format!("({branch})")), "{single_row}");
    assert!(single_row.contains("medal"), "{single_row}");
    assert!(!single_row.contains("/help"), "{single_row}");

    let rich_cfg = StatusBarConfig::from_preset(StatusBarPreset::Rich);
    let rich_rows = render_row_text(&rich_cfg, &view, 100, 2, false);
    assert!(
        rich_rows[1].contains(&format!("({branch})")),
        "{rich_rows:?}"
    );
    assert!(rich_rows[1].contains("medal"), "{rich_rows:?}");
    assert!(!rich_rows.join("\n").contains("/help"), "{rich_rows:?}");

    let narrow_row = &render_row_text(&single_cfg, &view, 40, 1, false)[0];
    assert!(display_width(narrow_row) <= 40, "{narrow_row}");
}

#[test]
fn long_vendor_prefixed_model_strips_vendor_to_preserve_model_and_effort() {
    let cfg = StatusBarConfig::default();
    let mut view = test_view();
    view.model_id = "workbuddy-ai/deepseek-v4.1-flash";
    let wide_row = &render_row_text(&cfg, &view, 100, 1, false)[0];
    assert!(wide_row.contains("deepseek-v4.1-flash"), "{wide_row}");
    assert!(!wide_row.contains("workbuddy-ai/"), "{wide_row}");

    view.model_id = "openai/gpt-6.3-astra";
    view.cumulative_usage = TokenUsage::default();
    view.estimated_cost_usd = None;
    let mid_row = &render_row_text(&cfg, &view, 58, 1, false)[0];
    assert!(mid_row.contains("gpt-6.3-astra"), "{mid_row}");
    assert!(!mid_row.contains("openai/"), "{mid_row}");
    assert!(mid_row.contains("high"), "{mid_row}");

    let tight_view = test_view();
    let narrow_row = &render_row_text(
        &cfg,
        &StatusBarView {
            model_id: "openai/gpt-6.3-astra",
            ..tight_view
        },
        56,
        1,
        false,
    )[0];
    assert!(narrow_row.contains("gp"), "{narrow_row}");
    assert!(!narrow_row.contains("openai/"), "{narrow_row}");

    view.model_id = "openai/gpt-5";
    let short_row = &render_row_text(&cfg, &view, 100, 1, false)[0];
    assert!(short_row.contains("openai/gpt-5"), "{short_row}");
}

#[test]
fn effort_levels_render_with_pairwise_distinct_styles_and_badges() {
    let levels = ["off", "low", "medium", "high", "xhigh", "max"];
    for color in [true, false] {
        let theme = ThemePalette::from_preset(crate::theme::ThemePreset::Dark, color);
        for style in [
            EffortChartStyle::Dots,
            EffortChartStyle::Bars,
            EffortChartStyle::Text,
        ] {
            let mut rendered = Vec::new();
            for effort in levels {
                let mode = if effort == "off" {
                    ThinkingMode::Disabled
                } else {
                    ThinkingMode::Adaptive {
                        display: medal_core::ThinkingDisplay::Summarized,
                    }
                };
                let spans = render_effort_widget(mode, Some(effort), style, &theme);
                let label_span = spans.last().unwrap();
                let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
                rendered.push((effort, text, label_span.style));
            }

            for i in 0..rendered.len() {
                for j in (i + 1)..rendered.len() {
                    assert_ne!(
                        rendered[i].1, rendered[j].1,
                        "text must differ between {} and {} ({style:?})",
                        rendered[i].0, rendered[j].0
                    );
                    if color {
                        assert_ne!(
                            rendered[i].2, rendered[j].2,
                            "color style must differ between {} and {} ({style:?})",
                            rendered[i].0, rendered[j].0
                        );
                    }
                }
            }
        }

        // 文字模式不再添加额外图标
        let badges: Vec<String> = levels
            .iter()
            .map(|&e| {
                let mode = if e == "off" {
                    ThinkingMode::Disabled
                } else {
                    ThinkingMode::Adaptive {
                        display: medal_core::ThinkingDisplay::Summarized,
                    }
                };
                render_effort_widget(mode, Some(e), EffortChartStyle::Text, &theme)
                    .into_iter()
                    .map(|s| s.content.into_owned())
                    .collect()
            })
            .collect();
        for (expected, got) in levels.iter().zip(&badges) {
            assert_eq!(got, expected);
        }
    }
}

#[test]
fn items_flow_from_the_left_without_expanding_gaps_on_wide_terminals() {
    let view = test_view();
    let cfg = StatusBarConfig::default();
    for width in [120, 200] {
        let row = &render_row_text(&cfg, &view, width, 1, false)[0];
        assert_eq!(
            row,
            "  auto-edit · medal (main) · claude-sonnet-5-6 high · 42% ctx · 15.6k tok · $0.042"
        );
    }

    let right_only = StatusBarConfig {
        left: Vec::new(),
        right: vec![StatusItemKind::Model],
        ..StatusBarConfig::default()
    };
    assert_eq!(
        render_row_text(&right_only, &view, 120, 1, false)[0],
        "  claude-sonnet-5-6"
    );
    let narrow_right = &render_row_text(&right_only, &view, 12, 1, false)[0];
    assert!(
        !narrow_right.trim().is_empty(),
        "right-only narrow bar must not vanish blank"
    );
}

#[test]
fn two_line_preview_and_live_bar_share_the_same_continuous_order() {
    use StatusItemKind as K;
    let view = test_view();
    let cfg = StatusBarConfig {
        layout: StatusBarLayout::TwoLine,
        left: vec![K::Model],
        right: vec![K::Effort, K::Context],
        second_left: vec![K::Workspace],
        second_right: vec![K::Git, K::Tokens, K::Cost],
        ..StatusBarConfig::default()
    };
    let rows = render_row_text(&cfg, &view, 120, 2, true);
    assert_eq!(rows[0], "  claude-sonnet-5-6 high · 42% ctx");
    assert_eq!(rows[1], "  medal (main) · 15.6k tok · $0.042");
    let area = Rect::new(0, 0, 120, 2);
    let theme = ThemePalette::adaptive(true);
    let mut live = Buffer::empty(area);
    let mut preview = Buffer::empty(area);
    render_status_bar(&cfg, &view, area, &mut live, &theme);
    render_status_bar_preview(&cfg, &view, area, &mut preview, &theme);
    assert_eq!(preview, live);
}

#[test]
fn single_line_preset_narrow_eight_cols_overflow_continue_and_mono_effort() {
    let mut sl = StatusBarConfig::from_preset(StatusBarPreset::Balanced);
    sl.second_left.clear();
    sl.second_right.push(StatusItemKind::Cost);
    assert_eq!(sl.matching_preset(), Some(StatusBarPreset::Balanced));

    // 宽度 8 时不留 2 格左边距；前置超宽项溢出后继续保留后续可放下的短项
    let mut view = test_view();
    view.git_branch = Some("feature/very-long-branch-name-for-overflow");
    let narrow = StatusBarConfig {
        left: vec![StatusItemKind::ScreenMode],
        right: Vec::new(),
        ..StatusBarConfig::default()
    };
    let mut view_fs = test_view();
    view_fs.is_fullscreen = true;
    let row8 = render_row_text(&narrow, &view_fs, 8, 1, false)[0].clone();
    assert_eq!(row8, "FULL");

    let overflow_cfg = StatusBarConfig {
        left: vec![
            StatusItemKind::Model,
            StatusItemKind::Git,
            StatusItemKind::Cost,
        ],
        right: Vec::new(),
        ..StatusBarConfig::default()
    };
    let row36 = render_row_text(&overflow_cfg, &view, 36, 1, false)[0].clone();
    assert!(!row36.contains("very-long-branch"), "{row36:?}");
    assert!(row36.contains("$0.042"), "{row36:?}");

    let mono = ThemePalette::adaptive(false);
    assert_ne!(mono.effort_low, mono.effort_medium);
}

#[test]
fn mode_and_model_are_plain_text_without_branding() {
    let mut view = test_view();
    view.policy_mode = PolicyMode::Standard;
    view.workspace_name = "studio";
    let wide = &render_row_text(&StatusBarConfig::default(), &view, 120, 1, true)[0];
    assert!(wide.contains("standard · studio (main)"), "{wide}");
    assert!(wide.contains("claude-sonnet-5-6"), "{wide}");
    assert!(!wide.contains("medal") && !wide.contains('❯'), "{wide}");

    let cfg = StatusBarConfig {
        left: vec![StatusItemKind::Mode],
        right: vec![StatusItemKind::Model],
        ..StatusBarConfig::default()
    };
    let width = u16::try_from(display_width("  standard · claude-sonnet-5-6  ")).unwrap();
    let tight = &render_row_text(&cfg, &view, width, 1, false)[0];
    assert_eq!(tight.trim(), "standard · claude-sonnet-5-6");
    view.provider_ready = false;
    let offline = &render_row_text(&cfg, &view, 80, 1, true)[0];
    assert_eq!(offline.trim(), "standard · No API key");
    for (mode, name) in [
        (PolicyMode::Plan, "plan"),
        (PolicyMode::AutoEdit, "auto-edit"),
        (PolicyMode::BypassApprovals, "auto"),
        (PolicyMode::DangerouslyBypassAll, "sandbox-yolo"),
        (PolicyMode::Yolo, "YOLO"),
    ] {
        view.policy_mode = mode;
        let row = &render_row_text(&cfg, &view, 80, 1, true)[0];
        assert_eq!(row.trim(), format!("{name} · No API key"));
    }
}

#[test]
fn token_usage_names_the_cache_rate_in_plain_text() {
    let view = test_view();
    for (style, expected) in [
        (TokenChartStyle::Compact, "12.4k in 3.2k out (67% cached)"),
        (TokenChartStyle::Detailed, "in:12.4k out:3.2k cache:67%"),
    ] {
        let cfg = StatusBarConfig {
            left: vec![StatusItemKind::Tokens],
            right: Vec::new(),
            tokens_style: style,
            ..StatusBarConfig::default()
        };
        assert_eq!(
            render_row_text(&cfg, &view, 80, 1, true)[0].trim(),
            expected
        );
    }
}

#[test]
fn responsive_row_preserves_context_and_safety_before_telemetry() {
    let cfg = StatusBarConfig::default();
    let mut view = test_view();
    view.policy_mode = PolicyMode::Standard;
    view.workspace_name = "项目";
    view.git_branch = Some("feature/中文分支");
    let wide = &render_row_text(&cfg, &view, 120, 1, true)[0];
    assert!(wide.contains("claude-sonnet-5-6 high"), "{wide}");
    for w in [30, 36, 48, 60] {
        let row = &render_row_text(&cfg, &view, w, 1, true)[0];
        assert!(row.contains("claude") && row.contains("42% ctx"), "{row}");
    }
    view.context_utilization_percent = 95;
    assert!(render_row_text(&cfg, &view, 16, 1, false)[0].contains("95% ctx"));
    view.policy_mode = PolicyMode::AutoEdit;
    let narrow = &render_row_text(&cfg, &view, 30, 1, false)[0];
    assert!(
        narrow.contains("auto-edit") && narrow.contains("95% ctx"),
        "{narrow}"
    );
    view.sandbox_enabled = false;
    view.policy_mode = PolicyMode::Yolo;
    let warning = &render_row_text(&cfg, &view, 36, 1, false)[0];
    assert!(
        warning.contains("sandbox off") && warning.contains("YOLO"),
        "{warning}"
    );
}
