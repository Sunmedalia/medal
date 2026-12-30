use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use serde_json::json;

use crate::state::TuiAction;
use crate::theme::ThemePalette;
use crate::transcript::{TranscriptEntry, TranscriptLog, format_tool_header};

use super::content::apply_search_highlight;
use super::{InspectorTab, ToolInspectorOverlayState};

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn render_to_text(
    insp: &ToolInspectorOverlayState,
    log: &TranscriptLog,
    w: u16,
    h: u16,
) -> (String, Buffer) {
    let theme = ThemePalette::adaptive(true);
    let area = Rect::new(0, 0, w, h);
    let mut buf = Buffer::empty(area);
    insp.render(log, area, &mut buf, &theme);
    let txt = (0..h)
        .map(|y| {
            (0..w)
                .filter_map(|x| buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    (txt, buf)
}

#[test]
#[allow(clippy::too_many_lines)]
fn inspector_tabs_untruncated_command_wrap_scroll_search_cycle_copy_and_spill() {
    let mut log = TranscriptLog::new();
    let huge_single_line = format!("echo {} TAIL_MARKER_2600", "x".repeat(2500));
    let idx0 = log.push(TranscriptEntry::ToolExecution {
        call_id: "c_cmd".to_owned(),
        tool_name: "shell_exec".to_owned(),
        header_summary: format_tool_header(
            "shell_exec",
            Some(&json!({"command": huge_single_line})),
        ),
        input: Some(
            json!({"command": huge_single_line, "cwd": "crates/medal-tui", "allow_network": true}),
        ),
        output_preview: "first line".to_owned(),
        full_output: Some("alpha line\nbeta target\ngamma line\ndelta target\nepsilon".to_owned()),
        spill_path: Some("/tmp/medal-spill/c_cmd.txt".to_owned()),
        original_output_bytes: Some(98_304),
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 340,
    });
    let idx1 = log.push(TranscriptEntry::ToolExecution {
        call_id: "c_edit".to_owned(),
        tool_name: "edit_file".to_owned(),
        header_summary: "Edit(src/lib.rs)".to_owned(),
        input: Some(
            json!({"path": "src/lib.rs", "old_text": "let a = 1;", "new_text": "let a = 2;"}),
        ),
        output_preview: "applied edit".to_owned(),
        full_output: Some(
            "--- src/lib.rs\n+++ src/lib.rs\n@@ -1,1 +1,1 @@\n-let a = 1;\n+let a = 2;\n"
                .to_owned(),
        ),
        spill_path: None,
        original_output_bytes: None,
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 15,
    });

    let mut insp = ToolInspectorOverlayState::new(idx0, &log);
    // Output is spilled (truncated), so starts on Output tab; switch to Command tab via '1'
    assert_eq!(insp.active_tab, InspectorTab::Output);
    let (keep, _) = insp.handle_key(key(KeyCode::Char('1')), &log);
    assert!(keep);
    assert_eq!(insp.active_tab, InspectorTab::Command);

    // Render wrapped >2500-byte single-line command and jump to bottom ('G'): TAIL_MARKER_2600 MUST appear (no 2048B truncation!)
    let _ = render_to_text(&insp, &log, 110, 16);
    insp.handle_key(key(KeyCode::Char('G')), &log);
    let (cmd_tail, _) = render_to_text(&insp, &log, 110, 16);
    assert!(cmd_tail.contains("TAIL_MARKER_2600"), "{cmd_tail}");
    assert!(cmd_tail.contains("net:on"), "{cmd_tail}");

    // Toggle wrap off ('w') and back on
    insp.handle_key(key(KeyCode::Char('w')), &log);
    assert!(!insp.wrap);
    let (unwrap_txt, _) = render_to_text(&insp, &log, 80, 16);
    assert!(unwrap_txt.contains("[w Wrap:off]"), "{unwrap_txt}");
    insp.handle_key(key(KeyCode::Char('w')), &log);
    assert!(insp.wrap);

    // 'y' copies EXACT raw command even when on Output tab
    insp.handle_key(key(KeyCode::Tab), &log);
    assert_eq!(insp.active_tab, InspectorTab::Output);
    let (_, y_acts) = insp.handle_key(key(KeyCode::Char('y')), &log);
    assert_eq!(y_acts, vec![TuiAction::CopyToClipboard(huge_single_line)]);

    // 'c' copies active Output tab
    let (_, c_acts) = insp.handle_key(key(KeyCode::Char('c')), &log);
    assert!(
        matches!(c_acts.as_slice(), [TuiAction::CopyToClipboard(s)] if s.contains("beta target"))
    );

    // '/' live search + Enter + n/N jumping
    insp.handle_key(key(KeyCode::Char('/')), &log);
    assert!(insp.searching);
    for ch in "target".chars() {
        insp.handle_key(key(KeyCode::Char(ch)), &log);
    }
    assert_eq!(insp.match_lines, vec![1, 3]);
    assert_eq!(insp.active_match, 0);
    insp.handle_key(key(KeyCode::Enter), &log);
    assert!(!insp.searching);
    insp.handle_key(key(KeyCode::Char('n')), &log);
    assert_eq!(insp.active_match, 1);
    assert_eq!(insp.scroll, 3);
    insp.handle_key(key(KeyCode::Char('N')), &log);
    assert_eq!(insp.active_match, 0);
    assert_eq!(insp.scroll, 1);

    // 'l' emits LoadSpillFile
    let (_, l_acts) = insp.handle_key(key(KeyCode::Char('l')), &log);
    assert_eq!(
        l_acts,
        vec![TuiAction::LoadSpillFile {
            entry_idx: idx0,
            spill_path: "/tmp/medal-spill/c_cmd.txt".to_owned(),
            transcript_generation: log.revision(),
        }]
    );
    assert!(insp.loading_spill);

    // Simulate spill loaded into log
    assert!(log.set_loaded_spill_output(idx0, "spilled_full_1\nspilled_target_2\n".to_owned()));
    insp.on_spill_loaded(idx0, Ok(()), &log);
    assert!(!insp.loading_spill);
    assert_eq!(insp.match_lines, vec![1]);

    // ']' cycles to next expandable entry (edit_file with word-level diff on Output tab)
    insp.handle_key(key(KeyCode::Char(']')), &log);
    assert_eq!(insp.entry_idx, idx1);
    let (diff_txt, _) = render_to_text(&insp, &log, 80, 16);
    assert!(diff_txt.contains("let a = 2;"), "{diff_txt}");
    assert!(diff_txt.contains("[2/2"), "{diff_txt}");

    // '[' cycles back to idx0
    insp.handle_key(key(KeyCode::Char('[')), &log);
    assert_eq!(insp.entry_idx, idx0);

    // Mouse clicks on tabs, wrap, copy, and close hit rects work
    let _ = render_to_text(&insp, &log, 90, 16);
    let rects = insp.last_hit_rects.get();
    let (changed, keep_open, _) = insp.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rects.tab_command.x + 1,
            row: rects.tab_command.y,
            modifiers: KeyModifiers::NONE,
        },
        &log,
    );
    assert!(changed && keep_open);
    assert_eq!(insp.active_tab, InspectorTab::Command);

    let (_, keep_after_close, _) = insp.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rects.btn_close.x + 1,
            row: rects.btn_close.y,
            modifiers: KeyModifiers::NONE,
        },
        &log,
    );
    assert!(!keep_after_close);
}

