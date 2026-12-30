use super::events::requires_idle_runtime;
use super::*;
use crate::overlay_auth::ProviderAuthItem;
use crate::overlay_doctor::DoctorCheckItem;
use crate::overlay_settings::SettingsSnapshot;
use crate::popup::{
    ActiveOverlay, AutocompleteKind, ModelOption, ModelPickerState, QuickSelectOverlayState,
    SessionOption, SlashCommandItem,
};
use crate::status_bar::StatusBarConfig;
use crate::transcript::TranscriptEntry;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use medal_core::ThinkingMode;
use medal_protocol::{
    AgentEvent, ApprovalDecision, PolicyMode, SessionId, StopReason, TodoItem, TokenUsage, TurnId,
    UserQuestionRequest,
};
use medal_provider::WireProtocol;

use medal_protocol::{CapabilityKind, ToolCallId};
use serde_json::json;

use crate::popup::SlashCompleterKind;
use crate::terminal::{InlineTerminal, TestSurface};
use crate::widgets::{desired_viewport_height, render_inline_viewport};

fn test_state() -> TuiState {
    let cfg = TuiConfig {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        workspace_name: "medal".to_owned(),
        workspace_path: "/tmp/medal".to_owned(),
        sandbox_enabled: true,
        read_only: false,
        use_color: true,
        initial_fullscreen: false,
        mouse_scroll: true,
        markdown_line_numbers: true,
        status_bar: StatusBarConfig::default(),
        memory_count: 1,
        builtin_command_count: 29,
        custom_command_count: 0,
    };
    let sess = TuiSessionInfo {
        session_id: SessionId::new(),
        model_id: "claude-sonnet-5-6".to_owned(),
        provider_id: "anthropic".to_owned(),
        provider_ready: true,
        api_key_status: "env:ANTHROPIC_API_KEY".to_owned(),
        protocol: WireProtocol::AnthropicMessages,
        thinking: ThinkingMode::Adaptive {
            display: medal_core::ThinkingDisplay::Summarized,
        },
        effort: Some("medium".to_owned()),
        policy_mode: PolicyMode::Standard,
        context_utilization_percent: 12,
        context_estimated_tokens: 120_000,
        context_window: 1_000_000,
        cumulative_usage: TokenUsage::default(),
        estimated_cost_usd: None,
        pricing: None,
        git_branch: Some("main".to_owned()),
    };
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
            name: "help".to_owned(),
            aliases: vec!["?".to_owned()],
            category: "Diagnostics".to_owned(),
            arg_hint: None,
            summary: "Show help".to_owned(),
            completer: SlashCompleterKind::CommandName,
        },
    ];
    let models = vec![ModelOption {
        provider_id: "anthropic".to_owned(),
        model_id: "claude-sonnet-5-6".to_owned(),
        display_name: "Claude Sonnet 5.6".to_owned(),
        protocol: WireProtocol::AnthropicMessages,
        context_window: 1_000_000,
        max_output_tokens: 128_000,
        supports_thinking: true,
        input_per_mtok: Some(3.0),
        output_per_mtok: Some(15.0),
        auth_ready: true,
        auth_tag: Some("env".to_owned()),
    }];
    TuiState::new(cfg, sess, cmds, models, 100)
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

#[test]
fn keybindings_steer_followup_approval_and_fullscreen_viewer_work_end_to_end() {
    let mut state = test_state();
    assert_ne!(state.take_pending_scrollback(), Vec::new());

    // 1. Shift+Tab 循环切换模式
    let actions = state.handle_key(
        KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
        100,
        30,
    );
    assert_eq!(
        actions,
        vec![TuiAction::SetPolicyMode(PolicyMode::AutoEdit)]
    );

    // 2. 启动 Turn 并接收思考、工具、审批，运行中 Enter 发送 Steer、Alt+Enter 排队 Follow-up
    let tid = TurnId::new();
    let cid = ToolCallId::new("c1").unwrap();
    state.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 100);
    assert!(state.needs_animation_tick());

    for c in "steer me".chars() {
        state.handle_key(key(KeyCode::Char(c)), 100, 30);
    }
    let steer_act = state.handle_key(key(KeyCode::Enter), 100, 30);
    assert_eq!(steer_act, vec![TuiAction::Steer("steer me".to_owned())]);

    for c in "next task".chars() {
        state.handle_key(key(KeyCode::Char(c)), 100, 30);
    }
    let queue_act = state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), 100, 30);
    assert_eq!(queue_act, Vec::new());
    assert_eq!(state.follow_up_queue.len(), 1);

    // 3. 审批请求队列与 edit_file Diff 预览渲染
    state.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: cid.clone(),
            tool_name: "edit_file".to_owned(),
            input: json!({
                "path": "src/lib.rs",
                "old_text": "let a = 1;",
                "new_text": "let a = 2;"
            }),
            capability: CapabilityKind::FsWrite,
            reason: "write requires confirmation".to_owned(),
        },
        100,
    );
    assert!(matches!(state.overlay, Some(ActiveOverlay::Approval(_))));

    // 4. 在 TestSurface 上无异常渲染标准尺寸与窄终端尺寸
    for (w, h) in [(120u16, 40u16), (60u16, 18u16)] {
        let mut term = InlineTerminal::new(TestSurface::new(w, h)).unwrap();
        let desired = desired_viewport_height(&state, w, h);
        term.sync_inline_frame(&[], desired, |area, buf| {
            render_inline_viewport(&state, area, h, buf)
        })
        .unwrap();
    }

    // 按 [e] 切换到 auto-edit 并批准
    let app_res = state.handle_key(key(KeyCode::Char('e')), 100, 30);
    assert_eq!(
        app_res,
        vec![TuiAction::ApprovalResponse {
            call_id: cid,
            decision: ApprovalDecision::ApproveOnce,
            switch_to_auto_edit: true,
        }]
    );

    // 5. TurnCompleted 应自动弹出 Follow-up 队列提交下一轮
    let next_actions = state.apply_agent_event(
        AgentEvent::TurnCompleted {
            turn_id: tid,
            usage: TokenUsage::default(),
            stop_reason: StopReason::EndTurn,
        },
        100,
    );
    assert_eq!(
        next_actions,
        vec![TuiAction::SubmitPrompt("next task".to_owned())]
    );
    assert!(!state.needs_animation_tick());

    // 6. Ctrl+O 进入和退出全屏 Alt-Screen 查看器（默认启用鼠标滚动/点击展开）
    assert_eq!(
        state.handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            100,
            30
        ),
        vec![TuiAction::EnterAltScreen, TuiAction::SetMouseCapture(true)]
    );
    assert!(state.is_alt_screen());
    assert_eq!(
        state.handle_key(key(KeyCode::Esc), 100, 30),
        vec![TuiAction::LeaveAltScreen]
    );
    assert!(!state.is_alt_screen());
}

#[test]
fn read_only_sandbox_blocks_mode_cycling_and_auto_edit_approval() {
    let mut state = test_state();
    state.config.read_only = true;
    let acts = state.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT), 80, 24);
    assert_eq!(acts, Vec::new());
    assert_ne!(state.take_pending_scrollback(), Vec::new());
}

#[test]
fn idle_viewport_hides_slash_hints_until_slash_and_confirms_quit() {
    let mut state = test_state();
    let _ = state.take_pending_scrollback();
    let mut term = InlineTerminal::new(TestSurface::new(100, 30)).unwrap();
    let desired = desired_viewport_height(&state, 100, 30);
    assert_eq!(desired, 3);
    term.sync_inline_frame(&[], desired, |area, buf| {
        render_inline_viewport(&state, area, 30, buf)
    })
    .unwrap();
    let idle = (0..desired)
        .map(|y| term.surface().row_text(y))
        .collect::<String>();
    assert!(!idle.contains("/help"));
    assert_eq!(idle.matches('/').count(), 0);
    state.handle_key(key(KeyCode::Char('/')), 100, 30);
    assert!(state.autocomplete.visible);
    assert!(
        state
            .autocomplete
            .items
            .iter()
            .any(|item| item.replacement == "/model")
    );
    state.handle_key(key(KeyCode::Backspace), 100, 30);

    state.handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        100,
        30,
    );
    assert!(state.ctrl_c_armed());

    term.sync_inline_frame(&[], desired, |area, buf| {
        render_inline_viewport(&state, area, 30, buf)
    })
    .unwrap();
    assert!(
        term.surface()
            .row_text(desired - 1)
            .contains("Ctrl+C again to exit"),
        "missing footer prompt: {:?}",
        term.surface().row_text(desired - 1)
    );
}

