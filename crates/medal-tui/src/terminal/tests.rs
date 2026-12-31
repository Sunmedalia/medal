use ratatui::layout::Rect;
use ratatui::text::Span;
use ratatui::widgets::{Paragraph, Widget};

use super::*;

#[test]
fn scrollback_and_cells_filter_untrusted_controls() {
    let raw = "汉字\x1b[2J\r\x07\u{009b}\u{202e}ok";
    let mut output = Vec::new();
    write_styled_line(&mut output, &Line::raw(raw)).unwrap();
    assert_eq!(output, "汉字[2Jok".as_bytes());
    let mut surface = CrosstermSurface::new(Vec::new());
    let mut cell = Cell::default();
    cell.set_symbol(raw);
    surface.draw_cells(std::iter::once((0, 0, &cell))).unwrap();
    let mut expected = CrosstermSurface::new(Vec::new());
    cell.set_symbol("汉字[2Jok");
    expected.draw_cells(std::iter::once((0, 0, &cell))).unwrap();
    assert_eq!(surface.out, expected.out);

    // 纯控制字符单元格必须补写空格，防止后续连续单元格光标左偏错位
    let mut ctrl_surface = CrosstermSurface::new(Vec::new());
    let mut ctrl_cell = Cell::default();
    ctrl_cell.set_symbol("\x1b\x07\r");
    let mut next_cell = Cell::default();
    next_cell.set_symbol("X");
    ctrl_surface
        .draw_cells([(0, 0, &ctrl_cell), (1, 0, &next_cell)].into_iter())
        .unwrap();

    let mut space_surface = CrosstermSurface::new(Vec::new());
    let mut space_cell = Cell::default();
    space_cell.set_symbol(" ");
    space_surface
        .draw_cells([(0, 0, &space_cell), (1, 0, &next_cell)].into_iter())
        .unwrap();
    assert_eq!(ctrl_surface.out, space_surface.out);
}

#[test]
fn inline_scrollback_fills_the_user_background_before_text_and_resets_it() {
    let theme = crate::theme::ThemePalette::resolve_auto(false, true);
    let line = Line::raw("用户消息").style(theme.composer_surface().unwrap());
    let mut rows = crate::wrap::wrap_line(&line, 6, None, None);
    assert_eq!(rows.len(), 2);
    rows.push(Line::raw("reply"));
    let mut surface = CrosstermSurface::new(Vec::new());
    surface.emit_scrollback_lines(0, &rows).unwrap();
    let mut fill = Vec::new();
    queue!(
        fill,
        SetBackgroundColor(map_color(line.style.bg.unwrap())),
        Clear(ClearType::CurrentLine)
    )
    .unwrap();
    let output = String::from_utf8(surface.out).unwrap();
    let fill = String::from_utf8(fill).unwrap();
    assert_eq!(output.matches(&fill).count(), 2);
    assert!(
        output.ends_with(&format!("息{ResetColor}\r\nreply{ResetColor}\r\n")),
        "{output:?}"
    );
}

#[test]
fn inline_terminal_grows_shrinks_and_pushes_scrollback_cleanly() {
    let surface = TestSurface::new(40, 10);
    let mut term = InlineTerminal::new(surface).unwrap();

    // 1. 初始高度为 3 的视口，位于 y = 0
    term.sync_inline_frame(&[], 3, |area, buf| {
        Paragraph::new("line A\nline B\nstatus").render(area, buf);
        Some((2, 0))
    })
    .unwrap();
    assert_eq!(term.viewport_area(), Rect::new(0, 0, 40, 3));
    assert_eq!(term.surface().row_text(0), "line A");
    assert_eq!(term.surface().row_text(2), "status");
    assert_eq!(term.surface().cursor_pos, Position::new(2, 0));

    // 2. 注入 2 行历史到原生 scrollback，视口向下推移至 y = 2
    term.sync_inline_frame(
        &[Line::from("history 1"), Line::from("history 2")],
        3,
        |area, buf| {
            Paragraph::new("prompt\nmid\nfooter").render(area, buf);
            Some((1, 0))
        },
    )
    .unwrap();
    assert_eq!(
        term.surface().scrollback,
        vec!["history 1".to_owned(), "history 2".to_owned()]
    );
    assert_eq!(term.viewport_area(), Rect::new(0, 2, 40, 3));
    assert_eq!(term.surface().row_text(2), "prompt");

    // 3. 视口扩展到 9 行（2 + 9 = 11 > 10），应向上滚动 1 行并完整绘制
    term.sync_inline_frame(&[], 9, |area, buf| {
        let mut rows = Vec::new();
        for idx in 0..9 {
            rows.push(Line::from(Span::raw(format!("row {idx}"))));
        }
        Paragraph::new(rows).render(area, buf);
        None
    })
    .unwrap();
    assert_eq!(term.viewport_area(), Rect::new(0, 1, 40, 9));
    assert_eq!(term.surface().row_text(1), "row 0");
    assert_eq!(term.surface().row_text(9), "row 8");

    // 4. 收缩到 2 行时，原残留行应被彻底清空
    term.sync_inline_frame(&[], 2, |area, buf| {
        Paragraph::new("short 0\nshort 1").render(area, buf);
        None
    })
    .unwrap();
    assert_eq!(term.viewport_area(), Rect::new(0, 1, 40, 2));
    assert_eq!(term.surface().row_text(1), "short 0");
    assert_eq!(term.surface().row_text(2), "short 1");
    for cleared in 3..10 {
        assert_eq!(term.surface().row_text(cleared), "");
    }
}