#[test]
fn wrapped_search_scrolls_to_visual_row_and_highlights_across_spans() {
    let mut log = TranscriptLog::new();
    let line0 = "a".repeat(90);
    let line1 = "b".repeat(90);
    let line2 = "fn foo_bar() { println!(\"needle_hit\"); }";
    let idx = log.push(TranscriptEntry::ToolExecution {
        call_id: "c_wrap_search".to_owned(),
        tool_name: "shell_exec".to_owned(),
        header_summary: "Bash(test)".to_owned(),
        input: Some(json!({"command": "echo test"})),
        output_preview: "head".to_owned(),
        full_output: Some(format!("{line0}\n{line1}\n{line2}\ntail")),
        spill_path: None,
        original_output_bytes: None,
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 10,
    });

    let mut insp = ToolInspectorOverlayState::new(idx, &log);
    assert!(insp.wrap);
    // Narrow viewport (36 cols -> content_w = 33) forces line0 and line1 to wrap onto multiple visual rows
    let _ = render_to_text(&insp, &log, 36, 10);
    let map = insp.last_logical_to_visual.borrow().clone();
    assert!(
        map.len() >= 3 && map[2] > 2,
        "expected logical line 2 to start past visual row 2, got {map:?}"
    );

    insp.handle_key(key(KeyCode::Char('/')), &log);
    for ch in "needle_hit".chars() {
        insp.handle_key(key(KeyCode::Char(ch)), &log);
    }
    assert_eq!(insp.match_lines, vec![2]);
    assert_eq!(insp.scroll, map[2]);
    assert!(insp.scroll > 2);

    let (view, _) = render_to_text(&insp, &log, 36, 10);
    assert!(view.contains("needle_hit"), "{view}");

    // Cross-span match highlighting on a multi-span styled line (e.g. syntect tokens)
    let theme = ThemePalette::adaptive(true);
    let multi_span = Line::from(vec![
        Span::styled("fn ", theme.accent),
        Span::styled("foo_bar", theme.bold),
        Span::styled("()", theme.dim),
    ]);
    let highlighted = apply_search_highlight(multi_span, "fn foo", true, &theme);
    let expected_hl = theme.match_highlight.add_modifier(Modifier::REVERSED);
    let reconstructed: String = highlighted
        .spans
        .iter()
        .map(|s| s.content.as_ref())
        .collect();
    assert_eq!(reconstructed, "fn foo_bar()");
    let hl_text: String = highlighted
        .spans
        .iter()
        .filter(|s| s.style == expected_hl)
        .map(|s| s.content.as_ref())
        .collect();
    assert_eq!(hl_text, "fn foo");

    // Unicode case-insensitive cross-span match (non-ASCII char length safety)
    let uni_line = Line::from(vec![
        Span::styled("ÜB", theme.accent),
        Span::styled("ER_İ_test", theme.normal),
    ]);
    let uni_hl = apply_search_highlight(uni_line, "über", false, &theme);
    let uni_matched: String = uni_hl
        .spans
        .iter()
        .filter(|s| s.style == theme.match_highlight)
        .map(|s| s.content.as_ref())
        .collect();
    assert_eq!(uni_matched, "ÜBER");
}

