use super::selection::{extract_line_slice, word_bounds_at};
use super::*;

use crate::status_bar::StatusBarConfig;
use crate::transcript::TranscriptEntry;
use crate::{TuiAction, TuiConfig, TuiSessionInfo};
use medal_core::ThinkingMode;
use medal_protocol::WireProtocol;
use medal_protocol::{AgentEvent, PolicyMode, SessionId, TokenUsage, TurnId};

fn fullscreen_test_state_with(use_color: bool, git_branch: Option<&str>) -> TuiState {
    let cfg = TuiConfig {
        version: "0.0.2".to_owned(),
        workspace_name: "medal".to_owned(),
        workspace_path: "/tmp/medal".to_owned(),
        sandbox_enabled: true,
        read_only: false,
        use_color,
        initial_fullscreen: true,
        mouse_scroll: true,
        markdown_line_numbers: true,
        status_bar: StatusBarConfig::default(),
        memory_count: 1,
        builtin_command_count: 30,
        custom_command_count: 0,
        skill_count: 0,
    };
    let sess = TuiSessionInfo {
        approver: None,
        session_id: SessionId::new(),
        model_id: "claude-sonnet-5-6".to_owned(),
        provider_id: "anthropic".to_owned(),
        provider_ready: true,
        api_key_status: "env:ANTHROPIC_API_KEY".to_owned(),
        protocol: WireProtocol::AnthropicMessages,
        thinking: ThinkingMode::Adaptive {
            display: medal_core::ThinkingDisplay::Summarized,
        },
        effort: Some("high".to_owned()),
        policy_mode: PolicyMode::AutoEdit,
        context_utilization_percent: 42,
        context_estimated_tokens: 84_000,
        context_window: 200_000,
        cumulative_usage: TokenUsage::default(),
        estimated_cost_usd: None,
        pricing: None,
        git_branch: git_branch.map(str::to_owned),
    };
    TuiState::new(cfg, sess, Vec::new(), Vec::new(), 80)
}

fn fullscreen_test_state(use_color: bool) -> TuiState {
    fullscreen_test_state_with(use_color, Some("main"))
}

fn buf_text(buf: &Buffer, area: Rect) -> String {
    (area.y..area.y.saturating_add(area.height))
        .map(|y| {
            (area.x..area.x.saturating_add(area.width))
                .filter_map(|x| buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn viewport_can_start_in_history_or_inside_the_streaming_tail() {
    let st = fullscreen_test_state(false);
    let history = [Line::from("old"), Line::from("last")];
    let tail = [Line::from("a"), Line::from("b"), Line::from("c")];
    let area = Rect::new(0, 0, 4, 2);
    for (scroll, expected) in [(1, "last\na   "), (3, "b   \nc   ")] {
        let mut buf = Buffer::empty(area);
        render_transcript_pane(
            (&history, &tail),
            scroll,
            4,
            area,
            false,
            &st.theme,
            &mut buf,
        );
        assert_eq!(buf_text(&buf, area), expected);
    }
}

#[test]
fn fullscreen_workspace_renders_banner_scrollbar_live_tail_and_scrolls() {
    for color in [true, false] {
        let mut st = fullscreen_test_state(color);
        assert!(st.is_fullscreen());
        assert_eq!(st.take_pending_scrollback(), Vec::new());

        let area = Rect::new(0, 0, 80, 20);
        let mut idle_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut idle_buf);
        let top_five = buf_text(&idle_buf, Rect::new(0, 0, 80, 5));
        assert!(top_five.contains("medal v"), "{top_five}");
        assert!(top_five.contains("medal"), "{top_five}");
        assert!(top_five.contains("directory"), "{top_five}");
        assert!(buf_text(&idle_buf, area).contains("main"), "{top_five}");
        assert!(top_five.contains("claude-sonnet-5-6"), "{top_five}");
        assert!(!top_five.contains("◆ medal"), "{top_five}");
        assert!(!top_five.contains("LIVE"), "{top_five}");
        assert!(!top_five.contains("/fs exit"), "{top_five}");

        for idx in 0..24 {
            st.transcript.push(TranscriptEntry::AssistantMarkdown {
                markdown: format!("## Section {idx}\n\nParagraph content line {idx}"),
            });
        }
        st.apply_agent_event(
            AgentEvent::TurnStarted {
                turn_id: TurnId::new(),
            },
            80,
        );
        st.apply_agent_event(
            AgentEvent::ModelTextDelta {
                turn_id: TurnId::new(),
                delta: "Streaming live answer...".to_owned(),
            },
            80,
        );

        let mut buf = Buffer::empty(area);
        let cursor = render_fullscreen_workspace(&mut st, area, &mut buf);
        assert!(cursor.is_some());
        assert!(st.fullscreen.follow_tail);
        assert!(st.fullscreen.last_total_lines > st.fullscreen.last_pane_height);

        let bottom_view = buf_text(&buf, area);
        assert!(bottom_view.contains("Streaming live answer..."));
        assert!(bottom_view.contains('┃'));
        assert!(!bottom_view.contains("LIVE"));
        assert!(!bottom_view.contains("/fs exit"));

        // Scroll up pauses auto-follow and reveals earlier sections
        let max_scroll = st
            .fullscreen
            .last_total_lines
            .saturating_sub(st.fullscreen.last_pane_height);
        st.fullscreen.scroll_up(15);
        assert!(!st.fullscreen.follow_tail);
        assert!(st.fullscreen.scroll < max_scroll);
        let mut scrolled_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut scrolled_buf);
        let scrolled_view = buf_text(&scrolled_buf, area);
        assert!(scrolled_view.contains("Section"), "{scrolled_view}");
        assert!(!scrolled_view.contains("Streaming live answer..."));
        assert!(
            scrolled_view.contains("↓ ") && scrolled_view.contains("End"),
            "missing unpinned scroll indicator: {scrolled_view}"
        );

        // Jump to top shows banner at row 0; jump to bottom restores follow_tail
        st.fullscreen.jump_top();
        assert_eq!(st.fullscreen.scroll, 0);
        let mut top_buf = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut top_buf);
        let jumped_top = buf_text(&top_buf, Rect::new(0, 0, 80, 2));
        assert!(jumped_top.contains("medal v"), "{jumped_top}");
        assert!(jumped_top.contains("medal"), "{jumped_top}");

        st.fullscreen.jump_bottom();
        assert!(st.fullscreen.follow_tail);
    }
}

#[test]
fn fullscreen_streams_multi_paragraph_and_fences_and_flushes_on_leave() {
    let mut st = fullscreen_test_state(false);
    let tid = TurnId::new();
    st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 80);
    st.apply_agent_event(
        AgentEvent::ModelTextDelta {
            turn_id: tid,
            delta: "First completed paragraph.\n\n```rust\nlet x = 42;\n```\n\nStreaming tail now"
                .to_owned(),
        },
        80,
    );

    let area = Rect::new(0, 0, 80, 20);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);
    let rendered = buf_text(&buf, area);
    assert!(
        rendered.contains("First completed paragraph."),
        "{rendered}"
    );
    assert!(rendered.contains("let x = 42;"), "{rendered}");
    assert!(rendered.contains("Streaming tail now"), "{rendered}");

    let leave = st.leave_fullscreen(80);
    assert_eq!(leave, vec![TuiAction::LeaveFullscreen]);
    let flushed: String = st
        .take_pending_scrollback()
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
        .collect();
    assert!(flushed.contains("First completed paragraph."));
    assert!(flushed.contains("let x = 42;"));
}

#[test]
fn fullscreen_renders_approval_overlay_on_compact_terminal() {
    use medal_protocol::{CapabilityKind, ToolCallId};
    use serde_json::json;

    let mut st = fullscreen_test_state(false);
    st.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("c_small").unwrap(),
            tool_name: "shell_exec".to_owned(),
            input: json!({"command": "echo small"}),
            capability: CapabilityKind::ProcessExec,
            reason: "confirm".to_owned(),
            options: medal_protocol::ApprovalOptions::default(),
        },
        80,
    );
    let area = Rect::new(0, 0, 80, 7);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);
    let rendered = buf_text(&buf, area);
    assert!(rendered.contains("Run this command?"), "{rendered}");
    assert!(rendered.contains("$ echo small"), "{rendered}");
    assert!(rendered.contains("[y]"), "{rendered}");
}

