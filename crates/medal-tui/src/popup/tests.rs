use super::fuzzy::highlight_matched_str;
use super::overlay_approval::{MAX_APPROVAL_JSON_PREVIEW_LINES, build_approval_preview_lines};
use super::overlay_picker::picker_height;
use super::*;
use crate::theme::ThemePalette;
use crate::wrap::display_width;
use medal_protocol::{CapabilityKind, ToolCallId, TurnId, WireProtocol};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

#[test]
fn fuzzy_matcher_ranks_prefix_and_segments_higher_and_tracks_indices() {
    let (s1, idx1) = fuzzy_score("crates/medal-tui/src/state.rs", "state").unwrap();
    let (s2, _) =
        fuzzy_score("crates/medal-store/src/lib.rs", "state").unwrap_or((i32::MIN, vec![]));
    assert!(s1 > s2);
    assert_eq!(idx1.len(), 5);
}

#[test]
fn autocomplete_matches_slash_commands_args_and_at_paths() {
    let cmds = vec![
        SlashCommandItem {
            name: "model".to_owned(),
            aliases: vec!["m".to_owned()],
            category: "Model".to_owned(),
            arg_hint: Some("[model_id]".to_owned()),
            summary: "Switch model".to_owned(),
            completer: SlashCompleterKind::ModelId,
        },
        SlashCommandItem {
            name: "mode".to_owned(),
            aliases: vec![],
            category: "Model".to_owned(),
            arg_hint: Some("[mode]".to_owned()),
            summary: "Switch mode".to_owned(),
            completer: SlashCompleterKind::PolicyMode,
        },
    ];
    let models = vec![ModelOption {
        provider_id: "anthropic".to_owned(),
        model_id: "claude-sonnet-5-6".to_owned(),
        display_name: "Sonnet 5.6".to_owned(),
        protocol: WireProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: 128_000,
        supports_thinking: true,
        input_per_mtok: Some(3.0),
        output_per_mtok: Some(15.0),
        auth_ready: true,
        auth_tag: Some("env".to_owned()),
    }];
    let files = FileIndex {
        files: vec![
            ".github/".to_owned(),
            "src/".to_owned(),
            "src/main.rs".to_owned(),
            "Cargo.toml".to_owned(),
        ],
        ready: true,
    };

    let mut pop = AutocompletePopup::default();
    pop.recompute("/mo", 3, &cmds, &models, &[], &[], &files);
    assert!(pop.visible);
    assert!(pop.items.iter().any(|it| it.replacement == "/model"));

    pop.recompute("/model son", 10, &cmds, &models, &[], &[], &files);
    assert!(pop.visible);
    assert_eq!(pop.items[0].replacement, "claude-sonnet-5-6");

    pop.recompute("@", 1, &cmds, &models, &[], &[], &files);
    assert_eq!(
        pop.items
            .iter()
            .map(|i| i.display.as_str())
            .collect::<Vec<_>>(),
        ["@Cargo.toml", "@src/"]
    );
    pop.recompute("@.git", 5, &cmds, &models, &[], &[], &files);
    assert_eq!(pop.items[0].display, "@.github/");
    assert!(!pop.items[0].append_space);

    pop.recompute("read @src/ma", 12, &cmds, &models, &[], &[], &files);
    assert!(pop.visible);
    assert_eq!(pop.items[0].replacement, "@src/main.rs");
}

#[test]
fn highlight_matched_str_respects_max_width_for_trailing_cjk() {
    let theme = ThemePalette::adaptive(true);
    let spans = highlight_matched_str("ab你好", &[0], theme.normal, theme.match_highlight, 3);
    let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
    assert_eq!(text, "ab…");
    assert!(display_width(&text) <= 3);
}