#[test]
fn spill_status_msg_is_not_shadowed_by_static_spill_banner() {
    let mut log = TranscriptLog::new();
    let idx = log.push(TranscriptEntry::ToolExecution {
        call_id: "c_spill_err".to_owned(),
        tool_name: "shell_exec".to_owned(),
        header_summary: "Bash(run)".to_owned(),
        input: Some(json!({"command": "echo run"})),
        output_preview: "preview".to_owned(),
        full_output: Some("clipped output".to_owned()),
        spill_path: Some("/tmp/missing-spill.log".to_owned()),
        original_output_bytes: Some(4096),
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 20,
    });
    let mut insp = ToolInspectorOverlayState::new(idx, &log);
    // Before any status_msg, static spill banner is shown
    let (before, _) = render_to_text(&insp, &log, 90, 12);
    assert!(before.contains("Load full spilled output"), "{before}");

    // After spill load error, status_msg takes precedence over static spill banner
    insp.on_spill_loaded(idx, Err("file deleted"), &log);
    let (after_err, _) = render_to_text(&insp, &log, 90, 12);
    assert!(
        after_err.contains("Failed to load spill file: file deleted"),
        "{after_err}"
    );
    assert!(!after_err.contains("Output truncated"), "{after_err}");

    // Copy confirmation also shows even while spilled
    insp.handle_key(key(KeyCode::Char('y')), &log);
    let (after_copy, _) = render_to_text(&insp, &log, 90, 12);
    assert!(after_copy.contains("Copied raw command"), "{after_copy}");
}