#[test]
fn sync_transcript_clamps_inline_synced_entries_across_rewind() {
    let mut st = fullscreen_test_state(false);
    for i in 0..4 {
        st.transcript.push(TranscriptEntry::Notice {
            text: format!("entry-{i}"),
            is_error: false,
        });
    }
    assert_eq!(st.leave_fullscreen(80), vec![TuiAction::LeaveFullscreen]);
    let _ = st.take_pending_scrollback();
    assert_eq!(st.enter_fullscreen().len(), 1);
    assert!(st.fullscreen.inline_synced_entries >= 4);

    st.apply_tui_event(
        crate::TuiEvent::SyncTranscript(vec![TranscriptEntry::Notice {
            text: "rewound-root".to_owned(),
            is_error: false,
        }]),
        80,
    );
    st.transcript.push(TranscriptEntry::Notice {
        text: "post-rewind-branch".to_owned(),
        is_error: false,
    });
    assert_eq!(st.leave_fullscreen(80), vec![TuiAction::LeaveFullscreen]);
    let flushed: String = st
        .take_pending_scrollback()
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
        .collect();
    assert!(flushed.contains("post-rewind-branch"));
}

#[test]
fn fullscreen_omits_top_header_bar_and_keeps_compacted_model_in_status_bar() {
    let mut st = fullscreen_test_state_with(false, Some("feat/tui-fullscreen-statusbar-slash-ux"));
    st.session.model_id = "workbuddy-ai/deepseek-v4.1-flash".to_owned();
    let area = Rect::new(0, 0, 100, 12);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);

    let top_five = buf_text(&buf, Rect::new(0, 0, 100, 5));
    assert!(top_five.contains("medal v"), "{top_five}");
    assert!(top_five.contains("medal"), "{top_five}");
    assert!(top_five.contains("directory"), "{top_five}");
    assert!(
        buf_text(&buf, area).contains("feat/tui-fullsc"),
        "{top_five}"
    );
    assert!(!top_five.contains("◆ medal"), "{top_five}");
    assert!(!top_five.contains("LIVE"), "{top_five}");
    assert!(!top_five.contains("/fs exit"), "{top_five}");
    assert!(!top_five.contains("workbuddy-ai/"), "{top_five}");

    let bottom_row = buf_text(&buf, Rect::new(0, 11, 100, 1));
    assert!(bottom_row.contains("deepseek-v4.1-flash"), "{bottom_row}");
    assert!(!bottom_row.contains("workbuddy-ai/"), "{bottom_row}");
    assert!(!bottom_row.contains("/help"), "{bottom_row}");
}

fn send_click(st: &mut TuiState, col: u16, row: u16, w: u16, h: u16) -> (bool, Vec<TuiAction>) {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
    let (c1, _) = st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        },
        w,
        h,
    );
    let (c2, acts) = st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        },
        w,
        h,
    );
    (c1 || c2, acts)
}

#[test]
fn clicking_visible_scroll_hint_resumes_following_without_changing_the_draft() {
    for (truecolor, width) in [(true, 80), (false, 80), (true, 14), (false, 14)] {
        let mut st = fullscreen_test_state(true);
        st.theme = ThemePalette::resolve_auto(false, truecolor);
        st.composer.set_text("draft\nsecond");
        let area = Rect::new(0, 0, width, 18);
        let render = |st: &mut TuiState| {
            let mut buf = Buffer::empty(area);
            render_fullscreen_workspace(st, area, &mut buf);
            buf
        };
        for i in 0..30 {
            st.transcript.push(TranscriptEntry::AssistantMarkdown {
                markdown: format!("message {i}"),
            });
        }
        render(&mut st);
        st.fullscreen.scroll_up(12);
        let buf = render(&mut st);
        let hint = st.fullscreen.scroll_hint_rect;
        let label = buf_text(&buf, hint);
        if width == 80 {
            assert_eq!(label, "↓ 12 lines · End");
        } else {
            assert!(label.starts_with("↓ 12") && label.ends_with('…'), "{label}");
        }

        let click = |st: &mut TuiState, x, y| send_click(st, x, y, width, area.height);
        click(&mut st, hint.x - 1, hint.y);
        click(&mut st, hint.x, hint.y + 1);
        assert!(!st.fullscreen.follow_tail);
        let (changed, actions) = click(&mut st, hint.right() - 1, hint.y);
        assert!(changed && actions.is_empty());
        assert!(st.fullscreen.follow_tail);
        assert_eq!(st.composer.text(), "draft\nsecond");
        assert_eq!(
            st.fullscreen.scroll,
            st.fullscreen.last_total_lines - st.fullscreen.last_pane_height
        );

        st.transcript.push(TranscriptEntry::AssistantMarkdown {
            markdown: "latest".to_owned(),
        });
        let buf = render(&mut st);
        assert!(buf_text(&buf, area).contains("latest"));
        assert_eq!(st.fullscreen.scroll_hint_rect, Rect::ZERO);

        st.fullscreen.scroll_up(12);
        render(&mut st);
        st.trigger_copy("sample".to_owned());
        render(&mut st);
        assert_eq!(st.fullscreen.scroll_hint_rect, Rect::ZERO);
        click(&mut st, hint.x, hint.y);
        assert!(!st.fullscreen.follow_tail);
        st.advance_clock(2_500);
        render(&mut st);
        click(&mut st, hint.x, hint.y);
        assert!(st.fullscreen.follow_tail);
    }
}

#[test]
fn fullscreen_click_toggles_expandable_entry_and_ctrl_o_opens_drawer() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use serde_json::json;

    let mut st = fullscreen_test_state(false);
    st.transcript.push(TranscriptEntry::ToolExecution {
        call_id: "c_click".to_owned(),
        tool_name: "shell_exec".to_owned(),
        header_summary: "Bash(echo hi)".to_owned(),
        input: Some(json!({"command": "echo hi --full-clicked-arg"})),
        output_preview: "line 1".to_owned(),
        full_output: Some("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8-expanded-tail".to_owned()),
        spill_path: None,
        original_output_bytes: None,
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 150,
    });

    let area = Rect::new(0, 0, 80, 20);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);
    assert!(!buf_text(&buf, area).contains("l8-expanded-tail"));

    let tool_row = (0..12u16)
        .find(|&y| buf_text(&buf, Rect::new(0, y, 80, 1)).contains("Bash(echo hi)"))
        .expect("tool row in fullscreen pane");
    assert!(send_click(&mut st, 6, tool_row, 80, 20).0);
    assert!(st.fullscreen.expanded_entries.contains_key(&1));

    let mut expanded_buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut expanded_buf);
    let after = buf_text(&expanded_buf, area);
    assert!(after.contains("--full-clicked-arg"), "{after}");
    st.fullscreen.jump_bottom();
    render_fullscreen_workspace(&mut st, area, &mut expanded_buf);
    assert!(buf_text(&expanded_buf, area).contains("l8-expanded-tail"));

    // Ctrl+O 打开底部停靠 Stage 2 ToolInspector 抽屉，且保持在 /fullscreen
    assert_eq!(
        st.handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            80,
            20,
        ),
        [] as [crate::state::TuiAction; 0]
    );
    assert!(st.is_fullscreen());
    assert!(matches!(
        st.overlay,
        Some(crate::popup::ActiveOverlay::ToolInspector(_))
    ));
}

#[test]
fn fullscreen_live_and_completed_thinking_click_toggles() {
    let mut st = fullscreen_test_state(false);
    st.show_live_thinking = true;
    st.fullscreen.follow_tail = true;
    st.transcript.push(TranscriptEntry::Thinking {
        text: "deep thought detail line".to_owned(),
        duration_ms: 800,
        line_count: 1,
    });

    let area = Rect::new(0, 0, 80, 20);
    let mut t_buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut t_buf);
    assert!(buf_text(&t_buf, area).contains("deep thought detail line"));
    let think_row = (0..16u16)
        .find(|&y| buf_text(&t_buf, Rect::new(0, y, 80, 1)).contains("Thought for"))
        .expect("thinking row");
    assert!(send_click(&mut st, 6, think_row, 80, 20).0);
    assert!(!st.fullscreen.follow_tail);
    let mut t_collapsed = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut t_collapsed);
    assert!(!buf_text(&t_collapsed, area).contains("deep thought detail line"));

    // 流式进行中的 Thinking 也可直接点击展开/收起
    st.advance_clock(600);
    st.show_live_thinking = false;
    let tid = TurnId::new();
    st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 80);
    st.apply_agent_event(
        AgentEvent::ModelThinkingDelta {
            turn_id: tid,
            delta: "streaming live thought".to_owned(),
        },
        80,
    );
    let mut live_buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut live_buf);
    let live_think_row = (0..16u16)
        .find(|&y| buf_text(&live_buf, Rect::new(0, y, 80, 1)).contains("▸ Thinking"))
        .expect("live thinking row");
    assert!(send_click(&mut st, 4, live_think_row, 80, 20).0);
    assert!(st.show_live_thinking);
}