#[test]
fn overlays_clear_on_ctrl_c_and_turn_completion_and_failure_clears_queue() {
    let mut state = test_state();
    let tid = TurnId::new();
    let cid = ToolCallId::new("c1").unwrap();
    state.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 100);
    state.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: cid,
            tool_name: "shell_exec".to_owned(),
            input: json!({"command": "ls"}),
            capability: CapabilityKind::ProcessExec,
            reason: "confirm".to_owned(),
        },
        100,
    );
    assert!(matches!(state.overlay, Some(ActiveOverlay::Approval(_))));

    // Ctrl+C 在审批浮窗激活时应关闭浮窗并触发取消
    let acts = state.handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        100,
        30,
    );
    assert_eq!(acts, vec![TuiAction::Cancel]);
    assert!(state.overlay.is_none());

    // TurnCompleted（含 Failed）应清理残留审批与 Follow-up 队列
    state.follow_up_queue.push_back("queued".to_owned());
    state.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: ToolCallId::new("c2").unwrap(),
            tool_name: "shell_exec".to_owned(),
            input: json!({"command": "pwd"}),
            capability: CapabilityKind::ProcessExec,
            reason: "confirm".to_owned(),
        },
        100,
    );
    let follow = state.apply_agent_event(
        AgentEvent::TurnCompleted {
            turn_id: tid,
            usage: TokenUsage::default(),
            stop_reason: StopReason::Failed,
        },
        100,
    );
    assert_eq!(follow, Vec::new());
    assert!(state.overlay.is_none());
    assert_eq!(state.follow_up_queue, VecDeque::new());

    // Ctrl+C 也应关闭 ModelPicker 浮窗
    state.apply_tui_event(TuiEvent::OpenModelPicker, 100);
    assert!(matches!(state.overlay, Some(ActiveOverlay::ModelPicker(_))));
    let close_acts = state.handle_key(
        KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        100,
        30,
    );
    assert_eq!(close_acts, Vec::new());
    assert!(state.overlay.is_none());
}

#[test]
fn backslash_continuation_and_sync_transcript_work_cleanly() {
    let mut state = test_state();
    let _ = state.take_pending_scrollback();

    // Enter 在奇数尾随反斜杠时删掉该反斜杠并换行
    for c in "line1\\".chars() {
        state.handle_key(key(KeyCode::Char(c)), 100, 30);
    }
    assert_eq!(state.handle_key(key(KeyCode::Enter), 100, 30), Vec::new());
    for c in "line2".chars() {
        state.handle_key(key(KeyCode::Char(c)), 100, 30);
    }
    let submit = state.handle_key(key(KeyCode::Enter), 100, 30);
    assert_eq!(
        submit,
        vec![TuiAction::SubmitPrompt("line1\nline2".to_owned())]
    );

    // Shift+Enter 在双反斜杠后必须保留全部反斜杠
    for c in "path\\\\".chars() {
        state.handle_key(key(KeyCode::Char(c)), 100, 30);
    }
    state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), 100, 30);
    for c in "next".chars() {
        state.handle_key(key(KeyCode::Char(c)), 100, 30);
    }
    let submit2 = state.handle_key(key(KeyCode::Enter), 100, 30);
    assert_eq!(
        submit2,
        vec![TuiAction::SubmitPrompt("path\\\\\nnext".to_owned())]
    );

    // SyncTranscript 保留 Banner 并原地同步最新分支，不写重复 Scrollback
    state.apply_tui_event(
        TuiEvent::SyncTranscript(vec![TranscriptEntry::Notice {
            text: "synced".to_owned(),
            is_error: false,
        }]),
        100,
    );
    assert_eq!(state.take_pending_scrollback(), Vec::new());
    assert_eq!(state.transcript.entries().len(), 2);
    assert!(matches!(
        state.transcript.entries()[0],
        TranscriptEntry::Banner(_)
    ));
    assert!(matches!(
        &state.transcript.entries()[1],
        TranscriptEntry::Notice { text, .. } if text == "synced"
    ));
}

#[test]
fn shell_approval_pages_show_command_tail_and_reset_for_next_request() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let mut state = test_state();
    let tid = TurnId::new();
    for (id, input) in [
        (
            "first",
            json!({"command": format!("echo {}\necho LAST", "界".repeat(40)),
                "allow_network": true, "cwd": "src"}),
        ),
        ("second", json!({"command": "echo ok"})),
    ] {
        state.apply_agent_event(
            AgentEvent::ApprovalRequested {
                turn_id: tid,
                call_id: ToolCallId::new(id).unwrap(),
                tool_name: "shell_exec".to_owned(),
                input,
                capability: CapabilityKind::ProcessExec,
                reason: "confirm".to_owned(),
            },
            32,
        );
    }
    let render = |state: &TuiState| {
        let Some(ActiveOverlay::Approval(app)) = &state.overlay else {
            panic!("expected pending approval");
        };
        let area = Rect::new(0, 0, 32, 9);
        let mut buf = Buffer::empty(area);
        app.render(area, &mut buf, &state.theme, false);
        buf.content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>()
    };
    let first = render(&state);
    assert!(first.contains("allow_network: true"));
    assert!(first.contains("cwd: \"src\""));
    assert!(first.contains("PgUp/PgDn"));
    assert!(!first.contains("LAST"));
    assert_eq!(state.handle_key(key(KeyCode::PageDown), 32, 20), Vec::new());
    assert!(render(&state).contains("| echo LAST"));
    assert_eq!(state.handle_key(key(KeyCode::PageUp), 32, 20), Vec::new());
    assert_eq!(render(&state), first);
    state.handle_key(key(KeyCode::PageDown), 32, 20);
    state.handle_key(key(KeyCode::Char('n')), 32, 20);
    let second = render(&state);
    assert!(second.contains("allow_network: false"));
    assert!(second.contains("$ echo ok"));
}

#[test]
fn edit_and_reason_paging_and_zero_preview_height_work() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let mut state = test_state();
    let tid = TurnId::new();
    let old = "line1\nline2\nline3\nline4\nline5\nline6\n";
    let new = "line1\nline2\nchanged3\nline4\nline5\nline6\n+tail_diff_line\n";
    state.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: ToolCallId::new("c_edit_page").unwrap(),
            tool_name: "edit_file".to_owned(),
            input: json!({
                "path": "src/lib.rs",
                "old_text": old,
                "new_text": new,
            }),
            capability: CapabilityKind::FsWrite,
            reason: "write".to_owned(),
        },
        44,
    );
    let render = |state: &TuiState, h: u16| {
        let Some(ActiveOverlay::Approval(app)) = &state.overlay else {
            panic!("expected pending approval");
        };
        let area = Rect::new(0, 0, 44, h);
        let mut buf = Buffer::empty(area);
        app.render(area, &mut buf, &state.theme, false);
        buf.content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>()
    };

    let first = render(&state, 8);
    assert!(first.contains("PgUp/PgDn"));
    assert!(!first.contains("Ctrl+O to expand"));
    let mut saw_tail = false;
    for _ in 0..5 {
        state.handle_key(key(KeyCode::PageDown), 44, 20);
        let page = render(&state, 8);
        assert!(!page.contains("Ctrl+O to expand"));
        if page.contains("+tail_diff_line") {
            saw_tail = true;
            break;
        }
    }
    assert!(saw_tail, "PgDn did not reach edit diff tail");

    // 进入拒绝理由编辑后仍可按 PgUp 翻回前页；若高度仅够显示头/原因且 0 行预览则不显示分页提示
    state.handle_key(key(KeyCode::Char('r')), 44, 20);
    let before_reason_pgup = render(&state, 8);
    state.handle_key(key(KeyCode::PageUp), 44, 20);
    assert_ne!(render(&state, 8), before_reason_pgup);
    let zero_preview = render(&state, 6);
    assert!(!zero_preview.contains("PgUp/PgDn"));
}