#[test]
fn inspector_clamps_hit_rects_handles_tiny_viewport_and_resets_sticky_scroll_on_resize() {
    let mut log = TranscriptLog::new();
    let body = (0..25)
        .map(|i| format!("line_{i:02} {}", "word ".repeat(14)))
        .collect::<Vec<_>>()
        .join("\n");
    let idx = log.push(TranscriptEntry::ToolExecution {
        call_id: "c_m10".to_owned(),
        tool_name: "shell_exec".to_owned(),
        header_summary: "Bash(long)".to_owned(),
        input: Some(json!({"command": "echo long"})),
        output_preview: "line_00".to_owned(),
        full_output: Some(body),
        spill_path: Some("/tmp/m10-spill.log".to_owned()),
        original_output_bytes: Some(8192),
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 5,
    });

    let mut insp = ToolInspectorOverlayState::new(idx, &log);
    // 1. Narrow width (24 cols): every hit rect must stay strictly within area bounds
    let narrow = Rect::new(2, 1, 24, 10);
    let theme = ThemePalette::adaptive(true);
    let mut buf = Buffer::empty(Rect::new(0, 0, 30, 12));
    insp.render(&log, narrow, &mut buf, &theme);
    let rects = insp.last_hit_rects.get();
    for r in [
        rects.tab_command,
        rects.tab_output,
        rects.btn_copy,
        rects.btn_wrap,
        rects.btn_load_spill,
        rects.btn_close,
    ] {
        if r.width > 0 {
            assert!(r.x >= narrow.x, "rect {r:?} left of {narrow:?}");
            assert!(
                r.right() <= narrow.right(),
                "rect {r:?} overflows right of {narrow:?}"
            );
            assert!(r.y >= narrow.y && r.bottom() <= narrow.bottom());
        }
    }

    // 2. Tiny viewport (< 20x6) renders dismiss notice instead of blank void, and Esc closes cleanly
    let (tiny_txt, _) = render_to_text(&insp, &log, 18, 5);
    assert!(tiny_txt.contains("Inspector (Esc)"), "{tiny_txt}");
    let (keep_esc, _) = insp.handle_key(key(KeyCode::Esc), &log);
    assert!(!keep_esc);

    // 3. Resize scroll stickiness: scroll to bottom at narrow width, then widen and press Up ONCE
    let mut insp2 = ToolInspectorOverlayState::new(idx, &log);
    let _ = render_to_text(&insp2, &log, 30, 10);
    insp2.handle_key(key(KeyCode::Char('G')), &log);
    let narrow_scroll = insp2.scroll;
    assert!(
        narrow_scroll > 30,
        "expected large wrapped scroll, got {narrow_scroll}"
    );

    // Widen terminal so total visual lines shrink dramatically
    let _ = render_to_text(&insp2, &log, 110, 16);
    let (wide_total, wide_vis) = insp2.last_body_meta.get();
    let wide_max_scroll = wide_total.saturating_sub(wide_vis.max(1));
    assert!(wide_max_scroll < narrow_scroll);

    // Single Up keypress must immediately scroll above wide_max_scroll
    insp2.handle_key(key(KeyCode::Up), &log);
    assert_eq!(insp2.scroll, wide_max_scroll.saturating_sub(1));

    // Same for WheelUp after jumping back to a stale huge scroll
    insp2.scroll = narrow_scroll;
    let (changed, _, _) = insp2.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        },
        &log,
    );
    assert!(changed);
    assert_eq!(insp2.scroll, wide_max_scroll.saturating_sub(3));
}