#[test]
fn fullscreen_drag_select_copies_clean_text_strips_code_gutter_and_handles_cjk() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ratatui::style::Modifier;

    let mut st = fullscreen_test_state(true);
    st.transcript.push(TranscriptEntry::AssistantMarkdown {
        markdown: "你好世界 hello\n```rust\nlet x = 1;\nlet y = 2;\n```".to_owned(),
    });

    let area = Rect::new(0, 0, 80, 20);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);

    let greet_row = (0..16u16)
        .find(|&y| buf_text(&buf, Rect::new(0, y, 80, 1)).contains("hello"))
        .expect("greeting row");
    let code_y_row = (0..16u16)
        .find(|&y| buf_text(&buf, Rect::new(0, y, 80, 1)).contains("let y = 2;"))
        .expect("code line 2 row");

    // 从中文第 2 汉字半格开始，拖拽到代码块第 2 行末尾（跨普通文本 + CJK + 带行号代码块）
    let (c1, _) = st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: greet_row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        },
        80,
        20,
    );
    assert!(!c1);
    let (c2, a2) = st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 25,
            row: code_y_row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        },
        80,
        20,
    );
    assert!(c2);
    assert_eq!(a2, [] as [crate::state::TuiAction; 0]);

    // 验证渲染层对选区（含双宽汉字）施加 REVERSED 高亮
    let mut hl_buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut hl_buf);
    assert!(
        hl_buf
            .cell((2, greet_row))
            .unwrap()
            .style()
            .add_modifier
            .contains(Modifier::REVERSED)
    );
    assert!(
        hl_buf
            .cell((3, greet_row))
            .unwrap()
            .style()
            .add_modifier
            .contains(Modifier::REVERSED)
    );

    let (c3, acts) = st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 25,
            row: code_y_row,
            modifiers: crossterm::event::KeyModifiers::NONE,
        },
        80,
        20,
    );
    assert!(c3);
    let Some(TuiAction::CopyToClipboard(copied)) = acts.first() else {
        panic!("expected CopyToClipboard, got {acts:?}");
    };
    assert!(copied.contains("好世界 hello"), "{copied:?}");
    assert!(copied.contains("let x = 1;"), "{copied:?}");
    assert!(copied.contains("let y = 2;"), "{copied:?}");
    assert!(!copied.contains("│   1 │"), "gutter leaked: {copied:?}");
    assert!(!copied.contains("│   2 │"), "gutter leaked: {copied:?}");

    // 输入区顶部边框右侧展示轻量复制回执并在约 2s 后自动消失
    let mut toast_buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut toast_buf);
    let toast_text = buf_text(&toast_buf, area);
    assert!(toast_text.contains("Copied"), "{toast_text}");
    assert!(st.advance_clock(2_500));
    assert!(st.active_copy_notice().is_none());
}

#[test]
fn fullscreen_double_and_triple_click_select_paths_and_lines() {
    use serde_json::json;

    let mut st = fullscreen_test_state(true);
    st.transcript.push(TranscriptEntry::AssistantMarkdown {
        markdown: "Check `crates/medal-tui/src/fullscreen.rs` please.\n\nSecond line content."
            .to_owned(),
    });
    st.transcript.push(TranscriptEntry::ToolExecution {
        call_id: "c_sel".to_owned(),
        tool_name: "shell_exec".to_owned(),
        header_summary: "Bash(echo guard)".to_owned(),
        input: Some(json!({"command": "echo guard-expanded"})),
        output_preview: "ok".to_owned(),
        full_output: None,
        spill_path: None,
        original_output_bytes: None,
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 50,
    });

    let area = Rect::new(0, 0, 80, 14);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);

    let path_row = (0..10u16)
        .find(|&y| buf_text(&buf, Rect::new(0, y, 80, 1)).contains("fullscreen.rs"))
        .expect("path row");
    let row_str = buf_text(&buf, Rect::new(0, path_row, 80, 1));
    let path_col = u16::try_from(row_str.find("fullscreen.rs").unwrap()).unwrap();

    // 双击文件路径 -> 复制完整路径
    st.advance_clock(160);
    assert_eq!(
        send_click(&mut st, path_col, path_row, 80, 14).1,
        [] as [crate::state::TuiAction; 0]
    );
    st.advance_clock(160);
    let dbl = send_click(&mut st, path_col, path_row, 80, 14).1;
    assert_eq!(
        dbl,
        vec![TuiAction::CopyToClipboard(
            "crates/medal-tui/src/fullscreen.rs".to_owned()
        )]
    );

    // 存在选区时，点击下方可展开 Tool 卡片仅取消选中，不误触展开
    let tool_row = (0..10u16)
        .find(|&y| buf_text(&buf, Rect::new(0, y, 80, 1)).contains("Bash(echo guard)"))
        .expect("tool row");
    st.advance_clock(600);
    assert_eq!(
        send_click(&mut st, 6, tool_row, 80, 14).1,
        [] as [crate::state::TuiAction; 0]
    );
    assert!(!st.fullscreen.has_selection());
    assert!(!st.fullscreen.expanded_entries.contains_key(&2));

    // 三击整行复制
    st.advance_clock(600);
    send_click(&mut st, path_col, path_row, 80, 14);
    st.advance_clock(160);
    send_click(&mut st, path_col, path_row, 80, 14);
    st.advance_clock(160);
    let triple = send_click(&mut st, path_col, path_row, 80, 14).1;
    assert_eq!(
        triple,
        vec![TuiAction::CopyToClipboard(
            "Check crates/medal-tui/src/fullscreen.rs please.".to_owned()
        )]
    );
    assert!(st.fullscreen.has_selection());
}

#[test]
fn fullscreen_keyboard_copy_esc_and_drag_autoscroll() {
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };

    let mut st = fullscreen_test_state(true);
    st.transcript.push(TranscriptEntry::AssistantMarkdown {
        markdown: "Check `crates/medal-tui/src/fullscreen.rs` please.\n\nSecond line content."
            .to_owned(),
    });

    let area = Rect::new(0, 0, 80, 14);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);

    let path_row = (0..10u16)
        .find(|&y| buf_text(&buf, Rect::new(0, y, 80, 1)).contains("fullscreen.rs"))
        .expect("path row");
    let row_str = buf_text(&buf, Rect::new(0, path_row, 80, 1));
    let path_col = u16::try_from(row_str.find("fullscreen.rs").unwrap()).unwrap();

    // 有选区时 Esc 仅取消选区、不进入 rewind 双击确认
    st.advance_clock(160);
    send_click(&mut st, path_col, path_row, 80, 14);
    st.advance_clock(160);
    send_click(&mut st, path_col, path_row, 80, 14);
    assert!(st.fullscreen.has_selection());
    assert_eq!(
        st.handle_key(key(KeyCode::Esc), 80, 14),
        [] as [crate::state::TuiAction; 0]
    );
    assert!(!st.fullscreen.has_selection());
    assert!(!st.esc_armed());

    // 选中后按 Ctrl+C 直接复制并清掉选区（且不触发退出双按）
    st.advance_clock(600);
    send_click(&mut st, path_col, path_row, 80, 14);
    st.advance_clock(160);
    send_click(&mut st, path_col, path_row, 80, 14);
    let ctrl_c = st.handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        80,
        14,
    );
    assert_eq!(
        ctrl_c,
        vec![TuiAction::CopyToClipboard(
            "crates/medal-tui/src/fullscreen.rs".to_owned()
        )]
    );
    assert!(!st.fullscreen.has_selection());
    assert!(!st.ctrl_c_armed());

    // 无选区时按 Alt+C 复制最后一条助手回复
    let alt_c = st.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT), 80, 14);
    assert_eq!(
        alt_c,
        vec![TuiAction::CopyToClipboard(
            "Check `crates/medal-tui/src/fullscreen.rs` please.\n\nSecond line content.".to_owned()
        )]
    );

    // 长历史中向上滚后拖到底部以下可自动向下滚动扩展选区
    for idx in 0..20 {
        st.transcript.push(TranscriptEntry::Notice {
            text: format!("scroll line {idx}"),
            is_error: false,
        });
    }
    let mut long_buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut long_buf);
    st.fullscreen.jump_top();
    render_fullscreen_workspace(&mut st, area, &mut long_buf);
    let start_scroll = st.fullscreen.scroll;
    st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 3,
            modifiers: KeyModifiers::NONE,
        },
        80,
        14,
    );
    st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 10,
            row: 12,
            modifiers: KeyModifiers::NONE,
        },
        80,
        14,
    );
    assert!(st.fullscreen.scroll > start_scroll);
}