#[test]
fn bidi_shell_escape_and_fallback_tool_paging_work() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let mut state = test_state();
    let tid = TurnId::new();
    let render = |state: &TuiState, w: u16, h: u16| {
        let Some(ActiveOverlay::Approval(app)) = &state.overlay else {
            panic!("expected pending approval");
        };
        let area = Rect::new(0, 0, w, h);
        let mut buf = Buffer::empty(area);
        app.render(area, &mut buf, &state.theme, false);
        buf.content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect::<String>()
    };

    // 含 BiDi RLO 字符的 shell_exec 在预览中被转义，不会原样透传视觉欺骗符
    state.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: ToolCallId::new("c_bidi").unwrap(),
            tool_name: "shell_exec".to_owned(),
            input: json!({
                "command": "echo \u{202e}evil",
                "cwd": "dir\u{202e}sub",
            }),
            capability: CapabilityKind::ProcessExec,
            reason: "confirm".to_owned(),
        },
        60,
    );
    let bidi_rendered = render(&state, 60, 10);
    assert!(bidi_rendered.contains("\\u{202e}"));
    assert!(!bidi_rendered.contains('\u{202e}'));

    // 非 shell / 非 edit 的通用工具大入参也支持 PgDn 翻页
    state.handle_key(key(KeyCode::Char('n')), 60, 20);
    state.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: ToolCallId::new("c_write").unwrap(),
            tool_name: "write_file".to_owned(),
            input: json!({
                "path": "a.txt",
                "a": 1,
                "b": 2,
                "c": 3,
                "d": 4,
                "e": 5,
                "tail_key": "tail_value",
            }),
            capability: CapabilityKind::FsWrite,
            reason: "write".to_owned(),
        },
        44,
    );
    let first_write = render(&state, 44, 8);
    assert!(first_write.contains("PgUp/PgDn"));
    let mut saw_write_tail = false;
    for _ in 0..5 {
        state.handle_key(key(KeyCode::PageDown), 44, 20);
        if render(&state, 44, 8).contains("tail_value") {
            saw_write_tail = true;
            break;
        }
    }
    assert!(saw_write_tail, "PgDn did not reach write_file JSON tail");
}

#[test]
fn approval_exits_alt_screen_and_ignores_ctrl_letter_shortcuts() {
    let mut state = test_state();
    let tid = TurnId::new();
    let cid = ToolCallId::new("c_alt").unwrap();

    // Alt+Screen (`Ctrl+O`) 打开后若来了审批请求，必须自动切回 Inline
    let enter_actions = state.handle_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        100,
        30,
    );
    assert_eq!(
        enter_actions,
        vec![TuiAction::EnterAltScreen, TuiAction::SetMouseCapture(true)]
    );
    assert!(state.is_alt_screen());

    let app_actions = state.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: cid.clone(),
            tool_name: "shell_exec".to_owned(),
            input: json!({"command": "ls"}),
            capability: CapabilityKind::ProcessExec,
            reason: "confirm".to_owned(),
        },
        100,
    );
    assert!(!state.is_alt_screen());
    assert!(app_actions.contains(&TuiAction::LeaveAltScreen));
    assert!(matches!(state.overlay, Some(ActiveOverlay::Approval(_))));

    // Ctrl/Alt 修饰单字母不得误触审批决策
    assert_eq!(
        state.handle_key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
            100,
            30
        ),
        Vec::new(),
    );
    assert_eq!(
        state.handle_key(
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::ALT),
            100,
            30
        ),
        Vec::new(),
    );
    assert!(matches!(state.overlay, Some(ActiveOverlay::Approval(_))));

    // 普通单字母正常拒绝关闭
    let deny = state.handle_key(key(KeyCode::Char('n')), 100, 30);
    assert_eq!(
        deny,
        vec![TuiAction::ApprovalResponse {
            call_id: cid,
            decision: ApprovalDecision::Deny {
                reason: Some("denied by user in TUI prompt".to_owned()),
            },
            switch_to_auto_edit: false,
        }]
    );
    assert!(state.overlay.is_none());

    // Help 面板同样忽略 Ctrl+Q / Ctrl+J，普通 q 可关闭
    state.apply_tui_event(TuiEvent::OpenHelp, 100);
    state.handle_key(
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL),
        100,
        30,
    );
    state.handle_key(
        KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
        100,
        30,
    );
    assert!(matches!(
        state.overlay,
        Some(ActiveOverlay::Help { scroll: 0 })
    ));
    state.handle_key(key(KeyCode::Char('q')), 100, 30);
    assert!(state.overlay.is_none());
}