#[tokio::test]
async fn mouse_capture_resets_on_leave_and_restores_across_suspend() {
    let mut term = InlineTerminal::new(TestSurface::new(40, 10)).unwrap();
    assert!(!term.surface().in_alt_screen);
    assert!(!term.surface().mouse_capture);

    term.enter_alt_screen().unwrap();
    term.set_mouse_capture(true).unwrap();
    assert!(term.surface().in_alt_screen);
    assert!(term.surface().mouse_capture);

    let ran = term
        .suspend_for_external(|| async { "shell_done" })
        .await
        .unwrap();
    assert_eq!(ran, "shell_done");
    assert!(term.surface().in_alt_screen);
    assert!(term.surface().mouse_capture);

    term.leave_alt_screen().unwrap();
    assert!(!term.surface().in_alt_screen);
    assert!(!term.surface().mouse_capture);
}

#[test]
fn refresh_size_and_sync_inline_frame_clamp_viewport_without_querying_stdin_cursor() {
    let mut surface = TestSurface::new(80, 24);
    surface.cursor_pos = Position::new(0, 20);
    let mut term = InlineTerminal::new(surface).unwrap();
    assert_eq!(term.viewport_area().y, 20);
    assert_eq!(term.surface().cursor_position_calls, 1);

    term.surface.resize(80, 10);
    let new_sz = term.refresh_size().unwrap();
    assert_eq!(new_sz, Size::new(80, 10));
    assert!(term.viewport_area().y < 10);
    assert_eq!(
        term.surface().cursor_position_calls,
        1,
        "refresh_size must not call cursor_position() while EventStream is active"
    );

    term.sync_inline_frame(&[], 4, |area, buf| {
        Paragraph::new("ok").render(area, buf);
        Some((2, 2))
    })
    .unwrap();
    assert!(term.viewport_area().y + term.viewport_area().height <= 10);
    assert_eq!(term.last_cursor_offset_y, 2);
    assert_eq!(term.surface().cursor_position_calls, 1);

    // 光标在流式输出期间隐藏时仍保持 last_cursor_offset_y 合理且不读 stdin
    term.sync_inline_frame(&[], 4, |area, buf| {
        Paragraph::new("streaming").render(area, buf);
        None
    })
    .unwrap();
    assert_eq!(term.last_cursor_offset_y, 2);

    // 视口在 sync_inline_frame 内部遇到尺寸变更时同样不得调用 cursor_position()
    term.surface.resize(120, 6);
    term.sync_inline_frame(&[], 3, |area, buf| {
        Paragraph::new("resized").render(area, buf);
        None
    })
    .unwrap();
    assert!(term.viewport_area().y + term.viewport_area().height <= 6);
    assert_eq!(
        term.surface().cursor_position_calls,
        1,
        "sync_inline_frame must never call cursor_position() inside begin_sync()"
    );
}

#[test]
fn negotiates_keyboard_enhancement_flags_safely_across_terminals() {
    assert_eq!(
        recommended_keyboard_enhancement_flags(true, Some("kitty"), false),
        Some(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
        )
    );
    assert_eq!(
        recommended_keyboard_enhancement_flags(true, Some("iTerm.app"), true),
        Some(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    assert_eq!(
        recommended_keyboard_enhancement_flags(false, Some("WarpTerminal"), false),
        Some(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
    assert_eq!(
        recommended_keyboard_enhancement_flags(false, Some("Apple_Terminal"), false),
        None
    );
    assert_eq!(
        recommended_keyboard_enhancement_flags(false, Some("iTerm.app"), true),
        None
    );
}

#[test]
fn base64_and_clipboard_surface_encode_cleanly() {
    assert_eq!(encode_base64(b""), "");
    assert_eq!(encode_base64(b"f"), "Zg==");
    assert_eq!(encode_base64(b"fo"), "Zm8=");
    assert_eq!(encode_base64(b"foo"), "Zm9v");
    assert_eq!(encode_base64("你好".as_bytes()), "5L2g5aW9");

    let mut ct = CrosstermSurface::new(Vec::new());
    ct.copy_to_clipboard("hello").unwrap();
    let seq = String::from_utf8(ct.out).unwrap();
    assert!(seq.contains("]52;c;aGVsbG8="), "{seq:?}");

    let mut ts = TestSurface::new(40, 10);
    ts.copy_to_clipboard("copied line").unwrap();
    assert_eq!(ts.clipboard_writes, vec!["copied line".to_owned()]);
}

#[test]
fn osc52_enforces_byte_cap_tmux_and_gnu_screen_chunking() {
    let huge = "a".repeat(100_000);
    let seq = format_osc52_sequence(&huge, false, false);
    let b64 = seq
        .strip_prefix("\x1b]52;c;")
        .and_then(|s| s.strip_suffix('\x07'))
        .unwrap();
    assert!(b64.len() < 100_000, "b64 len={}", b64.len());

    let tmux = format_osc52_sequence("hi", true, false);
    assert!(tmux.starts_with("\x1bPtmux;\x1b\x1b]52;c;aGk=\x07\x1b\\"));

    let medium = "x".repeat(2_000);
    let screen = format_osc52_sequence(&medium, false, true);
    let chunks: Vec<&str> = screen.split("\x1b\\").filter(|s| !s.is_empty()).collect();
    assert!(chunks.len() > 1);
    for chunk in chunks {
        assert!(chunk.starts_with("\x1bP"));
        assert!(chunk.len() <= 762);
    }
}