#[test]
fn fullscreen_gutter_table_and_softwrap_extraction_work() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let mut st = fullscreen_test_state(true);
    st.transcript.push(TranscriptEntry::AssistantMarkdown {
            markdown: "```rust\nlet bar = \"│\";\nlet next = 1;\n```\n\n| A | B |\n| --- | --- |\n| left | right |\n\nalpha bravo charlie delta echo foxtrot".to_owned(),
        });
    let area = Rect::new(0, 0, 26, 20);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);

    let rows: Vec<String> = (0..20)
        .map(|r| {
            (0..26)
                .map(|c| buf.cell((c, r)).unwrap().symbol())
                .collect::<String>()
        })
        .collect();
    let code1 = rows
        .iter()
        .position(|r| r.contains("let bar"))
        .expect("code line 1");
    let code2 = code1 + 1;

    st.fullscreen.selection = Some(TextSelection {
        anchor: TextPoint {
            row: st.fullscreen.scroll + code1,
            col: 1,
        },
        head: TextPoint {
            row: st.fullscreen.scroll + code2,
            col: 2,
        },
        dragging: false,
    });
    let multi = st.fullscreen.extract_selected_text(&st.theme).unwrap();
    assert!(multi.contains("let bar = \"│\";"), "{multi:?}");
    assert!(!multi.contains("│   2"), "leaked gutter: {multi:?}");

    let tbl_row = rows
        .iter()
        .position(|r| r.contains("left"))
        .expect("table row");
    st.fullscreen.selection = Some(TextSelection {
        anchor: TextPoint {
            row: st.fullscreen.scroll + tbl_row,
            col: 0,
        },
        head: TextPoint {
            row: st.fullscreen.scroll + tbl_row,
            col: 20,
        },
        dragging: false,
    });
    let tbl = st.fullscreen.extract_selected_text(&st.theme).unwrap();
    assert!(tbl.starts_with('│'), "{tbl:?}");

    let prose_r1 = rows
        .iter()
        .position(|r| r.contains("alpha bravo"))
        .expect("prose row 1");
    st.fullscreen.selection = Some(TextSelection {
        anchor: TextPoint {
            row: st.fullscreen.scroll + prose_r1,
            col: 0,
        },
        head: TextPoint {
            row: st.fullscreen.scroll + prose_r1 + 1,
            col: 10,
        },
        dragging: false,
    });
    let prose = st.fullscreen.extract_selected_text(&st.theme).unwrap();
    assert!(prose.contains(' '), "missing soft-wrap space: {prose:?}");
    assert!(!prose.contains('\n'), "expected soft unwrap: {prose:?}");
}

#[test]
fn fullscreen_zwj_word_bounds_ctrl_c_and_singular_toast_work() {
    use crate::wrap::display_width;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let mut st = fullscreen_test_state(true);
    st.transcript.push(TranscriptEntry::AssistantMarkdown {
        markdown: "👨‍👩‍👧 family .. std::vec::Vec".to_owned(),
    });
    let area = Rect::new(0, 0, 40, 14);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);

    let rows: Vec<String> = (0..14)
        .map(|r| {
            (0..40)
                .map(|c| buf.cell((c, r)).unwrap().symbol())
                .collect::<String>()
        })
        .collect();
    let fam_row = rows
        .iter()
        .position(|r| r.contains("family"))
        .expect("family row");
    st.fullscreen.selection = Some(TextSelection {
        anchor: TextPoint {
            row: st.fullscreen.scroll + fam_row,
            col: 0,
        },
        head: TextPoint {
            row: st.fullscreen.scroll + fam_row,
            col: 8,
        },
        dragging: false,
    });
    let fam_acts = st.handle_key(
        KeyEvent::new(KeyCode::Char('C'), KeyModifiers::CONTROL),
        40,
        14,
    );
    assert_eq!(
        fam_acts,
        vec![TuiAction::CopyToClipboard("👨‍👩‍👧 family".to_owned())]
    );

    let (line, meta) = st
        .fullscreen
        .line_with_meta(st.fullscreen.scroll + fam_row)
        .unwrap();
    let dots_byte = rows[fam_row].find("..").unwrap();
    let dots_col = u16::try_from(display_width(&rows[fam_row][..dots_byte])).unwrap();
    let (d_lo, d_hi) = word_bounds_at(line, dots_col, meta).unwrap();
    assert_eq!(
        extract_line_slice(line, meta, d_lo, Some(d_hi), false),
        ".."
    );
    let scoped_byte = rows[fam_row].find("std::vec").unwrap();
    let scoped_col = u16::try_from(display_width(&rows[fam_row][..scoped_byte])).unwrap();
    let (s_lo, s_hi) = word_bounds_at(line, scoped_col, meta).unwrap();
    assert_eq!(
        extract_line_slice(line, meta, s_lo, Some(s_hi), false),
        "std::vec::Vec"
    );
    let singular = st.trigger_copy("one\n".to_owned());
    assert_eq!(
        singular,
        vec![TuiAction::CopyToClipboard("one\n".to_owned())]
    );
    assert_eq!(st.active_copy_notice(), Some("Copied 1 line"));
}

#[test]
fn fullscreen_expand_click_wheel_drift_and_shortcut_guards() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use serde_json::json;

    let mut st = fullscreen_test_state(true);
    st.transcript.push(TranscriptEntry::ToolExecution {
        call_id: "c_exp".to_owned(),
        tool_name: "shell_exec".to_owned(),
        header_summary: "Bash(seq 1 10)".to_owned(),
        input: Some(json!({"command": "seq 1 10"})),
        output_preview: "ok".to_owned(),
        full_output: Some("l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8".to_owned()),
        spill_path: None,
        original_output_bytes: None,
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 50,
    });
    let area = Rect::new(0, 0, 80, 18);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);
    let tool_row = (0..18)
        .find(|&r| {
            (0..80)
                .map(|c| buf.cell((c, r)).unwrap().symbol())
                .collect::<String>()
                .contains("Bash(seq 1 10)")
        })
        .expect("tool row");

    assert!(send_click(&mut st, 4, tool_row, 80, 18).0);
    assert!(st.fullscreen.expanded_entries.contains_key(&1));
    render_fullscreen_workspace(&mut st, area, &mut buf);
    st.advance_clock(160);
    assert!(send_click(&mut st, 4, tool_row, 80, 18).0);
    assert!(!st.fullscreen.expanded_entries.contains_key(&1));
    assert!(!st.fullscreen.has_selection());

    st.advance_clock(160);
    send_click(&mut st, 4, tool_row, 80, 18);
    st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 4,
            row: tool_row,
            modifiers: KeyModifiers::NONE,
        },
        80,
        18,
    );
    st.advance_clock(80);
    let (_, acts_after_wheel) = send_click(&mut st, 4, tool_row, 80, 18);
    assert_eq!(acts_after_wheel, Vec::new());

    st.fullscreen.expanded_entries.clear();
    st.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::ALT), 80, 18);
    assert!(st.fullscreen.expanded_entries.contains_key(&1));
    st.apply_tui_event(
        crate::state::TuiEvent::MarkdownLineNumbersUpdated(false),
        80,
    );
    assert!(st.fullscreen.expanded_entries.contains_key(&1));

    for action_clear in [0u8, 1, 2, 3] {
        st.fullscreen.selection = Some(TextSelection {
            anchor: TextPoint { row: 0, col: 0 },
            head: TextPoint { row: 0, col: 3 },
            dragging: false,
        });
        match action_clear {
            0 => {
                st.handle_key(
                    KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
                    80,
                    18,
                );
            }
            1 => st.handle_paste("abc"),
            2 => st.apply_tui_event(crate::state::TuiEvent::OpenHelp, 80),
            _ => {
                st.overlay = None;
                st.apply_tui_event(crate::state::TuiEvent::MouseScrollUpdated(false), 80);
            }
        }
        assert!(!st.fullscreen.has_selection(), "case {action_clear}");
    }
}