#[test]
fn keyless_onboarding_setup_card_and_auth_overlay_work() {
    let mut state = test_state();
    state.session.provider_ready = false;
    state.session.api_key_status = "missing".to_owned();

    // 1. 无密钥状态下渲染底部视口与 SetupCard 不溢出，包含明确引导徽标
    state.apply_tui_event(
        TuiEvent::ShowSetupCard {
            title: "Setup Required".to_owned(),
            items: vec![("auth".to_owned(), "Run /login to configure key".to_owned())],
            hint: "Tip: type /login".to_owned(),
        },
        60,
    );
    let scrollback_text: String = state
        .take_pending_scrollback()
        .into_iter()
        .map(|l| {
            l.spans
                .into_iter()
                .map(|s| s.content.into_owned())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(scrollback_text.contains("Setup Required"));

    let mut term = InlineTerminal::new(TestSurface::new(96, 20)).unwrap();
    let desired = desired_viewport_height(&state, 96, 20);
    term.sync_inline_frame(&[], desired, |area, buf| {
        render_inline_viewport(&state, area, 20, buf)
    })
    .unwrap();
    let composer = term.surface().row_text(desired - 2);
    let footer = term.surface().row_text(desired - 1);
    assert!(composer.contains("Press Enter to connect"), "{composer}");
    assert!(footer.contains("No API key"), "{footer}");
    assert!(!footer.contains("/help"), "{footer}");
    assert!(!footer.contains("/login") && !footer.contains("/doctor"));
    assert_eq!(
        state.handle_key(key(KeyCode::Enter), 96, 20),
        vec![TuiAction::OpenAuthForProvider(None)]
    );
}

#[test]
fn auth_form_keeps_all_fields_visible_and_accepts_custom_url_and_key() {
    let mut state = test_state();
    let providers = vec![
        ProviderAuthItem {
            provider_id: "anthropic".to_owned(),
            display_name: "Anthropic".to_owned(),
            default_env_var: "ANTHROPIC_API_KEY".to_owned(),
            default_base_url: Some("https://api.anthropic.com".to_owned()),
            protocol: WireProtocol::AnthropicMessages,
            is_active: true,
            status_label: "not configured".to_owned(),
            has_saved_key: false,
            has_env_key: false,
            saved_base_url: None,
            is_custom_entry: false,
        },
        ProviderAuthItem {
            provider_id: "__custom__".to_owned(),
            display_name: "+ Custom OpenAI/Anthropic Gateway".to_owned(),
            default_env_var: "MEDAL_API_KEY".to_owned(),
            default_base_url: None,
            protocol: WireProtocol::OpenAiChat,
            is_active: false,
            status_label: "custom endpoint".to_owned(),
            has_saved_key: false,
            has_env_key: false,
            saved_base_url: None,
            is_custom_entry: true,
        },
    ];
    state.apply_tui_event(
        TuiEvent::OpenAuthOverlay {
            providers,
            focus_provider: None,
        },
        50,
    );
    assert!(matches!(state.overlay, Some(ActiveOverlay::Auth(_))));
    state.handle_key(key(KeyCode::Enter), 50, 24);
    state.handle_paste("sk-ant-api03-test-paste-1234\n");
    state.turn.turn_id = Some(TurnId::new());
    assert_eq!(state.handle_key(key(KeyCode::Enter), 50, 24), Vec::new());
    state.turn.turn_id = None;
    state.compacting = true;
    assert_eq!(state.handle_key(key(KeyCode::Enter), 50, 24), Vec::new());
    state.compacting = false;
    let save_acts = state.handle_key(key(KeyCode::Enter), 50, 24);
    assert!(matches!(
        save_acts.as_slice(),
        [TuiAction::SaveProviderAuth {
            provider_id,
            api_key: Some(k),
            is_custom: false,
            ..
        }] if provider_id == "anthropic" && k == "sk-ant-api03-test-paste-1234"
    ));

    state.handle_key(key(KeyCode::Esc), 50, 24);
    state.handle_key(key(KeyCode::Down), 50, 24);
    state.handle_key(key(KeyCode::Enter), 50, 24);
    let auth_h = desired_viewport_height(&state, 50, 24);
    let mut narrow_term = InlineTerminal::new(TestSurface::new(50, 24)).unwrap();
    narrow_term
        .sync_inline_frame(&[], auth_h, |area, buf| {
            render_inline_viewport(&state, area, 24, buf)
        })
        .unwrap();
    assert_eq!(narrow_term.surface().buffer.area.width, 50);
    assert!(narrow_term.surface().row_text(0).contains("Custom Gateway"));
    assert!(narrow_term.surface().row_text(1).contains("Base URL"));
    assert!(narrow_term.surface().row_text(2).contains("API key"));
    state.handle_paste("https://gateway.invalid/v1\n");
    state.handle_key(key(KeyCode::Tab), 50, 24);
    state.handle_paste("test-secret-value");
    narrow_term
        .sync_inline_frame(&[], auth_h, |area, buf| {
            render_inline_viewport(&state, area, 24, buf)
        })
        .unwrap();
    assert!(
        narrow_term
            .surface()
            .row_text(1)
            .contains("gateway.invalid")
    );
    assert!(narrow_term.surface().row_text(2).contains('•'));
    assert!(!narrow_term.surface().row_text(2).contains("secret"));
    let save = state.handle_key(key(KeyCode::Enter), 50, 24);
    assert!(matches!(save.as_slice(),[TuiAction::SaveProviderAuth {
            base_url:Some(url),api_key:Some(k),is_custom:true,provider_id,..
        }] if url=="https://gateway.invalid/v1" && k=="test-secret-value" && provider_id=="my-gateway"));
    state.handle_key(key(KeyCode::Esc), 50, 24);
    state.handle_key(key(KeyCode::Esc), 50, 24);
    assert!(state.overlay.is_none());
}

#[test]
fn settings_and_doctor_overlays_work() {
    use crate::overlay_doctor::DoctorSeverity;
    use medal_core::CacheTtl;

    let mut state = test_state();
    state.config.read_only = true;
    state.apply_tui_event(
        TuiEvent::OpenSettingsOverlay(SettingsSnapshot {
            model_id: "claude-sonnet-5-6".to_owned(),
            effort: "medium".to_owned(),
            policy_mode: PolicyMode::Plan,
            cache_ttl: CacheTtl::Standard,
            sandbox_enabled: true,
            sandbox_locked: true,
            read_only: true,
            load_project_memory: true,
            show_live_thinking: false,
            max_tokens: 16384,
            max_turn_steps: 32,
            base_url: None,
            has_project_config: false,
            trust_project_config: false,
            fullscreen: false,
            mouse_scroll: true,
            markdown_line_numbers: true,
            config_path: "~/.medal/config.toml".to_owned(),
            api_key_summary: "missing".to_owned(),
        }),
        80,
    );
    state.handle_key(key(KeyCode::Down), 80, 24);
    let effort_act = state.handle_key(key(KeyCode::Char(' ')), 80, 24);
    assert_eq!(
        effort_act,
        vec![TuiAction::UpdateSetting {
            key: "effort".to_owned(),
            value: "high".to_owned(),
        }]
    );
    state.handle_key(key(KeyCode::Esc), 80, 24);
    assert!(state.overlay.is_none());

    state.apply_tui_event(
        TuiEvent::OpenDoctorOverlay(vec![DoctorCheckItem {
            id: "auth_file".to_owned(),
            title: "auth store".to_owned(),
            severity: DoctorSeverity::Warn,
            summary: "permissive 0644".to_owned(),
            detail: "fix to 0600".to_owned(),
            repair_id: Some("fix_auth_permissions".to_owned()),
            repair_label: Some("Chmod 0600".to_owned()),
            safe_auto_fix: true,
        }]),
        80,
    );
    assert_eq!(
        state.handle_key(key(KeyCode::Char('f')), 80, 24),
        vec![TuiAction::RunDoctorRepair {
            repair_id: "fix_auth_permissions".to_owned(),
        }]
    );
    assert_eq!(
        state.handle_key(key(KeyCode::Char('a')), 80, 24),
        vec![TuiAction::RunDoctorRepairAll]
    );
    state.handle_key(key(KeyCode::Esc), 80, 24);
    assert!(state.overlay.is_none());
}

#[test]
fn gateway_picker_keeps_provider_for_duplicate_ids_after_refresh() {
    let mut state = test_state();
    let mut gateway = state.models[0].clone();
    gateway.provider_id = "my-gateway".to_owned();
    let expected = format!("my-gateway/{}", gateway.model_id);
    state.models.push(gateway.clone());
    let mut mp = ModelPickerState::new(state.models.clone());
    mp.discovered = Some((gateway.provider_id, [gateway.model_id].into()));
    mp.refilter();
    state.models.reverse();
    mp.refresh_models(state.models.clone());
    assert_eq!(mp.picker.filtered.len(), 1);
    state.overlay = Some(ActiveOverlay::ModelPicker(mp));
    assert_eq!(
        state.handle_key(key(KeyCode::Enter), 80, 24),
        vec![TuiAction::SwitchModel(expected)]
    );
}

#[test]
fn upgraded_model_and_session_pickers_work() {
    let mut state = test_state();
    state.models.push(ModelOption {
        provider_id: "openai".to_owned(),
        model_id: "gpt-6.3-astra".to_owned(),
        display_name: "GPT-6.3 Astra".to_owned(),
        protocol: WireProtocol::OpenAiResponses,
        context_window: 1_050_000,
        max_output_tokens: 128_000,
        supports_thinking: true,
        input_per_mtok: Some(8.0),
        output_per_mtok: Some(40.0),
        auth_ready: false,
        auth_tag: Some("no key".to_owned()),
    });

    state.apply_tui_event(TuiEvent::OpenModelPicker, 80);
    state.handle_key(key(KeyCode::Tab), 80, 24);
    let Some(ActiveOverlay::ModelPicker(ref mp)) = state.overlay else {
        panic!("expected model picker");
    };
    assert!(mp.ready_only);
    assert_eq!(mp.picker.filtered.len(), 1);
    let k_act = state.handle_key(
        KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        80,
        24,
    );
    assert_eq!(
        k_act,
        vec![TuiAction::OpenAuthForProvider(Some("anthropic".to_owned()))]
    );

    let s1 = SessionId::new();
    let s2 = SessionId::new();
    state.apply_tui_event(
        TuiEvent::OpenSessionPicker(vec![
            SessionOption {
                id: s1,
                model: "claude-sonnet-5-6".to_owned(),
                title: Some("active".to_owned()),
                workspace_root: Some("/tmp/medal".to_owned()),
                entry_count: 2,
                updated_at_ms: 20,
                is_current: true,
            },
            SessionOption {
                id: s2,
                model: "gpt-6.3-astra".to_owned(),
                title: Some("old".to_owned()),
                workspace_root: Some("/tmp/medal".to_owned()),
                entry_count: 4,
                updated_at_ms: 10,
                is_current: false,
            },
        ]),
        80,
    );
    state.handle_key(key(KeyCode::Down), 80, 24);
    state.handle_key(
        KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
        80,
        24,
    );
    state.handle_key(key(KeyCode::Char('2')), 80, 24);
    let ren_act = state.handle_key(key(KeyCode::Enter), 80, 24);
    assert_eq!(
        ren_act,
        vec![TuiAction::RenameSession {
            session_id: s2,
            title: "old2".to_owned(),
        }]
    );
    state.handle_key(
        KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
        80,
        24,
    );
    let del_act = state.handle_key(key(KeyCode::Char('y')), 80, 24);
    assert_eq!(del_act, vec![TuiAction::DeleteSession(s2)]);
}

#[test]
fn provider_enter_preserves_exact_matches_and_never_guesses_logout_target() {
    let mut state = test_state();
    for name in ["login", "logout"] {
        state.commands.push(SlashCommandItem {
            name: name.to_owned(),
            aliases: Vec::new(),
            category: "Model".to_owned(),
            arg_hint: Some("[provider]".to_owned()),
            summary: String::new(),
            completer: SlashCompleterKind::ProviderId,
        });
    }
    state.providers = vec!["myopenai".to_owned(), "openai".to_owned()];
    for (name, args, expected_top) in [
        ("login", "openai", "openai"),
        ("logout", "openai", "openai"),
        ("logout", "open", "openai"),
        ("logout", "my", "myopenai"),
        ("logout", "", "myopenai"),
    ] {
        state.handle_paste(&format!("/{name} {args}"));
        assert_eq!(
            state.autocomplete.current().unwrap().replacement,
            expected_top
        );
        assert_eq!(
            state.handle_key(key(KeyCode::Enter), 80, 24),
            vec![TuiAction::ExecuteSlash {
                name: name.to_owned(),
                args: args.to_owned()
            }]
        );
    }
}

#[test]
fn runtime_writes_require_idle_but_display_changes_do_not() {
    assert!(requires_idle_runtime(&TuiAction::RemoveProviderAuth {
        provider_id: "openai".into()
    }));
    for (key, blocked) in [
        ("cache_ttl", true),
        ("base_url", true),
        ("fullscreen", false),
    ] {
        assert_eq!(
            requires_idle_runtime(&TuiAction::UpdateSetting {
                key: key.into(),
                value: String::new()
            }),
            blocked
        );
    }
}

#[test]
fn non_tab_enter_completion_works_across_commands_and_args() {
    let mut state = test_state();
    state.commands.extend([
        SlashCommandItem {
            name: "mode".to_owned(),
            aliases: Vec::new(),
            category: "Mode".to_owned(),
            arg_hint: Some("[mode]".to_owned()),
            summary: "Switch policy mode".to_owned(),
            completer: SlashCompleterKind::PolicyMode,
        },
        SlashCommandItem {
            name: "exit".to_owned(),
            aliases: vec!["q".to_owned()],
            category: "General".to_owned(),
            arg_hint: None,
            summary: "Exit".to_owned(),
            completer: SlashCompleterKind::None,
        },
        SlashCommandItem {
            name: "review".to_owned(),
            aliases: Vec::new(),
            category: "Workflow".to_owned(),
            arg_hint: Some("[flag]".to_owned()),
            summary: "Code review".to_owned(),
            completer: SlashCompleterKind::ReviewFlag,
        },
    ]);
    state.files = FileIndex {
        files: vec!["src/lib.rs".to_owned()],
        ready: true,
    };

    // 1. Typing /mo + Enter completes `/mode ` and opens arg candidates without submitting
    for c in "/mo".chars() {
        state.handle_key(key(KeyCode::Char(c)), 80, 24);
    }
    assert!(state.autocomplete.visible);
    let step1 = state.handle_key(key(KeyCode::Enter), 80, 24);
    assert_eq!(step1, Vec::new());
    assert_eq!(state.composer.text(), "/mode ");
    assert!(state.autocomplete.visible);
    assert_eq!(state.autocomplete.kind, AutocompleteKind::SlashArg);

    // Moving with Down + Enter directly submits `/mode plan`
    state.handle_key(key(KeyCode::Down), 80, 24);
    let step2 = state.handle_key(key(KeyCode::Enter), 80, 24);
    assert_eq!(
        step2,
        vec![TuiAction::ExecuteSlash {
            name: "mode".to_owned(),
            args: "plan".to_owned(),
        }]
    );
    assert_eq!(state.composer.text(), "");

    // 2. Typing exact command `/mode` + Enter (without navigating) submits `/mode`
    for c in "/mode".chars() {
        state.handle_key(key(KeyCode::Char(c)), 80, 24);
    }
    let exact = state.handle_key(key(KeyCode::Enter), 80, 24);
    assert_eq!(
        exact,
        vec![TuiAction::ExecuteSlash {
            name: "mode".to_owned(),
            args: String::new(),
        }]
    );

    // 3. Typing `/ex` + Enter completes & submits zero-arg `/exit` immediately
    for c in "/ex".chars() {
        state.handle_key(key(KeyCode::Char(c)), 80, 24);
    }
    let zero_arg = state.handle_key(key(KeyCode::Enter), 80, 24);
    assert_eq!(
        zero_arg,
        vec![TuiAction::ExecuteSlash {
            name: "exit".to_owned(),
            args: String::new(),
        }]
    );

    // 4. Multi-step `continues_input` arg (`--base`) inserts `--base ` without submitting
    for c in "/review ".chars() {
        state.handle_key(key(KeyCode::Char(c)), 80, 24);
    }
    state.handle_key(key(KeyCode::Down), 80, 24);
    let cont = state.handle_key(key(KeyCode::Enter), 80, 24);
    assert_eq!(cont, Vec::new());
    assert_eq!(state.composer.text(), "/review --base ");
}

#[test]
fn busy_slash_commands_never_queue_for_steer_or_followup() {
    let mut state = test_state();
    state.commands.push(SlashCommandItem {
        name: "mode".to_owned(),
        aliases: Vec::new(),
        category: "Mode".to_owned(),
        arg_hint: Some("[mode]".to_owned()),
        summary: "Switch policy mode".to_owned(),
        completer: SlashCompleterKind::PolicyMode,
    });
    state.apply_agent_event(
        AgentEvent::TurnStarted {
            turn_id: TurnId::new(),
        },
        80,
    );
    for c in "/mode plan".chars() {
        state.handle_key(key(KeyCode::Char(c)), 80, 24);
    }
    let busy_alt = state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), 80, 24);
    assert_eq!(
        busy_alt,
        vec![TuiAction::ExecuteSlash {
            name: "mode".to_owned(),
            args: "plan".to_owned(),
        }]
    );
    assert_eq!(state.follow_up_queue.len(), 0);
    assert_eq!(state.steer_sent_count, 0);

    for c in "/mode".chars() {
        state.handle_key(key(KeyCode::Char(c)), 80, 24);
    }
    let busy_enter = state.handle_key(key(KeyCode::Enter), 80, 24);
    assert_eq!(
        busy_enter,
        vec![TuiAction::ExecuteSlash {
            name: "mode".to_owned(),
            args: String::new(),
        }]
    );
    assert_eq!(state.steer_sent_count, 0);

    // Normal prompt while busy STILL goes to Steer / follow_up_queue
    for c in "adjust".chars() {
        state.handle_key(key(KeyCode::Char(c)), 80, 24);
    }
    let steer = state.handle_key(key(KeyCode::Enter), 80, 24);
    assert_eq!(steer, vec![TuiAction::Steer("adjust".to_owned())]);
}