#[test]
fn picker_box_sizes_exact_rows_scrolls_short_terminals_and_aligns_highlights() {
    let theme = ThemePalette::adaptive(true);
    let models = vec![
        ModelOption {
            provider_id: "anthropic".to_owned(),
            model_id: "alpha-model".to_owned(),
            display_name: "Alpha".to_owned(),
            protocol: WireProtocol::AnthropicMessages,
            context_window: 200_000,
            max_output_tokens: 16_000,
            supports_thinking: true,
            input_per_mtok: None,
            output_per_mtok: None,
            auth_ready: true,
            auth_tag: None,
        },
        ModelOption {
            provider_id: "openai".to_owned(),
            model_id: "beta-model".to_owned(),
            display_name: "Beta".to_owned(),
            protocol: WireProtocol::OpenAiResponses,
            context_window: 200_000,
            max_output_tokens: 16_000,
            supports_thinking: true,
            input_per_mtok: None,
            output_per_mtok: None,
            auth_ready: false,
            auth_tag: None,
        },
        ModelOption {
            provider_id: "deepseek".to_owned(),
            model_id: "gamma-model".to_owned(),
            display_name: "Gamma".to_owned(),
            protocol: WireProtocol::OpenAiChat,
            context_window: 128_000,
            max_output_tokens: 8_000,
            supports_thinking: true,
            input_per_mtok: None,
            output_per_mtok: None,
            auth_ready: true,
            auth_tag: None,
        },
    ];

    let mut picker = PickerState::new("Switch Model", models, false);
    assert_eq!(picker_height(picker.filtered.len(), 20), 6);

    picker.filter = "gamma".to_owned();
    picker.refilter(|m| Some(format!("{} {}", m.provider_id, m.model_id)));
    let area = Rect::new(0, 0, 60, picker_height(picker.filtered.len(), 20));
    let mut buf = Buffer::empty(area);
    render_picker_box(
        &picker,
        area,
        &mut buf,
        &theme,
        |m| (m.model_id.clone(), m.provider_id.clone(), false),
        " hint ",
    );
    // 选中行（row 2）不应因为复合 key 的前缀偏移把 highlight 错标，且底栏为细线 + 快捷键提示（row 3）
    assert_eq!(buf.cell((0, 3)).unwrap().symbol(), "─");
    assert_eq!(buf.cell((3, 3)).unwrap().symbol(), "h");

    // 矮终端下即使 selected > visible_rows，选中项仍能滚动进入可见窗口
    let mut full_picker = PickerState::new("Switch Model", picker.items.clone(), false);
    full_picker.select_next();
    full_picker.select_next();
    let short_area = Rect::new(0, 0, 60, 5); // visible_rows = 2
    let mut short_buf = Buffer::empty(short_area);
    render_picker_box(
        &full_picker,
        short_area,
        &mut short_buf,
        &theme,
        |m| (m.model_id.clone(), m.provider_id.clone(), false),
        " hint ",
    );
    let row3: String = (0..60)
        .map(|x| short_buf.cell((x, 3)).unwrap().symbol())
        .collect();
    assert!(
        row3.contains("gamma-model"),
        "missing selected item in {row3:?}"
    );
}

#[test]
fn help_overlay_only_styles_shortcut_header_rows_when_scrolled() {
    let theme = ThemePalette::adaptive(true);
    let cmds: Vec<SlashCommandItem> = (0..6)
        .map(|i| SlashCommandItem {
            name: format!("cmd{i}"),
            aliases: Vec::new(),
            category: "Cat".to_owned(),
            arg_hint: None,
            summary: format!("summary {i}"),
            completer: SlashCompleterKind::None,
        })
        .collect();
    let area = Rect::new(0, 0, 80, 6);
    let mut un_scrolled = Buffer::empty(area);
    render_help_overlay(0, &cmds, area, &mut un_scrolled, &theme);
    assert_eq!(
        un_scrolled.cell((2, 1)).unwrap().style().fg,
        theme.card_title.fg
    );
    assert_eq!(
        un_scrolled.cell((2, 2)).unwrap().style().fg,
        theme.key_hint.fg
    );

    let mut buf = Buffer::empty(area);
    render_help_overlay(6, &cmds, area, &mut buf, &theme);
    assert_eq!(buf.cell((2, 1)).unwrap().symbol(), "/");
    assert_eq!(buf.cell((2, 1)).unwrap().style().fg, theme.accent.fg);
}