fn key(code: crossterm::event::KeyCode) -> crossterm::event::KeyEvent {
    crossterm::event::KeyEvent::new(code, crossterm::event::KeyModifiers::NONE)
}

fn find_substring_cell(buf: &Buffer, area: Rect, needle: &str) -> Option<(u16, u16)> {
    for y in area.y..area.y.saturating_add(area.height) {
        let row_str: String = (area.x..area.x.saturating_add(area.width))
            .filter_map(|x| buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
            .collect();
        if let Some(byte_idx) = row_str.find(needle) {
            let col_offset = display_width(&row_str[..byte_idx]);
            return Some((
                area.x
                    .saturating_add(u16::try_from(col_offset).unwrap_or(0)),
                y,
            ));
        }
    }
    None
}

#[test]
#[allow(clippy::too_many_lines)]
fn progressive_click_flow_peek_step_cap_safe_body_copy_and_drawer() {
    use serde_json::json;

    let mut st = fullscreen_test_state(false);
    let raw_cmd = (1..=14)
        .map(|i| format!("echo step_{i}"))
        .collect::<Vec<_>>()
        .join(" && ");
    let long_out = (1..=160)
        .map(|i| format!("out_line_{i:03}"))
        .collect::<Vec<_>>()
        .join("\n");
    let hdr =
        crate::transcript::format_tool_header("shell_exec", Some(&json!({"command": raw_cmd})));
    st.transcript.push(TranscriptEntry::ToolExecution {
        call_id: "c_prog".to_owned(),
        tool_name: "shell_exec".to_owned(),
        header_summary: hdr,
        input: Some(json!({"command": raw_cmd, "cwd": "crates/medal-tui"})),
        output_preview: "out_line_001".to_owned(),
        full_output: Some(long_out.clone()),
        spill_path: None,
        original_output_bytes: None,
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 250,
    });

    let area = Rect::new(0, 0, 100, 48);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);
    let stage0 = buf_text(&buf, area);
    assert!(stage0.contains("[Peek +24]"), "{stage0}");
    assert!(!stage0.contains("(/fs to expand)"), "{stage0}");

    // 1. Click card (Collapsed -> Peek(24))
    let (px, py) = find_substring_cell(&buf, area, "[Peek +24]").expect("peek pill");
    assert!(send_click(&mut st, px + 1, py, 100, 48).0);
    assert_eq!(
        st.fullscreen.expanded_entries.get(&1).copied(),
        Some(ToolExpandLevel::Peek { output_limit: 24 })
    );

    let mut peek_buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut peek_buf);
    let peek_text = buf_text(&peek_buf, area);
    assert!(peek_text.contains("more cmd line(s)"), "{peek_text}");
    assert!(peek_text.contains("out_line_024"), "{peek_text}");
    assert!(!peek_text.contains("out_line_025"), "{peek_text}");
    assert!(peek_text.contains("[+30 more (136 left)]"), "{peek_text}");

    // 2. Clicking a body line inside Peek does NOT collapse
    let (bx, by) = find_substring_cell(&peek_buf, area, "out_line_005").expect("body line");
    st.advance_clock(600);
    let (changed, acts) = send_click(&mut st, bx + 2, by, 100, 48);
    assert!(!changed);
    assert_eq!(acts, Vec::new());
    assert_eq!(
        st.fullscreen.expanded_entries.get(&1).copied(),
        Some(ToolExpandLevel::Peek { output_limit: 24 })
    );

    // 3. Click [Copy cmd] copies the EXACT raw command (not multi-line formatted)
    let (cx, cy) = find_substring_cell(&peek_buf, area, "[Copy cmd]").expect("copy cmd pill");
    st.advance_clock(600);
    let (_, copy_acts) = send_click(&mut st, cx + 2, cy, 100, 48);
    assert_eq!(copy_acts, vec![TuiAction::CopyToClipboard(raw_cmd)]);
    assert!(
        st.active_copy_notice()
            .is_some_and(|m| m.contains("Copied command"))
    );

    // 4. Click [+30 more] -> Peek(54) -> repeat until capped at 120
    let (mx, my) = find_substring_cell(&peek_buf, area, "[+30 more").expect("more pill");
    st.advance_clock(600);
    assert!(send_click(&mut st, mx + 2, my, 100, 45).0);
    assert_eq!(
        st.fullscreen.expanded_entries.get(&1).copied(),
        Some(ToolExpandLevel::Peek { output_limit: 54 })
    );

    // Scroll to bottom and click [+30 more] repeatedly until capped at 120
    for expected in [84usize, 114, 120] {
        st.fullscreen.jump_bottom();
        let mut b = Buffer::empty(area);
        render_fullscreen_workspace(&mut st, area, &mut b);
        let (x, y) = find_substring_cell(&b, area, "more (").expect("step pill");
        st.advance_clock(600);
        assert!(send_click(&mut st, x + 2, y, 100, 45).0);
        assert_eq!(
            st.fullscreen.expanded_entries.get(&1).copied(),
            Some(ToolExpandLevel::Peek {
                output_limit: expected
            })
        );
    }

    // At cap 120: shows [Open Drawer (all 160 lines)] and clicking it opens ToolInspector on entry 1
    st.fullscreen.jump_bottom();
    let mut cap_buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut cap_buf);
    let cap_text = buf_text(&cap_buf, area);
    assert!(
        cap_text.contains("[Open Drawer (all 160 lines)]"),
        "{cap_text}"
    );
    let (ox, oy) =
        find_substring_cell(&cap_buf, area, "[Open Drawer (all 160 lines)]").expect("drawer");
    st.advance_clock(600);
    assert!(send_click(&mut st, ox + 2, oy, 100, 45).0);
    assert!(matches!(
        st.overlay,
        Some(crate::popup::ActiveOverlay::ToolInspector(ref insp)) if insp.entry_idx == 1
    ));

    // Close drawer, click [Collapse] pill -> back to Collapsed
    st.overlay = None;
    let (kx, ky) = find_substring_cell(&cap_buf, area, "[Collapse]").expect("collapse pill");
    st.advance_clock(600);
    assert!(send_click(&mut st, kx + 2, ky, 100, 45).0);
    assert!(!st.fullscreen.expanded_entries.contains_key(&1));
}

#[test]
fn per_tool_live_peek_expands_only_clicked_running_tool() {
    use serde_json::json;

    let mut st = fullscreen_test_state(false);
    let tid = TurnId::new();
    let cid1 = ToolCallId::new("live_1").unwrap();
    let cid2 = ToolCallId::new("live_2").unwrap();
    st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 100);
    st.apply_agent_event(
        AgentEvent::ToolStarted {
            turn_id: tid,
            call_id: cid1.clone(),
            tool_name: "shell_exec".to_owned(),
            input: Some(json!({"command": "cmd_one_a && cmd_one_b && cmd_one_c"})),
        },
        100,
    );
    st.apply_agent_event(
        AgentEvent::ToolStarted {
            turn_id: tid,
            call_id: cid2.clone(),
            tool_name: "shell_exec".to_owned(),
            input: Some(json!({"command": "cmd_two_alpha && cmd_two_beta"})),
        },
        100,
    );
    for i in 1..=30 {
        st.apply_agent_event(
            AgentEvent::ToolProgress {
                turn_id: tid,
                call_id: cid1.clone(),
                message: format!("t1_prog_{i:02}"),
            },
            100,
        );
        st.apply_agent_event(
            AgentEvent::ToolProgress {
                turn_id: tid,
                call_id: cid2.clone(),
                message: format!("t2_prog_{i:02}"),
            },
            100,
        );
    }

    let area = Rect::new(0, 0, 100, 40);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);
    let (x1, y1) = find_substring_cell(&buf, area, "cmd_one_a").expect("tool 1 header");
    assert!(send_click(&mut st, x1, y1, 100, 40).0);
    assert!(st.fullscreen.expanded_live_tools.contains(&cid1));
    assert!(!st.fullscreen.expanded_live_tools.contains(&cid2));

    let mut peek_buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut peek_buf);
    let txt = buf_text(&peek_buf, area);
    assert!(txt.contains("$ cmd_one_a &&"), "{txt}");
    assert!(txt.contains("t1_prog_07"), "{txt}"); // 30 - 24 + 1 = 07
    assert!(!txt.contains("t1_prog_06"), "{txt}"); // capped at 24 lines
    assert!(!txt.contains("$ cmd_two_alpha &&"), "{txt}"); // sibling stays collapsed
}