#[test]
fn quick_select_fullscreen_mouse_ctrl_o_and_approval_preserve_mode() {
    use crate::popup::QuickSelectItem;
    use crossterm::event::{MouseEvent, MouseEventKind};

    let mut state = test_state();
    let _ = state.take_pending_scrollback();

    // 1. QuickSelect applies unlocked item and blocks locked item
    state.apply_tui_event(
        TuiEvent::OpenQuickSelect(QuickSelectOverlayState::new(
            "Policy Mode",
            "mode",
            vec![
                QuickSelectItem {
                    value: "standard".to_owned(),
                    label: "standard".to_owned(),
                    description: "locked demo".to_owned(),
                    is_active: false,
                    locked: true,
                },
                QuickSelectItem {
                    value: "plan".to_owned(),
                    label: "plan".to_owned(),
                    description: "allowed".to_owned(),
                    is_active: true,
                    locked: false,
                },
            ],
        )),
        80,
    );
    state.handle_key(key(KeyCode::Up), 80, 24);
    let locked_acts = state.handle_key(key(KeyCode::Enter), 80, 24);
    assert_eq!(locked_acts, Vec::new());
    assert!(matches!(state.overlay, Some(ActiveOverlay::QuickSelect(_))));
    assert_ne!(state.take_pending_scrollback(), Vec::new());
    state.handle_key(key(KeyCode::Esc), 80, 24);
    assert!(state.overlay.is_none());

    // 2. Fullscreen entry, mouse scroll, Ctrl+O roundtrip back to Fullscreen, approval stays in Fullscreen
    let enter_fs = state.enter_fullscreen();
    assert_eq!(
        enter_fs,
        vec![TuiAction::EnterFullscreen {
            mouse_capture: true
        }]
    );
    assert!(state.is_fullscreen());
    state.fullscreen.last_total_lines = 40;
    state.fullscreen.last_pane_height = 10;
    assert!(state.handle_mouse(
        MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 10,
            row: 5,
            modifiers: KeyModifiers::NONE,
        },
        80,
        24,
    ));
    assert!(!state.fullscreen.follow_tail);

    // Ctrl+O from Fullscreen stays in alt-screen and keeps mouse capture enabled; 'm' toggles it
    let ctrl_o = state.handle_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        80,
        24,
    );
    assert_eq!(ctrl_o, Vec::new());
    assert!(state.is_fullscreen_transcript());
    assert!(state.viewer.mouse_capture);
    assert_eq!(
        state.handle_key(key(KeyCode::Char('m')), 80, 24),
        vec![TuiAction::SetMouseCapture(false)]
    );
    assert!(!state.viewer.mouse_capture);

    let exit_o = state.handle_key(key(KeyCode::Esc), 80, 24);
    assert_eq!(exit_o, vec![TuiAction::SetMouseCapture(true)]);
    assert!(state.is_fullscreen());

    // ApprovalRequested keeps ScreenMode::Fullscreen intact
    let app_acts = state.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("c_fs").unwrap(),
            tool_name: "shell_exec".to_owned(),
            input: json!({"command": "ls"}),
            capability: CapabilityKind::ProcessExec,
            reason: "confirm".to_owned(),
        },
        80,
    );
    assert!(state.is_fullscreen());
    assert_eq!(app_acts, Vec::new());
    assert!(matches!(state.overlay, Some(ActiveOverlay::Approval(_))));

    // Incremental entry added in Fullscreen flushes to Inline scrollback ONLY upon leave_fullscreen
    state.transcript.push(TranscriptEntry::Notice {
        text: "added while fullscreen".to_owned(),
        is_error: false,
    });
    let leave_fs = state.leave_fullscreen(80);
    assert_eq!(leave_fs, vec![TuiAction::LeaveFullscreen]);
    assert!(!state.is_fullscreen());
    let flushed = state.take_pending_scrollback();
    let text: String = flushed
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
        .collect();
    assert!(text.contains("added while fullscreen"));
}