#[test]
fn autocomplete_matches_aliases_quotes_spaces_and_scrolls_short_terminal() {
    let theme = ThemePalette::adaptive(false);
    let cmds = vec![
        SlashCommandItem {
            name: "rewind".to_owned(),
            aliases: vec!["undo".to_owned()],
            category: "Session".to_owned(),
            arg_hint: None,
            summary: "Rewind to a checkpoint".to_owned(),
            completer: SlashCompleterKind::None,
        },
        SlashCommandItem {
            name: "cmd1".to_owned(),
            aliases: Vec::new(),
            category: "Cat".to_owned(),
            arg_hint: None,
            summary: "one".to_owned(),
            completer: SlashCompleterKind::None,
        },
        SlashCommandItem {
            name: "cmd2".to_owned(),
            aliases: Vec::new(),
            category: "Cat".to_owned(),
            arg_hint: None,
            summary: "two".to_owned(),
            completer: SlashCompleterKind::None,
        },
        SlashCommandItem {
            name: "cmd3".to_owned(),
            aliases: Vec::new(),
            category: "Cat".to_owned(),
            arg_hint: None,
            summary: "three".to_owned(),
            completer: SlashCompleterKind::None,
        },
        SlashCommandItem {
            name: "cmd4".to_owned(),
            aliases: Vec::new(),
            category: "Cat".to_owned(),
            arg_hint: None,
            summary: "four".to_owned(),
            completer: SlashCompleterKind::None,
        },
        SlashCommandItem {
            name: "cmd5".to_owned(),
            aliases: Vec::new(),
            category: "Cat".to_owned(),
            arg_hint: None,
            summary: "five".to_owned(),
            completer: SlashCompleterKind::None,
        },
    ];
    let files = FileIndex {
        files: vec!["docs/my spec.md".to_owned()],
        ready: true,
    };

    let mut popup = AutocompletePopup::default();
    // 别名匹配：/und -> /rewind
    popup.recompute("/und", 4, &cmds, &[], &[], &[], &files);
    let first = popup.current().expect("alias candidate");
    assert_eq!(first.replacement, "/rewind");
    assert!(first.description.contains("/undo"));

    // 带空格路径用 @"..." 包裹
    popup.recompute("@spec", 5, &cmds, &[], &[], &[], &files);
    let file_hit = popup.current().expect("file candidate");
    assert_eq!(file_hit.display, "@docs/my spec.md");
    assert_eq!(file_hit.replacement, "@\"docs/my spec.md\"");

    // 落在 UTF-8 多字节字符中间的 cursor 不 panic
    popup.recompute("中文测试", 2, &cmds, &[], &[], &[], &files);
    assert!(!popup.visible);

    // 矮终端下滚动渲染（visible_rows = 3, selected = 5）
    popup.recompute("/", 1, &cmds, &[], &[], &[], &files);
    for _ in 0..5 {
        popup.select_next();
    }
    let area = Rect::new(0, 0, 40, 5);
    let mut buf = Buffer::empty(area);
    popup.render(area, &mut buf, &theme);
    assert_eq!(buf.cell((39, 0)).unwrap().symbol(), "─");
    let rows: String = (1..4)
        .map(|y| {
            (0..40)
                .map(|x| buf.cell((x, y)).unwrap().symbol())
                .collect::<String>()
        })
        .collect();
    assert!(rows.contains("/rewind"));
}

#[test]
fn approval_overlay_renders_narrow_and_tall_layouts_with_click_targets() {
    let theme = ThemePalette::adaptive(false);
    // 审批卡片只显示一次命令，无彩色侧栏
    let mut app = ApprovalOverlayState::default();
    app.push(PendingApproval {
        turn_id: TurnId::new(),
        call_id: ToolCallId::new("c_narrow").unwrap(),
        tool_name: "shell_exec".to_owned(),
        input: serde_json::json!({"command": "echo ok"}),
        capability: CapabilityKind::ProcessExec,
        reason: "allow shell".to_owned(),
        options: medal_protocol::ApprovalOptions::default(),
    });
    let app_area = Rect::new(0, 0, 50, 9);
    let mut app_buf = Buffer::empty(app_area);
    app.render(app_area, &mut app_buf, &theme, false);
    for y in 0..8 {
        assert_ne!(app_buf.cell((0, y)).unwrap().symbol(), "▎");
    }
    let app_text: String = app_buf
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(app_text.contains("Run this command?"), "{app_text}");
    assert!(app_text.contains("$ echo ok"), "{app_text}");
    assert_eq!(app_text.matches("echo ok").count(), 1);
    assert!(app_text.contains("[y]"), "{app_text}");

    // 高终端下渲染纵向带说明选项列表，并支持精确命中点击区域
    let tall_area = Rect::new(0, 0, 72, 13);
    let mut tall_buf = Buffer::empty(tall_area);
    app.render(tall_area, &mut tall_buf, &theme, false);
    let tall_text: String = tall_buf
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(tall_text.contains("Allow once"), "{tall_text}");
    assert!(tall_text.contains("Allow for session"), "{tall_text}");
    assert!(tall_text.contains("Allow + Auto-Edit"), "{tall_text}");
    assert_eq!(app.hit_test_option(4, 8), Some(0));
    assert_eq!(app.hit_test_option(4, 11), Some(3));
}