#[test]
fn narrow_wrapped_tool_card_pills_remain_clickable_on_wrapped_visual_rows() {
    use serde_json::json;

    let mut st = fullscreen_test_state(false);
    let raw_cmd = (1..=6)
        .map(|i| format!("echo wrapped_arg_{i}"))
        .collect::<Vec<_>>()
        .join(" && ");
    let long_out = (1..=160)
        .map(|i| format!("row_{i:03}"))
        .collect::<Vec<_>>()
        .join("\n");
    let hdr =
        crate::transcript::format_tool_header("shell_exec", Some(&json!({"command": raw_cmd})));
    st.transcript.push(TranscriptEntry::ToolExecution {
        call_id: "c_narrow".to_owned(),
        tool_name: "shell_exec".to_owned(),
        header_summary: hdr,
        input: Some(json!({"command": raw_cmd, "cwd": "crates/medal-tui"})),
        output_preview: "row_001".to_owned(),
        full_output: Some(long_out),
        spill_path: Some("/tmp/narrow-spill.log".to_owned()),
        original_output_bytes: Some(128 * 1024),
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 420,
    });

    // Width 60 (body_w = 59) wraps Stage 0 spilled footer & Stage 1 footer onto 2 visual rows
    let area = Rect::new(0, 0, 60, 45);
    let mut s0_buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut s0_buf);
    let s0_txt = buf_text(&s0_buf, area);
    assert!(s0_txt.contains("[Inspect]"), "{s0_txt}");

    // Find the footer [Inspect] on its wrapped row (distinct from the header row)
    let (peek_x, peek_y) = find_substring_cell(&s0_buf, area, "[Peek +24]").expect("peek pill");
    // Verify Stage 0 footer wraps onto 2 rows at width 60 (spilled tag pushes [Inspect] onto next row)
    let footer_inspect = (peek_y..area.height)
        .find_map(|y| find_substring_cell(&s0_buf, Rect::new(0, y, 60, 1), "[Inspect]"))
        .expect("footer [Inspect] pill");
    assert!(
        footer_inspect.1 > peek_y || footer_inspect.0 > peek_x,
        "expected footer [Inspect] after [Peek +24]"
    );

    // Clicking [Inspect] on the wrapped row must open ToolInspector
    assert!(send_click(&mut st, footer_inspect.0 + 1, footer_inspect.1, 60, 45).0);
    assert!(matches!(
        st.overlay,
        Some(crate::popup::ActiveOverlay::ToolInspector(ref insp)) if insp.entry_idx == 1
    ));
    st.overlay = None;

    // Now expand to Stage 1 Peek via clicking [Peek +24]
    st.advance_clock(600);
    assert!(send_click(&mut st, peek_x + 1, peek_y, 60, 45).0);
    assert_eq!(
        st.fullscreen.expanded_entries.get(&1).copied(),
        Some(ToolExpandLevel::Peek { output_limit: 24 })
    );

    // Render Stage 1 at width 60: footer `[+30 more (136 left)] [Open Drawer] [Copy output] [Collapse]` wraps onto 2 visual rows!
    st.fullscreen.jump_bottom();
    let mut s1_buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut s1_buf);
    let (more_x, more_y) =
        find_substring_cell(&s1_buf, area, "[+30 more").expect("stage1 more pill");
    let (collapse_x, collapse_y) = (more_y..area.height)
        .find_map(|y| find_substring_cell(&s1_buf, Rect::new(0, y, 60, 1), "[Collapse]"))
        .expect("stage1 wrapped [Collapse] pill");
    assert!(
        collapse_y > more_y,
        "expected Stage 1 footer [Collapse] to wrap onto a second visual row (more_y={more_y}, collapse_y={collapse_y}, more_x={more_x})\n{}",
        buf_text(&s1_buf, area)
    );

    // Clicking [Collapse] on the wrapped second visual row MUST collapse the card!
    st.advance_clock(600);
    assert!(send_click(&mut st, collapse_x + 2, collapse_y, 60, 45).0);
    assert!(!st.fullscreen.expanded_entries.contains_key(&1));
}

#[test]
fn command_report_expand_and_more_clicks_reveal_lines_and_clamp_step_label() {
    let mut st = fullscreen_test_state(false);
    let body_150 = (1..=150)
        .map(|i| format!("report_line_{i:03}"))
        .collect::<Vec<_>>()
        .join("\n");
    st.transcript.push(TranscriptEntry::CommandReport {
        title: "Audit Report".to_owned(),
        body: body_150,
        is_diff: false,
    });

    let area = Rect::new(0, 0, 100, 40);
    let mut buf0 = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf0);
    let txt0 = buf_text(&buf0, area);
    assert!(txt0.contains("report_line_080"), "{txt0}");
    assert!(!txt0.contains("report_line_081"), "{txt0}");
    assert!(txt0.contains("[Expand]"), "{txt0}");

    // First click on [Expand] MUST immediately reveal 30 more lines (80 -> 110)
    let (ex, ey) = find_substring_cell(&buf0, area, "[Expand]").expect("expand pill");
    assert!(send_click(&mut st, ex + 1, ey, 100, 40).0);
    assert_eq!(
        st.fullscreen.expanded_entries.get(&1).copied(),
        Some(ToolExpandLevel::Peek { output_limit: 110 })
    );

    st.fullscreen.jump_bottom();
    let mut buf1 = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf1);
    let txt1 = buf_text(&buf1, area);
    assert!(txt1.contains("report_line_110"), "{txt1}");
    assert!(!txt1.contains("report_line_111"), "{txt1}");
    assert!(txt1.contains("[+30 more (40 left)]"), "{txt1}");

    // Second click on [+30 more (40 left)] -> 140 lines, and next pill MUST clamp to [+10 more (10 left)]!
    let (m1x, m1y) =
        find_substring_cell(&buf1, area, "[+30 more (40 left)]").expect("more 30 pill");
    st.advance_clock(600);
    assert!(send_click(&mut st, m1x + 2, m1y, 100, 40).0);
    assert_eq!(
        st.fullscreen.expanded_entries.get(&1).copied(),
        Some(ToolExpandLevel::Peek { output_limit: 140 })
    );

    st.fullscreen.jump_bottom();
    let mut buf2 = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf2);
    let txt2 = buf_text(&buf2, area);
    assert!(txt2.contains("report_line_140"), "{txt2}");
    assert!(!txt2.contains("report_line_141"), "{txt2}");
    assert!(
        txt2.contains("[+10 more (10 left)]"),
        "expected clamped [+10 more (10 left)], got:\n{txt2}"
    );

    // Third click on [+10 more (10 left)] reveals all remaining lines up to 150
    let (m2x, m2y) =
        find_substring_cell(&buf2, area, "[+10 more (10 left)]").expect("more 10 pill");
    st.advance_clock(600);
    assert!(send_click(&mut st, m2x + 2, m2y, 100, 40).0);
    st.fullscreen.jump_bottom();
    let mut buf3 = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf3);
    let txt3 = buf_text(&buf3, area);
    assert!(txt3.contains("report_line_150"), "{txt3}");
    assert!(!txt3.contains("more ("), "{txt3}");
}

#[test]
fn layout_handles_empty_and_narrow_viewports_at_an_offset() {
    let mut state = fullscreen_test_state(false);
    for (w, h) in [(0, 0), (1, 1), (11, 6), (12, 5)] {
        let area = Rect::new(2, 3, w, h);
        let mut buf = Buffer::empty(area);
        assert_eq!(
            render_fullscreen_workspace(&mut state, area, &mut buf),
            None
        );
        if w == 1 {
            assert_eq!(buf_text(&buf, area), "…");
        } else if w > 1 {
            assert!(buf_text(&buf, area).starts_with('t'));
        }
    }
}

