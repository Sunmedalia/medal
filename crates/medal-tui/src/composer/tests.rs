use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use medal_protocol::PolicyMode;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use crate::theme::ThemePalette;

use super::{ComposerRenderCtx, ComposerState, SingleLineInput};

#[test]
fn handles_paste_collapse_expansion_and_pill_backspace() {
    let mut comp = ComposerState::new();
    let big = (1..=8)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    comp.handle_paste(&big);
    assert!(comp.text().contains("[Pasted #1 · 8 lines]"));

    comp.insert_char(' ');
    comp.insert_char('!');
    let submitted = comp.take_submission();
    assert!(submitted.contains("line 1\nline 2"));
    assert!(submitted.ends_with(" !"));
    assert!(comp.is_empty());

    comp.handle_paste(&big);
    comp.backspace();
    assert!(comp.is_empty());
}

#[test]
fn protects_paste_capsule_atomically_and_preserves_leading_indentation() {
    let mut comp = ComposerState::new();
    comp.insert_char('a');
    comp.insert_char(' ');
    let big = "    def foo():\n        return 1\n    # 3\n    # 4\n    # 5\n    # 6";
    comp.handle_paste(big);
    comp.insert_char(' ');
    comp.insert_char('b');

    let pill_start = 2;
    let pill_end = comp.text().len() - 2;
    assert_eq!(comp.cursor(), comp.text().len());

    // Move left across 'b', ' ', then one Left jumps atomically from pill_end to pill_start
    comp.move_left();
    comp.move_left();
    assert_eq!(comp.cursor(), pill_end);
    comp.move_left();
    assert_eq!(comp.cursor(), pill_start);

    // One Right jumps atomically from pill_start to pill_end
    comp.move_right();
    assert_eq!(comp.cursor(), pill_end);

    // Move to pill_start and press Delete -> removes whole capsule cleanly
    comp.move_left();
    assert_eq!(comp.cursor(), pill_start);
    comp.delete();
    assert_eq!(comp.text(), "a  b");

    // Pasted indented code preserves leading spaces on take_submission()
    comp.clear();
    comp.handle_paste(big);
    let submitted = comp.take_submission();
    assert_eq!(submitted, big);
    assert!(submitted.starts_with("    def foo():"));

    // Leading blank lines are trimmed without stripping code indentation
    comp.set_text("\n  \n    let x = 1;\n        let y = 2;\n  \n");
    assert_eq!(comp.take_submission(), "    let x = 1;\n        let y = 2;");

    // Pure whitespace still submits empty
    comp.set_text("   \n\t  ");
    assert_eq!(comp.take_submission(), "");
}

#[test]
fn supports_grapheme_clusters_and_ctrl_word_navigation() {
    let mut comp = ComposerState::new();
    // Family ZWJ emoji + combining accent + ASCII words
    comp.set_text("hi 👨‍👩‍👧‍👦 cafe\u{0301} end");

    // Ctrl+Left jumps word by word cleanly
    assert!(comp.handle_edit_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL), 40));
    assert_eq!(&comp.text()[comp.cursor()..], "end");
    assert!(comp.handle_edit_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL), 40));
    assert_eq!(&comp.text()[comp.cursor()..], "cafe\u{0301} end");
    assert!(comp.handle_edit_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL), 40));
    assert_eq!(&comp.text()[comp.cursor()..], "👨‍👩‍👧‍👦 cafe\u{0301} end");

    // Ctrl+Right jumps forward across ZWJ emoji atomically
    assert!(comp.handle_edit_key(KeyEvent::new(KeyCode::Right, KeyModifiers::CONTROL), 40));
    assert_eq!(&comp.text()[comp.cursor()..], " cafe\u{0301} end");

    // Backspace deletes the entire ZWJ emoji cluster in a single keystroke
    comp.backspace();
    assert_eq!(comp.text(), "hi  cafe\u{0301} end");

    // Move right to after 'e\u{0301}' and backspace deletes combining cluster atomically
    comp.move_end();
    comp.move_word_left();
    comp.move_left(); // before space -> end of cafe\u{0301}
    comp.backspace();
    assert_eq!(comp.text(), "hi  caf end");
}

#[test]
fn single_line_input_supports_mid_string_editing_and_graphemes() {
    let mut inp = SingleLineInput::with_text("alpha beta");
    assert!(inp.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL)));
    assert_eq!(inp.cursor(), 6);
    assert!(inp.handle_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE)));
    assert_eq!(inp.text(), "alpha Xbeta");
    assert!(inp.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)));
    assert_eq!(inp.text(), "alpha Xeta");
    assert!(inp.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE)));
    assert_eq!(inp.cursor(), 0);
    assert!(inp.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE)));
    assert_eq!(inp.cursor(), inp.text().len());

    // Grapheme-safe backspace on ZWJ emoji
    inp.set_text("a👨‍👩‍👧‍👦b");
    assert!(inp.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)));
    assert!(inp.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)));
    assert_eq!(inp.text(), "ab");
}