#[test]
fn autocomplete_strips_vendor_prefix_on_narrow_width() {
    let cmds = vec![SlashCommandItem {
        name: "model".to_owned(),
        aliases: Vec::new(),
        category: "Model".to_owned(),
        arg_hint: Some("[model_id]".to_owned()),
        summary: "Switch model".to_owned(),
        completer: SlashCompleterKind::ModelId,
    }];
    let files = FileIndex::default();
    let theme = ThemePalette::adaptive(true);
    let mut model_popup = AutocompletePopup::default();
    let long_model = ModelOption {
        provider_id: "workbuddy-ai".to_owned(),
        model_id: "workbuddy-ai/deepseek-v4.1-flash".to_owned(),
        display_name: "DeepSeek V4.1 Flash".to_owned(),
        protocol: WireProtocol::OpenAiChat,
        context_window: 128_000,
        max_output_tokens: 8_192,
        supports_thinking: true,
        input_per_mtok: None,
        output_per_mtok: None,
        auth_ready: true,
        auth_tag: None,
    };
    let input = "/model deep";
    model_popup.recompute(input, input.len(), &cmds, &[long_model], &[], &[], &files);
    assert_eq!(
        model_popup.current().unwrap().replacement,
        "workbuddy-ai/deepseek-v4.1-flash"
    );
    let narrow_area = Rect::new(0, 0, 44, 4);
    let mut narrow_buf = Buffer::empty(narrow_area);
    model_popup.render(narrow_area, &mut narrow_buf, &theme);
    let line_text: String = (0..44)
        .map(|x| narrow_buf.cell((x, 1)).unwrap().symbol())
        .collect();
    assert!(line_text.contains("deepseek-v4.1-flash"), "{line_text}");
    assert!(!line_text.contains("workbuddy-ai/"), "{line_text}");
}

#[test]
fn generic_mcp_approval_json_preview_is_bounded() {
    let theme = ThemePalette::adaptive(true);
    let giant_payload = "x".repeat(128 * 1024);
    let req = PendingApproval {
        turn_id: TurnId::new(),
        call_id: ToolCallId::new("mcp_giant").unwrap(),
        tool_name: "mcp__server__giant_tool".to_owned(),
        input: serde_json::json!({
            "blob": giant_payload,
            "items": (0..500).collect::<Vec<i32>>(),
        }),
        capability: CapabilityKind::Network,
        reason: "MCP external call".to_owned(),
        options: medal_protocol::ApprovalOptions::default(),
    };
    let preview = build_approval_preview_lines(&req, 80, &theme);
    assert!(
        preview.len() <= MAX_APPROVAL_JSON_PREVIEW_LINES + 1,
        "preview was not bounded: {} lines",
        preview.len()
    );
    let joined: String = preview
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("truncated"), "missing truncation notice");
}

#[test]
fn model_autocomplete_excludes_unauthenticated_models() {
    let cmds = vec![SlashCommandItem {
        name: "model".to_owned(),
        aliases: vec!["m".to_owned()],
        category: "Model".to_owned(),
        arg_hint: Some("[model_id]".to_owned()),
        summary: "Switch model".to_owned(),
        completer: SlashCompleterKind::ModelId,
    }];
    let models = vec![
        ModelOption {
            provider_id: "anthropic".to_owned(),
            model_id: "claude-sonnet-5-6".to_owned(),
            display_name: "Sonnet".to_owned(),
            protocol: WireProtocol::AnthropicMessages,
            context_window: 1_000_000,
            max_output_tokens: 128_000,
            supports_thinking: true,
            input_per_mtok: None,
            output_per_mtok: None,
            auth_ready: false,
            auth_tag: Some("no key".to_owned()),
        },
        ModelOption {
            provider_id: "my-gw".to_owned(),
            model_id: "qwen3-coder".to_owned(),
            display_name: "Qwen3 Coder".to_owned(),
            protocol: WireProtocol::OpenAiChat,
            context_window: 128_000,
            max_output_tokens: 16_000,
            supports_thinking: true,
            input_per_mtok: None,
            output_per_mtok: None,
            auth_ready: true,
            auth_tag: Some("auth.json".to_owned()),
        },
    ];
    let files = FileIndex::default();
    let mut popup = AutocompletePopup::default();
    popup.recompute("/model ", 7, &cmds, &models, &[], &[], &files);
    assert!(popup.visible);
    assert_eq!(popup.items.len(), 1);
    assert_eq!(popup.items[0].replacement, "qwen3-coder");

    popup.recompute("/model my-gw/", 13, &cmds, &models, &[], &[], &files);
    assert!(popup.visible);
    assert_eq!(popup.items[0].replacement, "my-gw/qwen3-coder");
}

