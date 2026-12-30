use super::fuzzy::highlight_matched_str;
use super::overlay_picker::picker_height;
use super::*;
use crate::theme::ThemePalette;
use crate::wrap::display_width;
use medal_protocol::{CapabilityKind, ToolCallId, TurnId};
use medal_provider::WireProtocol;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use crate::transcript::{TranscriptEntry, TranscriptLog};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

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
        files: vec!["src/main.rs".to_owned(), "Cargo.toml".to_owned()],
        ready: true,
    };

    let mut pop = AutocompletePopup::default();
    pop.recompute("/mo", 3, &cmds, &models, &[], &[], &files);
    assert!(pop.visible);
    assert!(pop.items.iter().any(|it| it.replacement == "/model"));

    pop.recompute("/model son", 10, &cmds, &models, &[], &[], &files);
    assert!(pop.visible);
    assert_eq!(pop.items[0].replacement, "claude-sonnet-5-6");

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
    // 选中行（row 2）不应因为复合 key 的前缀偏移把 highlight 错标，且紧接着就是快捷键提示（row 3）
    assert_eq!(buf.cell((2, 3)).unwrap().symbol(), "h");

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
    assert_eq!(un_scrolled.cell((2, 1)).unwrap().style().fg, theme.info.fg);

    let mut buf = Buffer::empty(area);
    render_help_overlay(4, &cmds, area, &mut buf, &theme);
    assert_ne!(buf.cell((2, 1)).unwrap().style().fg, theme.info.fg);
    assert_eq!(
        buf.cell((2, 1)).unwrap().style().fg,
        Some(ratatui::style::Color::Reset)
    );
}

#[test]
fn transcript_viewer_wraps_long_lines_and_handles_narrowing_search_reverse_without_panic() {
    let theme = ThemePalette::adaptive(false);
    let mut log = TranscriptLog::new();
    log.push(TranscriptEntry::LocalShell {
        command: format!("echo {}", "alpha_long_token_".repeat(5)),
        exit_code: Some(0),
        notice: Some("beta_unique_hit".to_owned()),
    });
    log.push(TranscriptEntry::Notice {
        text: "alpha one\nalpha two\nalpha three\nalpha four\nalpha five\nalpha six".to_owned(),
        is_error: false,
    });

    let mut viewer = TranscriptViewerState::default();
    viewer.open(log.entries());

    let area = Rect::new(0, 0, 40, 10);
    let mut buf = Buffer::empty(area);
    viewer.render(area, &mut buf, &log, &theme);

    // 先搜多命中词 "alpha" 并按 'n' 把 current_match 推进到 > 1
    viewer.handle_key(
        KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
        &log,
        10,
    );
    for c in "alpha".chars() {
        viewer.handle_key(
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            &log,
            10,
        );
    }
    viewer.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &log, 10);
    viewer.render(area, &mut buf, &log, &theme);
    for _ in 0..4 {
        viewer.handle_key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE),
            &log,
            10,
        );
    }
    assert!(viewer.current_match > 1);

    // 改搜仅 1 次命中的 "beta_unique_hit"，未重新 render 前直接按 'N' 也不得越界 panic
    viewer.handle_key(
        KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
        &log,
        10,
    );
    for c in "beta_unique_hit".chars() {
        viewer.handle_key(
            KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
            &log,
            10,
        );
    }
    viewer.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), &log, 10);
    viewer.render(area, &mut buf, &log, &theme);
    assert_eq!(viewer.search_matches.len(), 1);
    viewer.handle_key(
        KeyEvent::new(KeyCode::Char('N'), KeyModifiers::NONE),
        &log,
        10,
    );
    assert_eq!(viewer.current_match, 0);

    // 长 LocalShell 命令折行后应完整出现在正文列中（排除右侧 1 列滚动条）而非被丢弃
    viewer.scroll = 0;
    viewer.search_query.clear();
    let mut b = Buffer::empty(area);
    viewer.render(area, &mut b, &log, &theme);
    let mut unwrapped = String::new();
    for y in 1..9 {
        let row: String = (2..39).map(|x| b.cell((x, y)).unwrap().symbol()).collect();
        unwrapped.push_str(row.trim_end());
    }
    assert!(unwrapped.contains("beta_unique_hit"));
    assert_eq!(unwrapped.matches("alpha_long_token_").count(), 5);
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
    assert_eq!(buf.cell((39, 0)).unwrap().symbol(), " ");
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
    // 50 列窄屏渲染现代左侧竖条审批卡片，完整展示标题、命令与操作栏且不溢出
    let mut app = ApprovalOverlayState::default();
    app.push(PendingApproval {
        turn_id: TurnId::new(),
        call_id: ToolCallId::new("c_narrow").unwrap(),
        tool_name: "shell_exec".to_owned(),
        input: serde_json::json!({"command": "echo ok"}),
        capability: CapabilityKind::ProcessExec,
        reason: "allow shell".to_owned(),
    });
    let app_area = Rect::new(0, 0, 50, 9);
    let mut app_buf = Buffer::empty(app_area);
    app.render(app_area, &mut app_buf, &theme, false);
    for y in 0..8 {
        assert_eq!(app_buf.cell((0, y)).unwrap().symbol(), "▎");
    }
    let app_text: String = app_buf
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(app_text.contains("Approval Required"), "{app_text}");
    assert!(app_text.contains("$ echo ok"), "{app_text}");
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
    assert!(tall_text.contains("Auto-Edit mode"), "{tall_text}");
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