#[test]
fn moves_vertically_across_cjk_wrapped_lines_and_browses_history() {
    let mut comp = ComposerState::new();
    comp.push_history("first command");
    comp.push_history("second command");
    comp.set_text("draft");

    comp.history_prev();
    assert_eq!(comp.text(), "second command");
    comp.history_prev();
    assert_eq!(comp.text(), "first command");
    comp.history_next();
    comp.history_next();
    assert_eq!(comp.text(), "draft");

    comp.set_text("你好世界abcdef");
    assert!(comp.move_up(6));
    assert!(comp.cursor() < comp.text().len());
    assert!(comp.move_down(6));
}

#[test]
fn renders_composer_with_ime_cursor_and_shell_styling() {
    let theme = ThemePalette::resolve_auto(false, false);
    let mut comp = ComposerState::new();
    comp.set_text("!git status");
    let area = Rect::new(0, 0, 50, 3);
    let mut buf = Buffer::empty(area);
    let cursor = comp.render(
        area,
        &mut buf,
        &theme,
        ComposerRenderCtx {
            busy: false,
            provider_ready: true,
            policy_mode: PolicyMode::Standard,
            inline_hint: None,
            copy_notice: None,
            scroll_below: None,
        },
    );
    // Borderless sides: 2-col prompt ("! ") + 11 chars ("!git status") => x = 13
    assert_eq!(cursor, Some((13, 1)));
    assert_eq!(buf.cell((0, 0)).unwrap().symbol(), "─");
    assert_eq!(buf.cell((49, 0)).unwrap().symbol(), "─");
    assert_eq!(buf.cell((0, 1)).unwrap().symbol(), "›");
    assert_eq!(buf[(2, 1)].symbol(), "!");
    assert_eq!(buf.cell((49, 1)).unwrap().symbol(), " ");
    assert_eq!(buf.cell((0, 2)).unwrap().symbol(), "─");
    assert_eq!(buf.cell((49, 2)).unwrap().symbol(), "─");
    assert_eq!(buf.cell((0, 0)).unwrap().style().fg, theme.rule.fg);
    assert_eq!(buf.cell((0, 2)).unwrap().style().fg, theme.rule.fg);
    let top_row: String = (0..50)
        .map(|x| buf.cell((x, 0)).unwrap().symbol())
        .collect();
    assert_eq!(top_row, "─".repeat(50));
}

#[test]
fn renders_subtle_hairline_for_multiline_plan_scroll_and_reverse_search() {
    for color in [true, false] {
        let theme = ThemePalette::from_preset(crate::theme::ThemePreset::Dark, color);
        let mut comp = ComposerState::new();
        comp.set_text("line1\nline2");
        let h = comp.desired_height(36, 6);
        assert_eq!(h, 4);
        let area = Rect::new(0, 0, 36, h);
        let mut buf = Buffer::empty(area);
        let cursor = comp.render(
            area,
            &mut buf,
            &theme,
            ComposerRenderCtx {
                busy: false,
                provider_ready: true,
                policy_mode: PolicyMode::Plan,
                inline_hint: None,
                copy_notice: None,
                scroll_below: Some(12),
            },
        );
        assert!(cursor.is_some());
        assert_eq!(buf.cell((0, 0)).unwrap().symbol(), "─");
        assert_eq!(buf.cell((35, 0)).unwrap().symbol(), "─");
        assert_eq!(buf.cell((0, h - 1)).unwrap().symbol(), "─");
        assert_eq!(buf.cell((35, h - 1)).unwrap().symbol(), "─");
        for y in 1..h - 1 {
            assert_ne!(buf.cell((0, y)).unwrap().symbol(), "│");
            assert_ne!(buf.cell((35, y)).unwrap().symbol(), "│");
        }
        let top_row: String = (0..36)
            .map(|x| buf.cell((x, 0)).unwrap().symbol())
            .collect();
        assert!(!top_row.contains("Plan mode"), "{top_row}");
        assert!(top_row.contains("↓ 12 lines"), "{top_row}");

        comp.set_history(vec!["git status".to_owned()]);
        comp.start_reverse_search();
        let sh = comp.desired_height(36, 6);
        let s_area = Rect::new(0, 0, 36, sh);
        let mut s_buf = Buffer::empty(s_area);
        let s_cursor = comp.render(
            s_area,
            &mut s_buf,
            &theme,
            ComposerRenderCtx {
                busy: false,
                provider_ready: true,
                policy_mode: PolicyMode::Standard,
                inline_hint: None,
                copy_notice: None,
                scroll_below: None,
            },
        );
        assert!(s_cursor.is_some());
        assert_eq!(s_buf.cell((0, sh - 1)).unwrap().symbol(), "─");
        assert_eq!(s_buf.cell((35, sh - 1)).unwrap().symbol(), "─");
        let search_row: String = (0..36)
            .map(|x| s_buf.cell((x, sh - 2)).unwrap().symbol())
            .collect();
        assert!(search_row.contains("reverse-i-search"), "{search_row}");
    }
}