#[test]
fn non_navigated_trailing_space_slash_submits_empty_or_exact_args() {
    let mut state = test_state();
    state.commands.extend([
        SlashCommandItem {
            name: "export".to_owned(),
            aliases: Vec::new(),
            category: "Session".to_owned(),
            arg_hint: Some("[path]".to_owned()),
            summary: "Export session".to_owned(),
            completer: SlashCompleterKind::FilePath,
        },
        SlashCommandItem {
            name: "mode".to_owned(),
            aliases: Vec::new(),
            category: "Mode".to_owned(),
            arg_hint: Some("[mode]".to_owned()),
            summary: "Switch policy mode".to_owned(),
            completer: SlashCompleterKind::PolicyMode,
        },
        SlashCommandItem {
            name: "diff".to_owned(),
            aliases: Vec::new(),
            category: "Git".to_owned(),
            arg_hint: Some("[target]".to_owned()),
            summary: "Show git diff".to_owned(),
            completer: SlashCompleterKind::None,
        },
    ]);
    state.files = FileIndex {
        files: vec!["Cargo.toml".to_owned()],
        ready: true,
    };

    for (typed, expected_cmd, expected_args) in [
        ("/export ", "export", ""),
        ("/mode ", "mode", ""),
        ("/diff main", "diff", "main"),
    ] {
        for c in typed.chars() {
            state.handle_key(key(KeyCode::Char(c)), 80, 24);
        }
        let acts = state.handle_key(key(KeyCode::Enter), 80, 24);
        assert_eq!(
            acts,
            vec![TuiAction::ExecuteSlash {
                name: expected_cmd.to_owned(),
                args: expected_args.to_owned(),
            }]
        );
    }
}

#[test]
fn ctrl_o_from_inline_keeps_concurrent_scrollback_events() {
    let mut state = test_state();
    let _ = state.take_pending_scrollback();
    assert_eq!(
        state.handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            80,
            24
        ),
        vec![TuiAction::EnterAltScreen, TuiAction::SetMouseCapture(true)]
    );
    assert!(state.is_fullscreen_transcript());
    assert!(state.emits_inline_scrollback());

    let tid = TurnId::new();
    state.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 80);
    state.apply_agent_event(
        AgentEvent::ModelTextDelta {
            turn_id: tid,
            delta: "First block.\n\nSecond part".to_owned(),
        },
        80,
    );
    state.apply_tui_event(
        TuiEvent::Notice {
            text: "concurrent notice".to_owned(),
            is_error: false,
        },
        80,
    );
    let text: String = state
        .take_pending_scrollback()
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
        .collect();
    assert!(text.contains("First block."));
    assert!(text.contains("concurrent notice"));
}

#[test]
fn quick_select_scrolls_selected_item_into_view_on_short_height() {
    use crate::popup::QuickSelectItem;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let items: Vec<QuickSelectItem> = (0..12)
        .map(|i| QuickSelectItem {
            value: format!("item-{i}"),
            label: format!("option-{i:02}"),
            description: format!("desc {i}"),
            is_active: i == 0,
            locked: false,
        })
        .collect();
    let mut state = test_state();
    state.apply_tui_event(
        TuiEvent::OpenQuickSelect(QuickSelectOverlayState::new("Items", "mode", items)),
        60,
    );
    for _ in 0..9 {
        state.handle_key(key(KeyCode::Down), 60, 12);
    }
    let Some(ActiveOverlay::QuickSelect(ref qs)) = state.overlay else {
        panic!("expected QuickSelect overlay");
    };
    assert_eq!(qs.selected, 9);
    let area = Rect::new(0, 0, 50, 6);
    let mut buf = Buffer::empty(area);
    qs.render(area, &mut buf, &state.theme);
    let rendered: String = (0..area.height)
        .map(|y| {
            (0..area.width)
                .filter_map(|x| buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("option-09"), "{rendered}");
}

#[test]
fn approval_interrupting_overlay_arms_hotkeys_after_grace_ticks() {
    use crate::ProviderAuthItem;

    let mut state = test_state();
    state.apply_tui_event(
        TuiEvent::OpenAuthOverlay {
            providers: vec![ProviderAuthItem {
                provider_id: "anthropic".to_owned(),
                display_name: "Anthropic".to_owned(),
                default_env_var: "ANTHROPIC_API_KEY".to_owned(),
                default_base_url: None,
                protocol: WireProtocol::AnthropicMessages,
                is_active: true,
                status_label: "not configured".to_owned(),
                has_saved_key: false,
                has_env_key: false,
                saved_base_url: None,
                is_custom_entry: false,
            }],
            focus_provider: None,
        },
        80,
    );
    let cid = ToolCallId::new("c_guard").unwrap();
    state.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: TurnId::new(),
            call_id: cid.clone(),
            tool_name: "shell_exec".to_owned(),
            input: json!({"command": "echo hi"}),
            capability: CapabilityKind::ProcessExec,
            reason: "confirm".to_owned(),
        },
        80,
    );
    let Some(ActiveOverlay::Approval(ref app)) = state.overlay else {
        panic!("expected Approval overlay");
    };
    assert_eq!(app.selected, 3);
    let armed_after = app.hotkeys_armed_after_tick;
    assert!(armed_after > state.tick_count);

    for code in [
        KeyCode::Char('y'),
        KeyCode::Char('s'),
        KeyCode::Char('e'),
        KeyCode::Enter,
    ] {
        assert_eq!(state.handle_key(key(code), 80, 24), Vec::new());
        assert!(matches!(state.overlay, Some(ActiveOverlay::Approval(_))));
    }

    while state.tick_count < armed_after {
        state.tick();
    }
    let approved = state.handle_key(key(KeyCode::Char('y')), 80, 24);
    assert_eq!(
        approved,
        vec![TuiAction::ApprovalResponse {
            call_id: cid,
            decision: ApprovalDecision::ApproveOnce,
            switch_to_auto_edit: false,
        }]
    );
}