fn populated_prompt_state(prompt_count: usize) -> TuiState {
    let mut st = fullscreen_test_state(true);
    for i in 1..=prompt_count {
        st.transcript.push(TranscriptEntry::UserMessage {
            text: format!("Prompt #{i}: 中文输入内容测试 line-{i}"),
            attachments: if i == 2 {
                vec![crate::transcript::AttachmentSummary {
                    display_path: "src/fullscreen.rs".to_owned(),
                    is_dir: false,
                    bytes: 1024,
                }]
            } else {
                Vec::new()
            },
        });
        st.transcript.push(TranscriptEntry::AssistantMarkdown {
            markdown: format!("Reply #{i}\n\n{}\n", "detail line\n".repeat(6)),
        });
    }
    st
}

#[test]
fn scrollbar_click_and_drag_scroll_transcript_smoothly() {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    let mut st = populated_prompt_state(6);
    let area = Rect::new(0, 0, 80, 22);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);

    let geom = st.fullscreen.scrollbar_geom.expect("scrollbar geometry");
    assert!(geom.is_scrollable());
    let sb_x = geom.rect.x;
    let max_scroll = geom.max_scroll;
    assert_eq!(st.fullscreen.scroll, max_scroll);
    assert!(st.fullscreen.follow_tail);

    // Click top of scrollbar track -> jumps to top (scroll == 0)
    let (changed, _) = send_click(&mut st, sb_x, geom.rect.y, 80, 22);
    assert!(changed);
    assert_eq!(st.fullscreen.scroll, 0);
    assert!(!st.fullscreen.follow_tail);

    // Re-render to sync thumb at top, then press thumb and drag down to bottom
    st.advance_clock(600);
    render_fullscreen_workspace(&mut st, area, &mut buf);
    let geom_top = st.fullscreen.scrollbar_geom.expect("top geom");
    let thumb_y = geom_top.rect.y + u16::try_from(geom_top.thumb_top).unwrap();
    let mid_y = geom_top.rect.y + geom_top.rect.height / 2;
    let bot_y = geom_top.rect.bottom().saturating_sub(1);

    st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: sb_x,
            row: thumb_y,
            modifiers: KeyModifiers::NONE,
        },
        80,
        22,
    );
    st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: sb_x,
            row: mid_y,
            modifiers: KeyModifiers::NONE,
        },
        80,
        22,
    );
    assert!(st.fullscreen.scroll > 0 && st.fullscreen.scroll < max_scroll);
    st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: sb_x,
            row: bot_y,
            modifiers: KeyModifiers::NONE,
        },
        80,
        22,
    );
    assert_eq!(st.fullscreen.scroll, max_scroll);
    assert!(st.fullscreen.follow_tail);
    st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: sb_x,
            row: bot_y,
            modifiers: KeyModifiers::NONE,
        },
        80,
        22,
    );
    assert!(!st.fullscreen.is_prompt_rail_open());
}

#[test]
fn double_click_scrollbar_opens_prompt_rail_with_hover_preview_and_click_jump() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};

    let mut st = populated_prompt_state(4);
    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);

    let geom = st.fullscreen.scrollbar_geom.expect("scrollbar");
    let sb_x = geom.rect.x;
    let initial_scroll = st.fullscreen.scroll;
    assert!(!st.wants_mouse_move());

    // Double-click track top: restores pre-click scroll and opens Prompt Rail
    send_click(&mut st, sb_x, geom.rect.y, 80, 24);
    st.advance_clock(120);
    render_fullscreen_workspace(&mut st, area, &mut buf);
    send_click(&mut st, sb_x, geom.rect.y, 80, 24);

    assert!(st.fullscreen.is_prompt_rail_open());
    assert!(st.wants_mouse_move());
    assert_eq!(st.fullscreen.scroll, initial_scroll);

    let mut buf_rail = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf_rail);
    assert_eq!(st.fullscreen.prompt_rail.entries.len(), 4);
    assert_eq!(st.fullscreen.prompt_rail.slots.len(), 4);

    // Hover over a different bar first, then hover over 2nd prompt bar -> shows preview card #2 & attachment
    let slot1 = st.fullscreen.prompt_rail.slots[0];
    let slot2 = st.fullscreen.prompt_rail.slots[1];
    let rail_x = st.fullscreen.prompt_rail.rail_rect.x + 2;
    st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Moved,
            column: rail_x,
            row: slot1.bar_y,
            modifiers: KeyModifiers::NONE,
        },
        80,
        24,
    );
    assert_eq!(st.fullscreen.prompt_rail.hovered_idx, Some(0));

    let (moved_changed, _) = st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Moved,
            column: rail_x,
            row: slot2.bar_y,
            modifiers: KeyModifiers::NONE,
        },
        80,
        24,
    );
    assert!(moved_changed);
    assert_eq!(st.fullscreen.prompt_rail.hovered_idx, Some(1));
    assert_eq!(st.fullscreen.scroll, initial_scroll);

    let mut buf_preview = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf_preview);
    let rendered = buf_text(&buf_preview, area);
    assert!(rendered.contains("#2 / 4"), "{rendered}");
    assert!(rendered.contains("Prompt #2"), "{rendered}");
    assert!(rendered.contains("src/fullscreen.rs"), "{rendered}");
    assert!(rendered.contains("▸━━━"), "{rendered}");

    // Click 1st prompt bar -> jumps transcript to prompt #1's start_line and keeps rail open
    let target_line = st.fullscreen.prompt_rail.entries[0].start_line;
    st.advance_clock(600);
    send_click(&mut st, rail_x, slot1.bar_y, 80, 24);
    assert_eq!(st.fullscreen.scroll, target_line);
    assert!(st.fullscreen.is_prompt_rail_open());

    // Esc closes the prompt rail and restores wants_mouse_move() == false
    st.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), 80, 24);
    assert!(!st.fullscreen.is_prompt_rail_open());
    assert!(!st.wants_mouse_move());
}

#[test]
fn prompt_rail_handles_scrub_overflow_wheel_empty_session_and_double_click_close() {
    use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

    // 1. Empty session (0 user prompts) shows toast instead of opening empty rail
    let mut empty_st = fullscreen_test_state(true);
    let area = Rect::new(0, 0, 80, 18);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut empty_st, area, &mut buf);
    let sb_x = empty_st.fullscreen.scrollbar_geom.expect("geom").rect.x;
    send_click(&mut empty_st, sb_x, 2, 80, 18);
    empty_st.advance_clock(100);
    send_click(&mut empty_st, sb_x, 2, 80, 18);
    assert!(!empty_st.fullscreen.is_prompt_rail_open());
    assert!(
        empty_st
            .active_copy_notice()
            .is_some_and(|m| m.contains("No user prompts"))
    );

    // 2. Many prompts (> viewport height): overflow indicators + wheel + drag scrub + double-click close
    let mut st = populated_prompt_state(24);
    render_fullscreen_workspace(&mut st, area, &mut buf);
    let sb_x = st.fullscreen.scrollbar_geom.expect("geom").rect.x;
    send_click(&mut st, sb_x, 1, 80, 18);
    st.advance_clock(100);
    render_fullscreen_workspace(&mut st, area, &mut buf);
    send_click(&mut st, sb_x, 1, 80, 18);
    assert!(st.fullscreen.is_prompt_rail_open());

    let mut buf_many = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf_many);
    assert!(st.fullscreen.prompt_rail.has_overflow_arrows);
    let rail_rect = st.fullscreen.prompt_rail.rail_rect;
    let prev_rail_scroll = st.fullscreen.prompt_rail.rail_scroll;

    // Wheel up on rail scrolls the rail itself
    let (scrolled, _) = st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: rail_rect.x + 2,
            row: rail_rect.y + 3,
            modifiers: KeyModifiers::NONE,
        },
        80,
        18,
    );
    assert!(scrolled);
    assert!(st.fullscreen.prompt_rail.rail_scroll < prev_rail_scroll);

    // Drag scrub down along rail updates hovered_idx and jumps on release
    render_fullscreen_workspace(&mut st, area, &mut buf_many);
    let s0 = st.fullscreen.prompt_rail.slots[0];
    let s2 = st.fullscreen.prompt_rail.slots[2];
    st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rail_rect.x + 2,
            row: s0.bar_y,
            modifiers: KeyModifiers::NONE,
        },
        80,
        18,
    );
    st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: rail_rect.x + 2,
            row: s2.bar_y,
            modifiers: KeyModifiers::NONE,
        },
        80,
        18,
    );
    assert_eq!(st.fullscreen.prompt_rail.hovered_idx, Some(s2.prompt_idx));
    st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: rail_rect.x + 2,
            row: s2.bar_y,
            modifiers: KeyModifiers::NONE,
        },
        80,
        18,
    );
    assert_eq!(
        st.fullscreen.scroll,
        st.fullscreen.prompt_rail.entries[s2.prompt_idx].start_line
    );

    // Double-click rail closes it
    st.advance_clock(600);
    send_click(&mut st, rail_rect.x + 2, s2.bar_y, 80, 18);
    st.advance_clock(100);
    send_click(&mut st, rail_rect.x + 2, s2.bar_y, 80, 18);
    assert!(!st.fullscreen.is_prompt_rail_open());
}