#[test]
fn preserves_clean_hairline_with_tabs_and_pasted_backslashes() {
    let theme = ThemePalette::adaptive(false);
    let mut comp = ComposerState::new();
    comp.set_text("a\tbcdefghijklmnop");
    let h = comp.desired_height(20, 6);
    let area = Rect::new(0, 0, 20, h);
    let mut buf = Buffer::empty(area);
    let cursor = comp.render(
        area,
        &mut buf,
        &theme,
        ComposerRenderCtx {
            busy: false,
            provider_ready: true,
            policy_mode: PolicyMode::Standard,
            inline_hint: None,
            copy_notice: None,
            scroll_below: None,
        },
    );
    assert!(cursor.is_some());
    assert_eq!(buf.cell((0, 0)).unwrap().symbol(), "─");
    assert_eq!(buf.cell((19, 0)).unwrap().symbol(), "─");
    assert_eq!(buf.cell((0, h - 1)).unwrap().symbol(), "─");
    assert_eq!(buf.cell((19, h - 1)).unwrap().symbol(), "─");
    for y in 1..h.saturating_sub(1) {
        assert_ne!(buf.cell((19, y)).unwrap().symbol(), "│");
    }

    // 粘贴代码中的行尾反斜杠必须原样保留
    let script = "RUN apt-get update \\\n  && apt-get install -y curl\nline3\nline4\nline5\nline6";
    comp.clear();
    comp.handle_paste(script);
    assert_eq!(comp.take_submission(), script);

    // 第一个粘贴包含第二个胶囊占位文本时不应发生二次碰撞
    let fake_placeholder = "line1\nline2\nline3\nline4\nline5\n[Pasted #2 · 6 lines]\nline7";
    let real_second = "second_a\nsecond_b\nsecond_c\nsecond_d\nsecond_e\nsecond_f";
    comp.handle_paste(fake_placeholder);
    comp.insert_char('\n');
    comp.handle_paste(real_second);
    let combined = comp.take_submission();
    assert_eq!(combined, format!("{fake_placeholder}\n{real_second}"));
}

#[test]
fn reverse_search_cancels_on_ctrl_c_and_preserves_draft() {
    let mut comp = ComposerState::new();
    comp.set_history(vec!["previous command".to_owned()]);
    comp.set_text("keep this draft");
    comp.start_reverse_search();
    assert!(comp.is_reverse_searching());

    assert!(comp.handle_reverse_search_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::NONE,)));
    assert!(
        comp.handle_reverse_search_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL,))
    );
    assert!(!comp.is_reverse_searching());
    assert_eq!(comp.text(), "keep this draft");
}