#[test]
fn effort_quick_select_renders_distinct_meters_and_styles() {
    let theme = ThemePalette::adaptive(true);
    let qs = QuickSelectOverlayState::new(
        "Thinking Effort (/effort)",
        "effort",
        vec![
            QuickSelectItem {
                value: "low".to_owned(),
                label: "low".to_owned(),
                description: "Low".to_owned(),
                is_active: false,
                locked: false,
            },
            QuickSelectItem {
                value: "high".to_owned(),
                label: "high".to_owned(),
                description: "High".to_owned(),
                is_active: true,
                locked: false,
            },
            QuickSelectItem {
                value: "max".to_owned(),
                label: "max".to_owned(),
                description: "Max".to_owned(),
                is_active: false,
                locked: false,
            },
        ],
    );
    let area = Rect::new(0, 0, 54, 5);
    let mut buf = Buffer::empty(area);
    qs.render(area, &mut buf, &theme);

    let row_str = |y: u16| -> String {
        (0..54)
            .map(|x| buf.cell((x, y)).unwrap().symbol())
            .collect()
    };
    assert!(row_str(1).contains("●○○○○ low"), "{}", row_str(1));
    assert!(row_str(2).contains("✓ ●●●○○ high"), "{}", row_str(2));
    assert!(row_str(3).contains("●●●●● max"), "{}", row_str(3));
    // Unselected rows use per-level distinct dot colors (2 pad + 2 sel_mark + 2 active_mark = col 6)
    assert_eq!(buf.cell((6, 1)).unwrap().style().fg, theme.effort_low.fg);
    assert_eq!(buf.cell((6, 3)).unwrap().style().fg, theme.effort_max.fg);
}

#[test]
fn approval_lock_and_read_only_do_not_expose_click_targets() {
    let theme = ThemePalette::resolve_auto(false, true);
    let mut app = ApprovalOverlayState::default();
    let input = serde_json::json!({"command":"cargo fetch","allow_network":true});
    app.push(PendingApproval {
        turn_id: TurnId::new(),
        call_id: ToolCallId::new("net").unwrap(),
        tool_name: "shell_exec".to_owned(),
        capability: CapabilityKind::ProcessExec,
        options: medal_core::compute_approval_options("shell_exec", &input, false),
        input,
        reason: "Download missing dependencies".to_owned(),
    });
    let area = Rect::new(4, 5, 80, 11);
    let mut buf = Buffer::empty(area);
    app.render_with_lock(area, &mut buf, &theme, true, true);
    let text: String = buf
        .content
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(text.contains("Network requested") && text.contains("Unlocking"));
    let y = area.bottom() - 5;
    for row in y..y + 3 {
        assert_eq!(app.hit_test_option(9, row), None);
    }
    assert_eq!(app.hit_test_option(9, y + 3), Some(3));
    app.render(area, &mut Buffer::empty(area), &theme, true);
    assert_eq!(app.hit_test_option(9, y), Some(0));
    assert_eq!(app.hit_test_option(9, y + 1), None);
    assert_eq!(app.hit_test_option(9, y + 2), None);
    app.render(Rect::ZERO, &mut Buffer::empty(Rect::ZERO), &theme, true);
    assert_eq!(app.hit_test_option(9, y), None);
}

#[test]
fn approval_reason_cursor_tracks_cjk_and_scrolling_at_nonzero_origin() {
    let theme = ThemePalette::adaptive(false);
    let mut app = ApprovalOverlayState::default();
    app.push(PendingApproval {
        turn_id: TurnId::new(),
        call_id: ToolCallId::new("external").unwrap(),
        tool_name: "mcp__docs".to_owned(),
        capability: CapabilityKind::McpExternal,
        options: medal_protocol::ApprovalOptions::default(),
        input: serde_json::json!({}),
        reason: "check".to_owned(),
    });
    app.editing_reason = true;
    app.reason_input = "先检查这个文件是否包含敏感信息".to_owned();
    let area = Rect::new(3, 4, 32, 9);
    let mut buf = Buffer::empty(area);
    app.reason_cursor = "先".len();
    let (x, y) = app.render(area, &mut buf, &theme, false).unwrap();
    assert_eq!(buf[(x, y)].symbol(), "检");
    assert!(
        buf.content
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>()
            .contains("mcp__docs")
    );
    app.reason_cursor = app.reason_input.len();
    for width in [12, 24, 32, 60] {
        let area = Rect::new(3, 4, width, 7);
        let mut buf = Buffer::empty(area);
        let (x, y) = app.render(area, &mut buf, &theme, false).unwrap();
        assert!(x < area.right() && y < area.bottom());
        assert_eq!(buf[(x - 2, y)].symbol(), "息");
        assert_eq!(app.hit_test_option(x, y), None);
    }
}