#[test]
fn prompt_rail_preview_bridge_keeps_hover_and_allows_click_jump() {
    use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};

    let mut st = populated_prompt_state(5);
    let area = Rect::new(0, 0, 80, 24);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);

    let sb_x = st.fullscreen.scrollbar_geom.expect("scrollbar").rect.x;
    send_click(&mut st, sb_x, 1, 80, 24);
    st.advance_clock(100);
    render_fullscreen_workspace(&mut st, area, &mut buf);
    send_click(&mut st, sb_x, 1, 80, 24);
    assert!(st.fullscreen.is_prompt_rail_open());

    render_fullscreen_workspace(&mut st, area, &mut buf);
    let slot2 = st.fullscreen.prompt_rail.slots[1];
    let rail_rect = st.fullscreen.prompt_rail.rail_rect;
    st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Moved,
            column: rail_rect.x + 2,
            row: slot2.bar_y,
            modifiers: KeyModifiers::NONE,
        },
        80,
        24,
    );
    assert_eq!(st.fullscreen.prompt_rail.hovered_idx, Some(1));
    render_fullscreen_workspace(&mut st, area, &mut buf);

    let preview_rect = st.fullscreen.prompt_rail.preview_rect;
    assert!(preview_rect.width > 0);
    assert!(preview_rect.right() < rail_rect.x);

    // Crossing the 1-column gap between rail and preview card preserves hover
    let gap_col = preview_rect.right();
    let card_mid_y = preview_rect.y + preview_rect.height / 2;
    let (gap_changed, _) = st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Moved,
            column: gap_col,
            row: card_mid_y,
            modifiers: KeyModifiers::NONE,
        },
        80,
        24,
    );
    assert!(!gap_changed);
    assert_eq!(st.fullscreen.prompt_rail.hovered_idx, Some(1));

    // Moving onto the preview card and clicking jumps to prompt #2
    st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Moved,
            column: preview_rect.x + 2,
            row: card_mid_y,
            modifiers: KeyModifiers::NONE,
        },
        80,
        24,
    );
    assert_eq!(st.fullscreen.prompt_rail.hovered_idx, Some(1));
    let target_line = st.fullscreen.prompt_rail.entries[1].start_line;
    send_click(&mut st, preview_rect.x + 2, card_mid_y, 80, 24);
    assert_eq!(st.fullscreen.scroll, target_line);
    assert!(st.fullscreen.is_prompt_rail_open());

    // Moving away into transcript clears hover
    let (left_changed, _) = st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Moved,
            column: 1,
            row: card_mid_y,
            modifiers: KeyModifiers::NONE,
        },
        80,
        24,
    );
    assert!(left_changed);
    assert_eq!(st.fullscreen.prompt_rail.hovered_idx, None);
}

#[test]
fn prompt_rail_overflow_arrow_clicks_preserve_rail_and_wheel_tracks_pointer() {
    use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};

    let mut st = populated_prompt_state(24);
    let area = Rect::new(0, 0, 80, 18);
    let mut buf = Buffer::empty(area);
    render_fullscreen_workspace(&mut st, area, &mut buf);

    let sb_x = st.fullscreen.scrollbar_geom.expect("scrollbar").rect.x;
    send_click(&mut st, sb_x, 1, 80, 18);
    st.advance_clock(100);
    render_fullscreen_workspace(&mut st, area, &mut buf);
    send_click(&mut st, sb_x, 1, 80, 18);
    assert!(st.fullscreen.is_prompt_rail_open());

    render_fullscreen_workspace(&mut st, area, &mut buf);
    assert!(st.fullscreen.prompt_rail.has_overflow_arrows);
    let rail_rect = st.fullscreen.prompt_rail.rail_rect;
    let pointer_row = rail_rect.y + 3; // offset 2 inside list_y..list_end

    // Wheel up keeps hovered_idx anchored under the pointer row rather than jumping to top
    let (scrolled, _) = st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: rail_rect.x + 2,
            row: pointer_row,
            modifiers: KeyModifiers::NONE,
        },
        80,
        18,
    );
    assert!(scrolled);
    assert_eq!(
        st.fullscreen.prompt_rail.hovered_idx,
        Some(st.fullscreen.prompt_rail.rail_scroll + 2)
    );

    // Click top visible bar, then quickly click the adjacent up arrow: must scroll, not close
    render_fullscreen_workspace(&mut st, area, &mut buf);
    let top_bar_row = rail_rect.y + 1;
    let scroll_before = st.fullscreen.prompt_rail.rail_scroll;
    send_click(&mut st, rail_rect.x + 2, top_bar_row, 80, 18);
    st.advance_clock(100);
    send_click(&mut st, rail_rect.x + 2, rail_rect.y, 80, 18);
    assert!(st.fullscreen.is_prompt_rail_open());
    assert!(st.fullscreen.prompt_rail.rail_scroll < scroll_before);
    let cap = st.fullscreen.prompt_rail.visible_capacity().max(1);
    let top = st.fullscreen.prompt_rail.rail_scroll;
    let bot = top
        .saturating_add(cap.saturating_sub(1))
        .min(st.fullscreen.prompt_rail.entries.len().saturating_sub(1));
    assert!(
        st.fullscreen
            .prompt_rail
            .hovered_idx
            .is_some_and(|h| h >= top && h <= bot)
    );
}

#[test]
fn prompt_rail_closes_on_overlay_mouse_disable_and_narrow_resize() {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    let mut st = populated_prompt_state(5);
    let area = Rect::new(0, 0, 80, 22);
    let mut buf = Buffer::empty(area);

    let open_rail = |st: &mut TuiState, buf: &mut Buffer| {
        render_fullscreen_workspace(st, area, buf);
        let sb_x = st.fullscreen.scrollbar_geom.expect("scrollbar").rect.x;
        st.advance_clock(600);
        send_click(st, sb_x, 1, 80, 22);
        st.advance_clock(100);
        render_fullscreen_workspace(st, area, buf);
        send_click(st, sb_x, 1, 80, 22);
        assert!(st.fullscreen.is_prompt_rail_open());
    };

    // 1. Opening an overlay closes the prompt rail
    open_rail(&mut st, &mut buf);
    st.apply_tui_event(crate::TuiEvent::OpenHelp, 80);
    assert!(!st.fullscreen.is_prompt_rail_open());
    assert!(!st.wants_mouse_move());
    st.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), 80, 22);

    // 2. Disabling mouse_scroll closes the prompt rail
    open_rail(&mut st, &mut buf);
    st.apply_tui_event(crate::TuiEvent::MouseScrollUpdated(false), 80);
    assert!(!st.fullscreen.is_prompt_rail_open());
    assert!(!st.wants_mouse_move());
    st.apply_tui_event(crate::TuiEvent::MouseScrollUpdated(true), 80);

    // 3. Narrow resize (has_sb=true, width < MIN_PANE_WIDTH_FOR_RAIL) closes rail and restores scrollbar
    open_rail(&mut st, &mut buf);
    let narrow = Rect::new(0, 0, 18, 22);
    let mut narrow_buf = Buffer::empty(narrow);
    render_fullscreen_workspace(&mut st, narrow, &mut narrow_buf);
    assert!(!st.fullscreen.is_prompt_rail_open());
    assert!(!st.wants_mouse_move());
    assert!(st.fullscreen.scrollbar_geom.is_some());

    // 4. Tiny viewport early return clears rail and scrollbar geometry
    open_rail(&mut st, &mut buf);
    let tiny = Rect::new(0, 0, 10, 5);
    let mut tiny_buf = Buffer::empty(tiny);
    render_fullscreen_workspace(&mut st, tiny, &mut tiny_buf);
    assert!(!st.fullscreen.is_prompt_rail_open());
    assert!(st.fullscreen.scrollbar_geom.is_none());
}