#[test]
fn expanded_text_is_nondestructive_and_history_roundtrip_preserves_paste_capsules() {
    let mut comp = ComposerState::new();
    comp.set_history(vec!["earlier prompt".to_owned()]);
    let big = (1..=8)
        .map(|i| format!("payload line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    comp.insert_char('>');
    comp.insert_char(' ');
    comp.handle_paste(&big);

    let expanded = comp.expanded_text();
    assert_eq!(expanded, format!("> {big}"));
    assert!(comp.text().contains("[Pasted #1 · 8 lines]"));

    // Browse up to history and back down to draft -> paste capsule metadata survives
    comp.history_prev();
    assert_eq!(comp.text(), "earlier prompt");
    comp.history_next();
    assert!(comp.text().contains("[Pasted #1 · 8 lines]"));
    assert_eq!(comp.expanded_text(), format!("> {big}"));
    assert_eq!(comp.take_submission(), format!("> {big}"));
}

#[test]
fn narrow_terminal_inner_width_is_consistent_across_height_and_render() {
    let theme = ThemePalette::adaptive(false);
    let mut comp = ComposerState::new();
    comp.set_text("abcdefghij");
    for width in 7..=13 {
        let h = comp.desired_height(width, 20);
        let area = Rect::new(0, 0, width, h);
        let mut buf = Buffer::empty(area);
        let cursor = comp.render(
            area,
            &mut buf,
            &theme,
            ComposerRenderCtx {
                busy: false,
                provider_ready: true,
                policy_mode: PolicyMode::Standard,
                inline_hint: None,
                copy_notice: None,
                scroll_below: None,
            },
        );
        assert!(cursor.is_some());
        let expected_rows = 10usize.div_ceil(usize::from(ComposerState::inner_width_for(width)));
        assert_eq!(usize::from(h), expected_rows + 2);
    }
}

#[test]
fn borderless_compact_fallback_and_narrow_copy_notice_work() {
    let theme = ThemePalette::adaptive(true);
    let mut comp = ComposerState::new();
    comp.set_text("hello\nworld");
    assert_eq!(comp.desired_height(30, 1), 1);
    assert_eq!(comp.desired_height(30, 2), 2);
    comp.set_text("hello");
    assert_eq!(comp.desired_height(30, 2), 1);

    let area1 = Rect::new(0, 0, 16, 1);
    let mut buf1 = Buffer::empty(area1);
    let cur1 = comp.render(
        area1,
        &mut buf1,
        &theme,
        ComposerRenderCtx {
            busy: false,
            provider_ready: true,
            policy_mode: PolicyMode::Standard,
            inline_hint: None,
            copy_notice: None,
            scroll_below: None,
        },
    );
    assert_eq!(cur1, Some((7, 0)));
    assert_eq!(buf1.cell((0, 0)).unwrap().symbol(), "›");

    let area2 = Rect::new(0, 0, 14, 3);
    let mut buf2 = Buffer::empty(area2);
    let _ = comp.render(
        area2,
        &mut buf2,
        &theme,
        ComposerRenderCtx {
            busy: false,
            provider_ready: true,
            policy_mode: PolicyMode::Standard,
            inline_hint: None,
            copy_notice: Some("Copied 123456 chars"),
            scroll_below: None,
        },
    );
    let top_row: String = (0..14)
        .map(|x| buf2.cell((x, 0)).unwrap().symbol())
        .collect();
    assert!(top_row.contains("Copied"), "{top_row:?}");

    // Oversized reverse-i-search query clamps hardware cursor strictly inside area width
    comp.set_history(vec!["echo very long command".to_owned()]);
    comp.start_reverse_search();
    for ch in "very_long_search_query_exceeding_width".chars() {
        comp.handle_reverse_search_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let area3 = Rect::new(0, 0, 20, 4);
    let mut buf3 = Buffer::empty(area3);
    let cur3 = comp.render(
        area3,
        &mut buf3,
        &theme,
        ComposerRenderCtx {
            busy: false,
            provider_ready: true,
            policy_mode: PolicyMode::Standard,
            inline_hint: None,
            copy_notice: None,
            scroll_below: None,
        },
    );
    let (cx, cy) = cur3.expect("reverse search cursor");
    assert!(
        cx < area3.x + area3.width,
        "cursor x={cx} overflowed {area3:?}"
    );
    assert!(
        cy < area3.y + area3.height,
        "cursor y={cy} overflowed {area3:?}"
    );
}

#[test]
fn automatic_truecolor_composer_keeps_a_single_surface_across_modes() {
    for light in [false, true] {
        let theme = ThemePalette::resolve_auto(light, true);
        let area = Rect::new(0, 0, 52, 3);
        for mode in [
            PolicyMode::Standard,
            PolicyMode::Plan,
            PolicyMode::AutoEdit,
            PolicyMode::BypassApprovals,
            PolicyMode::DangerouslyBypassAll,
        ] {
            let mut buf = Buffer::empty(area);
            let mut comp = ComposerState::new();
            comp.set_text("你好");
            let cursor = comp.render(
                area,
                &mut buf,
                &theme,
                ComposerRenderCtx {
                    busy: false,
                    provider_ready: true,
                    policy_mode: mode,
                    inline_hint: None,
                    copy_notice: None,
                    scroll_below: None,
                },
            );
            assert_eq!(cursor, Some((6, 1)));
            let bg = theme.composer_surface().unwrap().bg.unwrap();
            assert!(
                buf.content
                    .iter()
                    .filter(|c| c.symbol() != " ")
                    .all(|c| c.bg == bg)
            );
            assert_eq!(buf[(51, 2)].bg, bg);
            assert!((0..area.width).all(|x| buf[(x, 0)].symbol() == " "));
            let prompt = match mode {
                PolicyMode::DangerouslyBypassAll => theme.error,
                PolicyMode::BypassApprovals => theme.warn,
                _ => theme.user_bar,
            };
            assert_eq!(buf[(0, 1)].fg, prompt.fg.unwrap());
        }
    }
}