#[test]
fn backslash_and_idle_alt_enter_support_multiline_slash_input() {
    let mut state = test_state();
    for c in "/echo foo\\".chars() {
        state.handle_key(key(KeyCode::Char(c)), 80, 24);
    }
    assert_eq!(state.handle_key(key(KeyCode::Enter), 80, 24), Vec::new());
    for c in "bar".chars() {
        state.handle_key(key(KeyCode::Char(c)), 80, 24);
    }
    assert_eq!(state.composer.text(), "/echo foo\nbar");

    assert_eq!(
        state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT), 80, 24),
        Vec::new()
    );
    for c in "baz".chars() {
        state.handle_key(key(KeyCode::Char(c)), 80, 24);
    }
    assert_eq!(state.composer.text(), "/echo foo\nbar\nbaz");

    let submitted = state.handle_key(key(KeyCode::Enter), 80, 24);
    assert_eq!(
        submitted,
        vec![TuiAction::ExecuteSlash {
            name: "echo".to_owned(),
            args: "foo\nbar\nbaz".to_owned(),
        }]
    );
}

#[test]
fn model_picker_and_settings_strip_long_vendor_prefix_but_preserve_switch_action() {
    use medal_core::CacheTtl;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let mut state = test_state();
    state.models = vec![ModelOption {
        provider_id: "openrouter".to_owned(),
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
    }];
    state.apply_tui_event(TuiEvent::OpenModelPicker, 46);
    let h = desired_viewport_height(&state, 46, 20);
    let area = Rect::new(0, 0, 46, h);
    let mut buf = Buffer::empty(area);
    render_inline_viewport(&state, area, 20, &mut buf);
    let rendered: String = (0..h)
        .map(|y| {
            (0..46)
                .filter_map(|x| buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("deepseek-v4.1-flash"), "{rendered}");
    assert!(!rendered.contains("workbuddy-ai/"), "{rendered}");

    let switch_act = state.handle_key(key(KeyCode::Enter), 46, 20);
    assert_eq!(
        switch_act,
        vec![TuiAction::SwitchModel(
            "openrouter/workbuddy-ai/deepseek-v4.1-flash".to_owned()
        )]
    );

    state.apply_tui_event(
        TuiEvent::OpenSettingsOverlay(SettingsSnapshot {
            model_id: "workbuddy-ai/deepseek-v4.1-flash".to_owned(),
            effort: "medium".to_owned(),
            policy_mode: PolicyMode::Standard,
            cache_ttl: CacheTtl::Standard,
            sandbox_enabled: true,
            sandbox_locked: false,
            read_only: false,
            load_project_memory: true,
            show_live_thinking: false,
            max_tokens: 16384,
            max_turn_steps: 32,
            base_url: None,
            has_project_config: false,
            trust_project_config: false,
            fullscreen: false,
            mouse_scroll: true,
            markdown_line_numbers: true,
            config_path: "~/.medal/config.toml".to_owned(),
            api_key_summary: "configured".to_owned(),
        }),
        50,
    );
    let sh = desired_viewport_height(&state, 50, 20);
    let s_area = Rect::new(0, 0, 50, sh);
    let mut s_buf = Buffer::empty(s_area);
    render_inline_viewport(&state, s_area, 20, &mut s_buf);
    let s_rendered: String = (0..sh)
        .map(|y| {
            (0..50)
                .filter_map(|x| s_buf.cell((x, y)).map(ratatui::buffer::Cell::symbol))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(s_rendered.contains("deepseek-v4.1-flash ▸"), "{s_rendered}");
    assert!(!s_rendered.contains("workbuddy-ai/"), "{s_rendered}");
}

#[test]
fn user_question_overlay_and_todo_strip_render_and_dispatch() {
    let mut st = test_state();
    let tid = TurnId::new();
    let cid = ToolCallId::new("ask_1").unwrap();

    st.apply_agent_event(
        AgentEvent::TodoListUpdated {
            items: vec![
                TodoItem {
                    id: "1".to_owned(),
                    content: "Inspect files".to_owned(),
                    status: medal_protocol::TodoStatus::Completed,
                },
                TodoItem {
                    id: "2".to_owned(),
                    content: "Implement feature".to_owned(),
                    status: medal_protocol::TodoStatus::InProgress,
                },
            ],
        },
        80,
    );
    let h_active = desired_viewport_height(&st, 80, 24);
    let area = ratatui::layout::Rect::new(0, 0, 80, h_active);
    let mut buf = ratatui::buffer::Buffer::empty(area);
    let _ = render_inline_viewport(&st, area, 24, &mut buf);
    let rendered: String = buf
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(rendered.contains("Tasks 1/2"), "{rendered}");
    assert!(rendered.contains("Implement feature"), "{rendered}");

    st.apply_agent_event(
        AgentEvent::UserQuestionRequested {
            turn_id: tid,
            call_id: cid.clone(),
            request: UserQuestionRequest {
                question: "Use SQLite?".to_owned(),
                options: vec![medal_protocol::UserQuestionOption {
                    label: "Yes".to_owned(),
                    description: None,
                }],
                multi_select: false,
                allow_freeform: true,
            },
        },
        80,
    );
    assert!(matches!(st.overlay, Some(ActiveOverlay::UserQuestion(_))));
    let acts = st.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), 80, 24);
    assert_eq!(acts.len(), 1);
    assert!(matches!(
        &acts[0],
        TuiAction::AnswerUserQuestion { call_id, response }
            if call_id == &cid && response.selected_options == vec!["Yes"]
    ));
    assert!(st.overlay.is_none());
}

#[test]
fn shell_approval_uses_scoped_pattern_and_blocks_session_for_compound_commands() {
    let mut st = test_state();
    let tid = TurnId::new();
    let simple_id = ToolCallId::new("call_simple_shell").unwrap();
    st.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: simple_id.clone(),
            tool_name: "shell_exec".to_owned(),
            input: json!({"command": "pytest -q tests/"}),
            capability: CapabilityKind::ProcessExec,
            reason: "run tests".to_owned(),
        },
        100,
    );
    let acts = st.handle_key(
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
        100,
        24,
    );
    assert_eq!(
        acts,
        vec![TuiAction::ApprovalResponse {
            call_id: simple_id,
            decision: ApprovalDecision::ApprovePatternForSession {
                pattern: "pytest *".to_owned(),
            },
            switch_to_auto_edit: false,
        }]
    );

    let compound_id = ToolCallId::new("call_compound_shell").unwrap();
    st.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: compound_id,
            tool_name: "shell_exec".to_owned(),
            input: json!({"command": "pytest && echo done"}),
            capability: CapabilityKind::ProcessExec,
            reason: "compound".to_owned(),
        },
        100,
    );
    let blocked = st.handle_key(
        KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
        100,
        24,
    );
    assert_eq!(blocked, [] as [TuiAction; 0]);
    assert!(matches!(st.overlay, Some(ActiveOverlay::Approval(_))));
}

#[test]
fn streaming_tool_call_delta_progress_ring_and_phase_status_strip_work() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let mut st = test_state();
    let tid = TurnId::new();
    let cid = ToolCallId::new("call_stream_1").unwrap();
    st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 80);
    assert_eq!(st.turn.phase(st.turn_pending), TurnPhase::Connecting);

    st.apply_agent_event(
        AgentEvent::ModelThinkingDelta {
            turn_id: tid,
            delta: "planning step".to_owned(),
        },
        80,
    );
    assert_eq!(st.turn.phase(st.turn_pending), TurnPhase::Thinking);

    st.apply_agent_event(
        AgentEvent::ModelToolCallDelta {
            turn_id: tid,
            call_id: cid.clone(),
            name: Some("edit_file".to_owned()),
            args_delta: r#"{"path":"crates/medal-tui/src/state.rs","old_text":"a"}"#.to_owned(),
        },
        80,
    );
    assert_eq!(st.turn.phase(st.turn_pending), TurnPhase::PreparingTool);
    assert_eq!(st.turn.streaming_tool_calls.len(), 1);
    assert_eq!(
        st.turn.streaming_tool_calls[0].display_header(),
        "Edit(crates/medal-tui/src/state.rs)"
    );

    let area = Rect::new(0, 0, 80, 10);
    let mut buf = Buffer::empty(area);
    render_inline_viewport(&st, area, 24, &mut buf);
    let preparing_text: String = buf
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(
        preparing_text.contains("Preparing Edit(crates/medal-tui/src/state.rs)"),
        "{preparing_text}"
    );

    // ToolStarted 接管并清理 streaming_tool_calls，ToolProgress 维护多行环形缓冲
    st.apply_agent_event(
        AgentEvent::ToolStarted {
            turn_id: tid,
            call_id: cid.clone(),
            tool_name: "shell_exec".to_owned(),
            input: Some(json!({"command": "cargo test"})),
        },
        80,
    );
    assert!(st.turn.streaming_tool_calls.is_empty());
    assert_eq!(st.turn.phase(st.turn_pending), TurnPhase::RunningTools);

    for i in 1..=5 {
        st.apply_agent_event(
            AgentEvent::ToolProgress {
                turn_id: tid,
                call_id: cid.clone(),
                message: format!("progress line {i}"),
            },
            80,
        );
    }
    assert_eq!(st.turn.active_tools[0].progress_lines.len(), 5);
    assert_eq!(st.turn.active_tools[0].total_progress_lines, 5);

    let mut run_buf = Buffer::empty(area);
    render_inline_viewport(&st, area, 24, &mut run_buf);
    let run_text: String = run_buf
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(run_text.contains("progress line 5"), "{run_text}");
    assert!(run_text.contains("+2 earlier line(s)"), "{run_text}");
}

#[test]
fn approval_mouse_click_and_scroll_dispatch_decision_cleanly() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let mut st = test_state();
    let cid = ToolCallId::new("c_mouse_app").unwrap();
    st.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: TurnId::new(),
            call_id: cid.clone(),
            tool_name: "shell_exec".to_owned(),
            input: json!({"command": "echo line1\necho line2\necho line3"}),
            capability: CapabilityKind::ProcessExec,
            reason: "confirm".to_owned(),
        },
        80,
    );
    if let Some(ActiveOverlay::Approval(app)) = &st.overlay {
        let area = Rect::new(0, 0, 72, 13);
        let mut buf = Buffer::empty(area);
        app.render(area, &mut buf, &st.theme, false);
    }
    // Inline 模式下忽略鼠标点击（避免相对坐标误点审批）
    let (inline_changed, inline_acts) = st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 6,
            row: 8,
            modifiers: KeyModifiers::NONE,
        },
        72,
        24,
    );
    assert!(!inline_changed);
    assert_eq!(inline_acts, [] as [TuiAction; 0]);
    assert!(st.overlay.is_some());

    // Fullscreen + mouse_scroll_enabled 下点击选项正常触发审批决策
    st.screen_mode = ScreenMode::Fullscreen;
    let (changed, acts) = st.handle_mouse_with_actions(
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 6,
            row: 8,
            modifiers: KeyModifiers::NONE,
        },
        72,
        24,
    );
    assert!(changed);
    assert_eq!(
        acts,
        vec![TuiAction::ApprovalResponse {
            call_id: cid,
            decision: ApprovalDecision::ApproveOnce,
            switch_to_auto_edit: false,
        }]
    );
    assert!(st.overlay.is_none());
}

#[test]
fn round1_review_regressions_clock_json_hint_and_mouse_restore() {
    // 1. advance_clock 在大跨度休眠 delta_ms 下 O(1) 完成且不挂死
    let mut st = test_state();
    assert!(st.advance_clock(86_400_000));
    assert_eq!(st.tick_count, 1_080_000);
    assert_eq!(st.elapsed_ms, 86_400_000);

    // 2. partial JSON 跳过值内转义的 \"path\"，并在引号闭合后继续补全截断提示
    let mut call = StreamingToolCallState::new("c1".to_owned(), "edit_file".to_owned(), 0);
    call.append_args(
            r#"{"old_text":"update \"path\" here","new_text":"not a path","path":"crates/medal-tui/src/"#,
        );
    assert_eq!(call.preview_hint.as_deref(), Some("crates/medal-tui/src/"));
    call.append_args(r#"state.rs"}"#);
    assert_eq!(
        call.preview_hint.as_deref(),
        Some("crates/medal-tui/src/state.rs")
    );

    // 3. mouse_scroll_enabled=false 时在 Ctrl+O 中按 m 开启鼠标，若被审批打断回 /fullscreen 必须发 SetMouseCapture(false)
    st.mouse_scroll_enabled = false;
    st.screen_mode = ScreenMode::Fullscreen;
    st.handle_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        80,
        24,
    );
    assert_eq!(
        st.handle_key(key(KeyCode::Char('m')), 80, 24),
        vec![TuiAction::SetMouseCapture(true)]
    );
    let acts = st.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("c_m").unwrap(),
            tool_name: "shell_exec".to_owned(),
            input: json!({"command": "ls"}),
            capability: CapabilityKind::ProcessExec,
            reason: "confirm".to_owned(),
        },
        80,
    );
    assert_eq!(acts, vec![TuiAction::SetMouseCapture(false)]);
    assert!(st.is_fullscreen());
}

#[test]
fn denied_or_blocked_tool_clears_streaming_call_and_preserves_markdown_order() {
    let mut st = test_state();
    let tid = TurnId::new();
    let cid = ToolCallId::new("call_denied").unwrap();
    st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 80);
    st.apply_agent_event(
        AgentEvent::ModelTextDelta {
            turn_id: tid,
            delta: "Before tool.".to_owned(),
        },
        80,
    );
    st.apply_agent_event(
        AgentEvent::ModelToolCallDelta {
            turn_id: tid,
            call_id: cid.clone(),
            name: Some("shell_exec".to_owned()),
            args_delta: r#"{"command":"rm -rf tmp"}"#.to_owned(),
        },
        80,
    );
    assert_eq!(st.turn.phase(st.turn_pending), TurnPhase::PreparingTool);

    // 审批弹窗弹出即应落盘前文并清理流式 Preparing 状态
    st.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: cid.clone(),
            tool_name: "shell_exec".to_owned(),
            input: json!({"command": "rm -rf tmp"}),
            capability: CapabilityKind::ProcessExec,
            reason: "confirm".to_owned(),
        },
        80,
    );
    assert!(st.turn.streaming_tool_calls.is_empty());

    // 未经 ToolStarted 直接 ToolFinished（如策略拒绝或非法 JSON）也必须保持干净且顺序正确
    let cid2 = ToolCallId::new("call_blocked").unwrap();
    st.apply_agent_event(
        AgentEvent::ModelTextDelta {
            turn_id: tid,
            delta: "Second step text.".to_owned(),
        },
        80,
    );
    st.apply_agent_event(
        AgentEvent::ModelToolCallDelta {
            turn_id: tid,
            call_id: cid2.clone(),
            name: Some("unknown_tool".to_owned()),
            args_delta: "{bad".to_owned(),
        },
        80,
    );
    st.apply_agent_event(
        AgentEvent::ToolFinished {
            turn_id: tid,
            call_id: cid2,
            tool_name: "unknown_tool".to_owned(),
            is_error: true,
            output_preview: "unknown tool".to_owned(),
            output: Some("unknown tool".to_owned()),
        },
        80,
    );
    assert!(st.turn.streaming_tool_calls.is_empty());
    assert_eq!(st.turn.phase(st.turn_pending), TurnPhase::Connecting);
    // 后续步骤文本不得拼接到工具之前的 Markdown 中
    st.apply_agent_event(
        AgentEvent::ModelTextDelta {
            turn_id: tid,
            delta: "After block.".to_owned(),
        },
        80,
    );
    assert_eq!(st.turn.markdown.full_markdown(), "After block.");
}
