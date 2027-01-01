use super::events::requires_idle_runtime;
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
use medal_protocol::WireProtocol;
use medal_protocol::{
    AgentEvent, ApprovalDecision, EntryId, PolicyMode, SessionId, StopReason, TodoItem, TokenUsage,
    TurnId, UserQuestionRequest,
};
use medal_protocol::{CapabilityKind, ToolCallId};
use serde_json::json;

use super::*;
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
            options: medal_protocol::ApprovalOptions::default(),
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
fn idle_viewport_hints_at_commands_and_confirms_quit() {
    let mut state = test_state();
    let _ = state.take_pending_scrollback();
    let mut term = InlineTerminal::new(TestSurface::new(100, 30)).unwrap();
    let desired = desired_viewport_height(&state, 100, 30);
    assert_eq!(desired, 4);
    term.sync_inline_frame(&[], desired, |area, buf| {
        render_inline_viewport(&state, area, 30, buf)
    })
    .unwrap();
    let idle = (0..desired)
        .map(|y| term.surface().row_text(y))
        .collect::<String>();
    assert!(!idle.contains("/help"));
    assert!(idle.contains("/ for commands"));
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
            options: medal_protocol::ApprovalOptions::default(),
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
            options: medal_protocol::ApprovalOptions::default(),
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
                options: medal_protocol::ApprovalOptions::default(),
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
    assert!(first.contains("+ Net") && first.contains("1/2"));
    assert!(first.contains("Folder  \"src\""));
    assert!(first.contains("PgUp/PgDn"));
    assert!(!first.contains("LAST"));
    assert_eq!(state.handle_key(key(KeyCode::PageDown), 32, 20), Vec::new());
    assert!(render(&state).contains("| echo LAST"));
    assert_eq!(state.handle_key(key(KeyCode::PageUp), 32, 20), Vec::new());
    assert_eq!(render(&state), first);
    state.handle_key(key(KeyCode::PageDown), 32, 20);
    state.handle_key(key(KeyCode::Char('n')), 32, 20);
    let second = render(&state);
    assert!(second.contains("No net"));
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
            options: medal_protocol::ApprovalOptions::default(),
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
    assert!(render(&state, 6).contains("PgUp/PgDn"));
    let zero_preview = render(&state, 2);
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
            options: medal_protocol::ApprovalOptions::default(),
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
            options: medal_protocol::ApprovalOptions::default(),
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
fn approval_ignores_ctrl_letter_shortcuts_and_ctrl_o_stays_inline() {
    let mut state = test_state();
    let tid = TurnId::new();
    let cid = ToolCallId::new("c_alt").unwrap();

    // 已移除 Ctrl+O 全屏检查器，按 Ctrl+O 不会切换 Alt-Screen
    let ctrl_o_actions = state.handle_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        100,
        30,
    );
    assert_eq!(ctrl_o_actions, Vec::new());
    assert!(!state.is_alt_screen());

    let app_actions = state.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: cid.clone(),
            tool_name: "shell_exec".to_owned(),
            input: json!({"command": "ls"}),
            capability: CapabilityKind::ProcessExec,
            reason: "confirm".to_owned(),
            options: medal_protocol::ApprovalOptions::default(),
        },
        100,
    );
    assert!(!state.is_alt_screen());
    assert_eq!(app_actions, [] as [TuiAction; 0]);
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
    let composer = term.surface().row_text(desired - 3);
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
            approver: "human".into(),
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
            theme_preset: crate::theme::ThemePreset::Auto,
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
    {
        let Some(ActiveOverlay::ModelPicker(ref mp)) = state.overlay else {
            panic!("expected model picker");
        };
        assert!(mp.ready_only);
        assert_eq!(mp.picker.filtered.len(), 1);
        assert_eq!(mp.picker.selected_item().unwrap().provider_id, "anthropic");
    }
    // Pressing Tab must not expose unauthenticated models in /model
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

    // 2. Fullscreen entry, mouse scroll, approval stays in Fullscreen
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

    // Ctrl+O no longer switches into alt-screen viewer
    assert_eq!(
        state.handle_key(
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            80,
            24,
        ),
        Vec::new()
    );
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
            options: medal_protocol::ApprovalOptions::default(),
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
            options: medal_protocol::ApprovalOptions::default(),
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
            approver: "human".into(),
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
            theme_preset: crate::theme::ThemePreset::Auto,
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
    let simple_input = json!({"command": "pytest -q tests/"});
    st.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: simple_id.clone(),
            tool_name: "shell_exec".to_owned(),
            options: medal_core::compute_approval_options("shell_exec", &simple_input, false),
            input: simple_input,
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
    let compound_input = json!({"command": "pytest && echo done"});
    st.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: compound_id,
            tool_name: "shell_exec".to_owned(),
            options: medal_core::compute_approval_options("shell_exec", &compound_input, false),
            input: compound_input,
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

    // TUI 严格服从 Core 计算的 ApprovalOptions（即使是非 Shell 工具且未设置本地 read_only）
    let mut st2 = test_state();
    let custom_id = ToolCallId::new("call_core_opts").unwrap();
    st2.apply_agent_event(
        AgentEvent::ApprovalRequested {
            turn_id: tid,
            call_id: custom_id.clone(),
            tool_name: "write_file".to_owned(),
            input: json!({"path": "a.txt", "content": "hi"}),
            capability: CapabilityKind::FsWrite,
            reason: "locked by core".to_owned(),
            options: medal_protocol::ApprovalOptions {
                session_decision: None,
                session_scope: None,
                allow_auto_edit: false,
            },
        },
        100,
    );
    assert_eq!(
        st2.handle_key(
            KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE),
            100,
            24
        ),
        [] as [TuiAction; 0]
    );
    assert_eq!(
        st2.handle_key(
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
            100,
            24
        ),
        [] as [TuiAction; 0]
    );
    let once = st2.handle_key(
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
        100,
        24,
    );
    assert_eq!(
        once,
        vec![TuiAction::ApprovalResponse {
            call_id: custom_id,
            decision: ApprovalDecision::ApproveOnce,
            switch_to_auto_edit: false,
        }]
    );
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
    assert_eq!(st.turn.streaming_tool_calls.len(), 0);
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
            options: medal_protocol::ApprovalOptions::default(),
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
            options: medal_protocol::ApprovalOptions::default(),
        },
        80,
    );
    assert_eq!(st.turn.streaming_tool_calls.len(), 0);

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
            spill_path: None,
            original_output_bytes: None,
        },
        80,
    );
    assert_eq!(st.turn.streaming_tool_calls.len(), 0);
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

#[test]
fn tui_action_debug_redacts_api_keys_in_auth_and_probe_actions() {
    let secret = "sk-live-very-secret-key-1234567890";
    let save = TuiAction::SaveProviderAuth {
        provider_id: "anthropic".to_owned(),
        api_key: Some(secret.to_owned()),
        base_url: Some("https://api.anthropic.com".to_owned()),
        protocol: Some(WireProtocol::AnthropicMessages),
        default_model: None,
        is_custom: false,
    };
    let probe = TuiAction::TestProviderConnection {
        provider_id: "openai".to_owned(),
        api_key: Some(secret.to_owned()),
        base_url: "https://api.openai.com/v1".to_owned(),
        protocol: WireProtocol::OpenAiResponses,
    };

    let save_dbg = format!("{save:?}");
    let probe_dbg = format!("{probe:?}");
    assert!(save_dbg.contains("<redacted>"), "{save_dbg}");
    assert!(!save_dbg.contains(secret), "secret leaked: {save_dbg}");
    assert!(probe_dbg.contains("<redacted>"), "{probe_dbg}");
    assert!(!probe_dbg.contains(secret), "secret leaked: {probe_dbg}");
}

#[test]
fn fatal_agent_error_clears_user_question_overlay() {
    let mut st = test_state();
    let tid = TurnId::new();
    let cid = ToolCallId::new("q1").unwrap();
    st.apply_agent_event(
        AgentEvent::UserQuestionRequested {
            turn_id: tid,
            call_id: cid,
            request: UserQuestionRequest {
                question: "Pick a target?".to_owned(),
                options: Vec::new(),
                multi_select: false,
                allow_freeform: true,
            },
        },
        80,
    );
    assert!(matches!(st.overlay, Some(ActiveOverlay::UserQuestion(_))));

    // Recoverable error keeps the question open
    st.apply_agent_event(
        AgentEvent::Error {
            turn_id: Some(tid),
            code: medal_protocol::ErrorCode::Provider,
            message: "retrying".to_owned(),
            recoverable: true,
        },
        80,
    );
    assert!(matches!(st.overlay, Some(ActiveOverlay::UserQuestion(_))));

    // Fatal error clears the orphaned UserQuestion overlay cleanly
    st.apply_agent_event(
        AgentEvent::Error {
            turn_id: Some(tid),
            code: medal_protocol::ErrorCode::Provider,
            message: "fatal failure".to_owned(),
            recoverable: false,
        },
        80,
    );
    assert!(st.overlay.is_none());
}

#[test]
fn apply_agent_batch_defers_markdown_flush_to_single_batch_end_flush() {
    let mut st = test_state();
    let _ = st.take_pending_scrollback();
    let tid = TurnId::new();

    let mut events = vec![AgentEvent::TurnStarted { turn_id: tid }];
    for i in 1..=20 {
        events.push(AgentEvent::ModelTextDelta {
            turn_id: tid,
            delta: format!("Paragraph {i}.\n\n"),
        });
    }
    assert_eq!(st.md_scrollback_flush_count, 0);
    st.apply_agent_batch(events, 80);
    assert_eq!(
        st.md_scrollback_flush_count, 1,
        "expected exactly 1 batch-end Markdown flush"
    );
    let flushed = st.take_pending_scrollback();
    assert_ne!(flushed.len(), 0);
    assert_eq!(st.md_scrollback_flush_count, 1);

    // Even calling apply_agent_event in a loop defers flush until take_pending_scrollback()
    for i in 21..=35 {
        st.apply_agent_event(
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: format!("More {i}.\n\n"),
            },
            80,
        );
    }
    assert_eq!(st.md_scrollback_flush_count, 1);
    let flushed2 = st.take_pending_scrollback();
    assert_ne!(flushed2.len(), 0);
    assert_eq!(st.md_scrollback_flush_count, 2);
}

#[test]
fn ctrl_g_emits_expanded_paste_and_ctrl_y_does_not_emit_duplicate_notice() {
    let mut st = test_state();
    let _ = st.take_pending_scrollback();
    let big = (1..=8)
        .map(|i| format!("draft line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    st.composer.handle_paste(&big);
    let acts = st.handle_key(
        KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL),
        80,
        24,
    );
    assert_eq!(
        acts,
        vec![TuiAction::OpenExternalEditor { initial_text: big }]
    );

    st.transcript.push(TranscriptEntry::AssistantMarkdown {
        markdown: "Assistant reply".to_owned(),
    });
    let copy_acts = st.handle_key(
        KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL),
        80,
        24,
    );
    assert_eq!(
        copy_acts,
        vec![TuiAction::CopyToClipboard("Assistant reply".to_owned())]
    );
    assert_eq!(st.active_copy_notice(), Some("Copied last reply"));
    assert!(
        st.take_pending_scrollback().is_empty(),
        "Ctrl+Y should surface the lightweight copy toast without spamming scrollback"
    );

    st.apply_tui_event(
        TuiEvent::BackgroundJobsUpdated {
            count: 2,
            summary: Some("2 bg shells".to_owned()),
        },
        80,
    );
    assert_eq!(st.bg_job_count, 2);
    assert_eq!(st.bg_jobs_summary.as_deref(), Some("2 bg shells"));
}

#[test]
fn deferred_markdown_flushes_in_order_before_notices_fatal_errors_and_user_questions() {
    // 1. Scrollback ordering: completed markdown paragraph flushes before subsequent notice in same batch
    let mut st = test_state();
    let _ = st.take_pending_scrollback();
    let tid = TurnId::new();
    st.apply_agent_batch(
        [
            AgentEvent::TurnStarted { turn_id: tid },
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: "First paragraph before prune.\n\n".to_owned(),
            },
            AgentEvent::ContextPruned {
                pruned_count: 1,
                saved_bytes: 2048,
                covers_up_to: EntryId::new(),
            },
        ],
        80,
    );
    let lines: Vec<String> = st
        .take_pending_scrollback()
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
    let md_pos = lines
        .iter()
        .position(|l| l.contains("First paragraph before prune."))
        .expect("markdown paragraph emitted");
    let notice_pos = lines
        .iter()
        .position(|l| l.contains("pruned 1 stale"))
        .expect("prune notice emitted");
    assert!(
        md_pos < notice_pos,
        "markdown must precede later notice in scrollback: {lines:#?}"
    );
}

#[test]
fn fatal_error_and_user_question_flush_pending_thinking_and_markdown() {
    // 1. Fatal error flushes pending thinking & partial markdown before resetting turn
    let mut st_err = test_state();
    let _ = st_err.take_pending_scrollback();
    let tid2 = TurnId::new();
    st_err.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid2 }, 80);
    st_err.apply_agent_event(
        AgentEvent::ModelThinkingDelta {
            turn_id: tid2,
            delta: "reasoning before crash".to_owned(),
        },
        80,
    );
    st_err.apply_agent_event(
        AgentEvent::ModelTextDelta {
            turn_id: tid2,
            delta: "partial answer before fatal error".to_owned(),
        },
        80,
    );
    st_err.apply_agent_event(
        AgentEvent::Error {
            turn_id: Some(tid2),
            code: medal_protocol::ErrorCode::Provider,
            message: "upstream disconnected".to_owned(),
            recoverable: false,
        },
        80,
    );
    assert!(st_err.transcript.entries().iter().any(|e| matches!(
        e,
        TranscriptEntry::Thinking { text, .. } if text.contains("reasoning before crash")
    )));
    assert!(st_err.transcript.entries().iter().any(|e| matches!(
        e,
        TranscriptEntry::AssistantMarkdown { markdown } if markdown.contains("partial answer before fatal error")
    )));
    let err_lines: Vec<String> = st_err
        .take_pending_scrollback()
        .iter()
        .map(std::string::ToString::to_string)
        .collect();
    let ans_pos = err_lines
        .iter()
        .position(|l| l.contains("partial answer before fatal error"))
        .expect("partial answer flushed to scrollback");
    let err_pos = err_lines
        .iter()
        .position(|l| l.contains("upstream disconnected"))
        .expect("error notice emitted");
    assert!(ans_pos < err_pos);

    // 3. UserQuestionRequested flushes pending thinking & markdown before opening modal
    let mut st_q = test_state();
    let _ = st_q.take_pending_scrollback();
    let tid3 = TurnId::new();
    st_q.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid3 }, 80);
    st_q.apply_agent_event(
        AgentEvent::ModelThinkingDelta {
            turn_id: tid3,
            delta: "need clarification".to_owned(),
        },
        80,
    );
    st_q.apply_agent_event(
        AgentEvent::ModelTextDelta {
            turn_id: tid3,
            delta: "Let me ask a quick question.".to_owned(),
        },
        80,
    );
    st_q.apply_agent_event(
        AgentEvent::UserQuestionRequested {
            turn_id: tid3,
            call_id: ToolCallId::new("ask-1").unwrap(),
            request: UserQuestionRequest {
                question: "Proceed?".to_owned(),
                options: Vec::new(),
                multi_select: false,
                allow_freeform: true,
            },
        },
        80,
    );
    assert!(matches!(st_q.overlay, Some(ActiveOverlay::UserQuestion(_))));
    assert!(st_q.transcript.entries().iter().any(|e| matches!(
        e,
        TranscriptEntry::Thinking { text, .. } if text.contains("need clarification")
    )));
    assert!(st_q.transcript.entries().iter().any(|e| matches!(
        e,
        TranscriptEntry::AssistantMarkdown { markdown } if markdown.contains("Let me ask a quick question.")
    )));
}

#[test]
fn model_picker_guides_to_login_when_unauthenticated_and_widens_discovered_only_to_ready() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let mut st = test_state();
    for m in &mut st.models {
        m.auth_ready = false;
        m.auth_tag = Some("no key".to_owned());
    }
    st.apply_tui_event(TuiEvent::OpenModelPicker, 64);
    let h = desired_viewport_height(&st, 64, 20);
    let area = Rect::new(0, 0, 64, h);
    let mut buf = Buffer::empty(area);
    render_inline_viewport(&st, area, 20, &mut buf);
    let text: String = buf
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(text.contains("/login"), "{text}");

    // Enter on empty configured list opens /login
    let act = st.handle_key(key(KeyCode::Enter), 64, 20);
    assert_eq!(act, vec![TuiAction::OpenAuthForProvider(None)]);

    // Discovered gateway picker Tab widens only to authenticated models
    st.models = vec![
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
            auth_tag: None,
        },
        ModelOption {
            provider_id: "openai".to_owned(),
            model_id: "gpt-6.3-astra".to_owned(),
            display_name: "Astra".to_owned(),
            protocol: WireProtocol::OpenAiResponses,
            context_window: 1_050_000,
            max_output_tokens: 128_000,
            supports_thinking: true,
            input_per_mtok: None,
            output_per_mtok: None,
            auth_ready: true,
            auth_tag: Some("auth.json".to_owned()),
        },
        ModelOption {
            provider_id: "my-gw".to_owned(),
            model_id: "qwen3-coder".to_owned(),
            display_name: "Qwen3".to_owned(),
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
    let mut mp = ModelPickerState::new(st.models.clone());
    mp.discovered = Some(("my-gw".to_owned(), ["qwen3-coder".to_owned()].into()));
    mp.refilter();
    assert_eq!(mp.picker.filtered.len(), 1);
    st.overlay = Some(ActiveOverlay::ModelPicker(mp));
    st.handle_key(key(KeyCode::Tab), 64, 20);
    let Some(ActiveOverlay::ModelPicker(ref widened)) = st.overlay else {
        panic!("expected model picker");
    };
    assert!(widened.discovered.is_none());
    assert!(widened.ready_only);
    assert_eq!(widened.picker.filtered.len(), 2);
    assert!(
        widened
            .picker
            .filtered
            .iter()
            .all(|(i, _)| widened.picker.items[*i].auth_ready)
    );
}

#[test]
fn settings_effort_row_uses_stable_color_and_distinct_levels_in_auto() {
    use medal_core::CacheTtl;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let mut st = test_state();
    let make_snap = |effort: &str| SettingsSnapshot {
        approver: "human".into(),
        model_id: "claude-sonnet-5-6".to_owned(),
        effort: effort.to_owned(),
        policy_mode: PolicyMode::Standard,
        cache_ttl: CacheTtl::Standard,
        sandbox_enabled: true,
        sandbox_locked: false,
        read_only: false,
        load_project_memory: true,
        show_live_thinking: false,
        max_tokens: 16_384,
        max_turn_steps: 32,
        base_url: None,
        has_project_config: false,
        trust_project_config: false,
        fullscreen: false,
        mouse_scroll: true,
        markdown_line_numbers: true,
        theme_preset: crate::theme::ThemePreset::Auto,
        config_path: "~/.medal/config.toml".to_owned(),
        api_key_summary: "auth.json".to_owned(),
    };

    let render_effort_cell_fg =
        |st: &mut TuiState, effort: &str| -> (String, Option<ratatui::style::Color>) {
            st.apply_tui_event(TuiEvent::OpenSettingsOverlay(make_snap(effort)), 80);
            // Move selection away from Effort row (row index 2) so selection highlight doesn't override color
            st.handle_key(key(KeyCode::Down), 80, 24);
            st.handle_key(key(KeyCode::Down), 80, 24);
            let h = desired_viewport_height(st, 80, 24);
            let area = Rect::new(0, 0, 80, h);
            let mut buf = Buffer::empty(area);
            render_inline_viewport(st, area, 24, &mut buf);
            // Row 0=top border, 1=Section, 2=ModelPicker, 3=Effort
            let row_text: String = (0..80)
                .map(|x| buf.cell((x, 3)).unwrap().symbol())
                .collect();
            let byte_idx = row_text.find(effort).expect("effort label missing");
            let label_col = u16::try_from(row_text[..byte_idx].chars().count()).unwrap();
            (row_text, buf.cell((label_col, 3)).unwrap().style().fg)
        };

    let (low_row, low_fg) = render_effort_cell_fg(&mut st, "low");
    let (xhigh_row, xhigh_fg) = render_effort_cell_fg(&mut st, "xhigh");
    assert!(low_row.contains("●○○○○ low"), "{low_row}");
    assert!(xhigh_row.contains("●●●●○ xhigh"), "{xhigh_row}");
    assert_eq!(low_fg, st.theme.effort_low.fg);
    assert_eq!(xhigh_fg, st.theme.effort_xhigh.fg);
    assert_eq!(low_fg, xhigh_fg);
}

#[test]
#[allow(clippy::too_many_lines)]
fn ctrl_o_opens_tool_inspector_in_both_inline_and_fullscreen_and_loads_spill() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let mut st = test_state();
    let tid = TurnId::new();
    let cid = ToolCallId::new("c_spill").unwrap();
    st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 100);
    st.apply_agent_event(
        AgentEvent::ToolStarted {
            turn_id: tid,
            call_id: cid.clone(),
            tool_name: "shell_exec".to_owned(),
            input: Some(json!({"command": "cargo test --workspace && echo ok"})),
        },
        100,
    );
    st.apply_agent_event(
        AgentEvent::ToolFinished {
            turn_id: tid,
            call_id: cid,
            tool_name: "shell_exec".to_owned(),
            is_error: false,
            output_preview: "head line".to_owned(),
            output: Some("head line\nclipped".to_owned()),
            spill_path: Some("/tmp/spill-test.log".to_owned()),
            original_output_bytes: Some(65_536),
        },
        100,
    );

    // Inline mode: Ctrl+O opens ToolInspector without switching to alt-screen
    assert!(!st.is_fullscreen());
    let acts = st.handle_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        100,
        30,
    );
    assert_eq!(acts, Vec::new());
    assert!(!st.is_fullscreen());
    assert!(matches!(st.overlay, Some(ActiveOverlay::ToolInspector(_))));

    // Render inline viewport with drawer open
    let h = desired_viewport_height(&st, 100, 30);
    assert!(h >= 10, "drawer height too small: {h}");
    let area = Rect::new(0, 0, 100, h);
    let mut buf = Buffer::empty(area);
    render_inline_viewport(&st, area, 30, &mut buf);
    let rendered: String = buf
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(rendered.contains("Tool Inspector"), "{rendered}");
    assert!(rendered.contains("Load full spilled output"), "{rendered}");

    // Press 'l' -> emits LoadSpillFile, then SpillFileLoaded updates entry and drawer
    let load_acts = st.handle_key(key(KeyCode::Char('l')), 100, 30);
    let Some(TuiAction::LoadSpillFile {
        entry_idx,
        spill_path,
        transcript_generation,
    }) = load_acts.first().cloned()
    else {
        panic!("expected LoadSpillFile, got {load_acts:?}");
    };
    assert_eq!(spill_path, "/tmp/spill-test.log");
    assert_eq!(transcript_generation, st.transcript_generation);
    st.apply_tui_event(
        TuiEvent::SpillFileLoaded {
            entry_idx,
            spill_path,
            transcript_generation,
            result: Ok("FULL_SPILLED_CONTENT_LINE".to_owned()),
        },
        100,
    );
    let mut buf2 = Buffer::empty(area);
    render_inline_viewport(&st, area, 30, &mut buf2);
    let rendered2: String = buf2
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(
        rendered2.contains("FULL_SPILLED_CONTENT_LINE"),
        "{rendered2}"
    );

    // Second Ctrl+O closes drawer
    st.handle_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        100,
        30,
    );
    assert!(st.overlay.is_none());

    // ExpandConfigUpdated updates state config cleanly
    let custom_cfg = crate::transcript::ExpandConfig {
        peek_command_lines: 6,
        peek_output_lines: 12,
        peek_output_step: 15,
        peek_output_max_lines: 60,
    };
    st.apply_tui_event(TuiEvent::ExpandConfigUpdated(custom_cfg.clone()), 100);
    assert_eq!(st.expand_config, custom_cfg);

    // Fullscreen mode: Ctrl+O also opens ToolInspector
    let _ = st.enter_fullscreen();
    st.handle_key(
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        100,
        30,
    );
    assert!(st.is_fullscreen());
    assert!(matches!(st.overlay, Some(ActiveOverlay::ToolInspector(_))));
}

#[test]
fn step_retry_discards_uncommitted_step_buffers_and_shows_retry_status() {
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;

    let mut st = test_state();
    let tid = TurnId::new();
    let cid = ToolCallId::new("c_half").unwrap();
    st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 80);
    st.apply_agent_event(
        AgentEvent::ModelThinkingDelta {
            turn_id: tid,
            delta: "partial failed thought".to_owned(),
        },
        80,
    );
    st.apply_agent_event(
        AgentEvent::ModelToolCallDelta {
            turn_id: tid,
            call_id: cid,
            name: Some("read_file".to_owned()),
            args_delta: "{\"path\":\"src/".to_owned(),
        },
        80,
    );
    st.apply_agent_event(
        AgentEvent::ModelTextDelta {
            turn_id: tid,
            delta: "partial garbled text".to_owned(),
        },
        80,
    );
    assert_ne!(st.turn.markdown.full_markdown(), "");
    assert_ne!(st.turn.streaming_tool_calls.len(), 0);

    // StepRetry resets uncommitted buffers and surfaces transient status message
    st.apply_agent_event(
        AgentEvent::StepRetry {
            turn_id: tid,
            attempt: 2,
            max_attempts: 5,
            reason: "connection reset".to_owned(),
            delay_ms: 1500,
        },
        80,
    );
    assert_eq!(st.turn.thinking_buf, "");
    assert_eq!(st.turn.streaming_tool_calls.len(), 0);
    assert_eq!(st.turn.markdown.full_markdown(), "");
    assert_eq!(
        st.turn.retry_status.as_deref(),
        Some("↻ Retrying step (2/5) in 1.5s: connection reset")
    );

    // Status strip displays the retry message
    let area = Rect::new(0, 0, 80, 1);
    let mut buf = Buffer::empty(area);
    crate::widgets::render_status_strip(&st, area, &mut buf);
    let strip: String = buf
        .content()
        .iter()
        .map(ratatui::buffer::Cell::symbol)
        .collect();
    assert!(
        strip.contains("↻ Retrying step (2/5) in 1.5s: connection reset"),
        "{strip}"
    );

    // Resuming streaming clears retry_status and renders clean output without garbled tail
    st.apply_agent_event(
        AgentEvent::ModelTextDelta {
            turn_id: tid,
            delta: "Clean retried answer.".to_owned(),
        },
        80,
    );
    assert!(st.turn.retry_status.is_none());
    assert_eq!(st.turn.markdown.full_markdown(), "Clean retried answer.");
}

#[test]
fn stale_spill_file_loaded_after_reset_or_sync_is_silently_discarded() {
    let mut st = test_state();
    let tid = TurnId::new();
    let cid = ToolCallId::new("c_old").unwrap();
    st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 80);
    st.apply_agent_event(
        AgentEvent::ToolFinished {
            turn_id: tid,
            call_id: cid,
            tool_name: "shell_exec".to_owned(),
            is_error: false,
            output_preview: "old preview".to_owned(),
            output: Some("old clipped".to_owned()),
            spill_path: Some("/tmp/old-session-spill.log".to_owned()),
            original_output_bytes: Some(12_345),
        },
        80,
    );

    // Open inspector and trigger async LoadSpillFile
    assert!(st.open_latest_tool_inspector());
    let acts = st.handle_key(key(KeyCode::Char('l')), 80, 24);
    let Some(TuiAction::LoadSpillFile {
        entry_idx,
        spill_path,
        transcript_generation: old_gen,
    }) = acts.first().cloned()
    else {
        panic!("expected LoadSpillFile, got {acts:?}");
    };
    assert_eq!(entry_idx, 1);

    // SyncTranscript replaces transcript with a NEW entry at the exact same entry_idx (1)
    let replacement = TranscriptEntry::ToolExecution {
        call_id: "c_new".to_owned(),
        tool_name: "shell_exec".to_owned(),
        header_summary: "Bash(new)".to_owned(),
        input: None,
        output_preview: "new preview".to_owned(),
        full_output: Some("new clipped".to_owned()),
        spill_path: Some("/tmp/new-branch-spill.log".to_owned()),
        original_output_bytes: Some(9_999),
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 5,
    };
    st.apply_tui_event(TuiEvent::SyncTranscript(vec![replacement.clone()]), 80);
    // M9: SyncTranscript must close the open ToolInspector
    assert!(st.overlay.is_none());
    assert_ne!(st.transcript_generation, old_gen);

    // Stale SpillFileLoaded from old generation arrives -> must be silently ignored
    st.apply_tui_event(
        TuiEvent::SpillFileLoaded {
            entry_idx,
            spill_path: spill_path.clone(),
            transcript_generation: old_gen,
            result: Ok("CORRUPTED_OLD_SESSION_DATA".to_owned()),
        },
        80,
    );
    assert_eq!(st.transcript.entries()[1], replacement);

    // Even with current generation, mismatched spill_path must be silently ignored
    st.apply_tui_event(
        TuiEvent::SpillFileLoaded {
            entry_idx,
            spill_path: "/tmp/wrong-path.log".to_owned(),
            transcript_generation: st.transcript_generation,
            result: Ok("CORRUPTED_WRONG_PATH_DATA".to_owned()),
        },
        80,
    );
    assert_eq!(st.transcript.entries()[1], replacement);

    // ResetSession also increments generation and closes ToolInspector
    assert!(st.open_latest_tool_inspector());
    assert!(matches!(st.overlay, Some(ActiveOverlay::ToolInspector(_))));
    let gen_before_reset = st.transcript_generation;
    let sess = st.session.clone();
    let banner = match &st.transcript.entries()[0] {
        TranscriptEntry::Banner(b) => b.clone(),
        other => panic!("expected banner at 0, got {other:?}"),
    };
    st.apply_tui_event(
        TuiEvent::ResetSession {
            session: Box::new(sess),
            banner: Box::new(banner),
            history: vec![replacement.clone()],
        },
        80,
    );
    assert!(st.overlay.is_none());
    assert_ne!(st.transcript_generation, gen_before_reset);
    st.apply_tui_event(
        TuiEvent::SpillFileLoaded {
            entry_idx: 1,
            spill_path: "/tmp/new-branch-spill.log".to_owned(),
            transcript_generation: gen_before_reset,
            result: Err("stale error must not push notice".to_owned()),
        },
        80,
    );
    assert_eq!(st.transcript.entries().len(), 2);
    assert_eq!(st.transcript.entries()[1], replacement);
}

#[test]
#[allow(clippy::too_many_lines)]
fn step_retry_rolls_back_ghost_thinking_bytes_and_inline_scrollback() {
    let mut st = test_state();
    let _ = st.take_pending_scrollback();
    let tid = TurnId::new();
    st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 80);

    // Attempt 1: Thinking -> Text (flushes ghost Thinking into transcript & pending_scrollback)
    st.apply_agent_batch(
        vec![
            AgentEvent::ModelThinkingDelta {
                turn_id: tid,
                delta: "aborted thought".to_owned(),
            },
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: "aborted paragraph\n\nstill streaming".to_owned(),
            },
        ],
        80,
    );
    assert!(
        st.transcript.entries().iter().any(
            |e| matches!(e, TranscriptEntry::Thinking { text, .. } if text == "aborted thought")
        )
    );
    assert_ne!(st.pending_scrollback.len(), 0);

    // StepRetry BEFORE take_pending_scrollback: discards ghost Thinking, bytes, AND pending_scrollback with NO divider
    st.apply_agent_event(
        AgentEvent::StepRetry {
            turn_id: tid,
            attempt: 1,
            max_attempts: 3,
            reason: "stream reset".to_owned(),
            delay_ms: 500,
        },
        80,
    );
    assert!(
        !st.transcript
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Thinking { .. }))
    );
    assert_eq!(st.turn.thinking_bytes, 0);
    assert_eq!(st.turn.text_bytes, 0);
    assert_eq!(st.take_pending_scrollback().len(), 0);

    // Attempt 2: stream AND flush into native terminal scrollback before a second retry
    st.apply_agent_batch(
        vec![
            AgentEvent::ModelThinkingDelta {
                turn_id: tid,
                delta: "second aborted thought".to_owned(),
            },
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: "flushed partial paragraph\n\n".to_owned(),
            },
        ],
        80,
    );
    let flushed_lines = st.take_pending_scrollback();
    assert_ne!(flushed_lines.len(), 0);
    assert!(st.turn.step_scrollback_flushed);

    st.apply_agent_event(
        AgentEvent::StepRetry {
            turn_id: tid,
            attempt: 2,
            max_attempts: 3,
            reason: "upstream 502".to_owned(),
            delay_ms: 1000,
        },
        80,
    );
    assert!(!st.turn.step_scrollback_flushed);
    let divider_text: String = st
        .take_pending_scrollback()
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
        .collect();
    assert!(
        divider_text.contains("retrying step (2/3)")
            && divider_text.contains("previous partial output discarded"),
        "{divider_text}"
    );

    // Attempt 3 succeeds: only ONE Thinking entry and exact byte counts
    st.apply_agent_batch(
        vec![
            AgentEvent::ModelThinkingDelta {
                turn_id: tid,
                delta: "clean thought".to_owned(),
            },
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: "clean answer".to_owned(),
            },
            AgentEvent::TurnCompleted {
                turn_id: tid,
                usage: TokenUsage::default(),
                stop_reason: StopReason::EndTurn,
            },
        ],
        80,
    );
    let thinkings: Vec<&str> = st
        .transcript
        .entries()
        .iter()
        .filter_map(|e| match e {
            TranscriptEntry::Thinking { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thinkings, vec!["clean thought"]);
    assert_eq!(st.turn.thinking_bytes, "clean thought".len());
    assert_eq!(st.turn.text_bytes, "clean answer".len());
}

#[test]
fn model_tool_call_dropped_and_model_step_reset_clean_partial_state() {
    let mut st = test_state();
    let _ = st.take_pending_scrollback();
    let tid = TurnId::new();
    let c_drop = ToolCallId::new("c_trunc").unwrap();
    let c_keep = ToolCallId::new("c_good").unwrap();
    st.apply_agent_event(AgentEvent::TurnStarted { turn_id: tid }, 80);

    st.apply_agent_event(
        AgentEvent::ModelToolCallDelta {
            turn_id: tid,
            call_id: c_drop.clone(),
            name: Some("write_file".to_owned()),
            args_delta: "{\"path\":\"a.rs\",\"content\":\"half".to_owned(),
        },
        80,
    );
    st.apply_agent_event(
        AgentEvent::ModelToolCallDelta {
            turn_id: tid,
            call_id: c_keep.clone(),
            name: Some("read_file".to_owned()),
            args_delta: "{\"path\":\"b.rs\"}".to_owned(),
        },
        80,
    );
    st.fullscreen.expanded_live_tools.insert(c_drop.clone());
    assert_eq!(st.turn.streaming_tool_calls.len(), 2);

    // ModelToolCallDropped removes ONLY the dropped call
    st.apply_agent_event(
        AgentEvent::ModelToolCallDropped {
            turn_id: tid,
            call_id: c_drop.clone(),
        },
        80,
    );
    assert_eq!(st.turn.streaming_tool_calls.len(), 1);
    assert_eq!(st.turn.streaming_tool_calls[0].call_id, "c_good");
    assert!(!st.fullscreen.expanded_live_tools.contains(&c_drop));

    // Emit partial thinking + text and flush to inline scrollback, then ModelStepReset
    st.apply_agent_batch(
        vec![
            AgentEvent::ModelThinkingDelta {
                turn_id: tid,
                delta: "aborted synthesis thought".to_owned(),
            },
            AgentEvent::ModelTextDelta {
                turn_id: tid,
                delta: "aborted partial line\n\n".to_owned(),
            },
        ],
        80,
    );
    assert_ne!(st.take_pending_scrollback().len(), 0);

    st.apply_agent_event(
        AgentEvent::ModelStepReset {
            turn_id: tid,
            reason: "wall-clock timeout".to_owned(),
        },
        80,
    );
    assert_eq!(st.turn.thinking_buf, "");
    assert_eq!(st.turn.markdown.full_markdown(), "");
    assert_eq!(st.turn.streaming_tool_calls.len(), 0);
    assert_eq!(st.turn.thinking_bytes, 0);
    assert_eq!(st.turn.text_bytes, 0);
    assert!(
        !st.transcript
            .entries()
            .iter()
            .any(|e| matches!(e, TranscriptEntry::Thinking { .. }))
    );
    let reset_notice: String = st
        .take_pending_scrollback()
        .iter()
        .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
        .collect();
    assert!(
        reset_notice.contains("wall-clock timeout")
            && reset_notice.contains("previous partial output discarded"),
        "{reset_notice}"
    );
}

#[test]
fn rewind_picker_emits_fork_with_restored_multiline_raw_input() {
    let mut st = test_state();
    let parent = medal_protocol::EntryId::new();
    let user_entry = medal_protocol::EntryId::new();
    let raw = "first line of prompt\nsecond line with details".to_owned();
    let points = vec![medal_core::RewindPoint {
        turn_index: 1,
        user_entry_id: user_entry,
        parent_entry_id: Some(parent),
        preview: "first line of prompt second line with details".to_owned(),
        raw_input: raw.clone(),
        timestamp_ms: 1000,
    }];

    st.apply_tui_event(TuiEvent::OpenRewindPicker(points.clone()), 80);
    assert_eq!(
        st.handle_key(key(KeyCode::Tab), 80, 24),
        vec![TuiAction::ExecuteSlash {
            name: "changes".into(),
            args: ":list 1".into()
        }]
    );
    st.apply_tui_event(TuiEvent::OpenRewindPicker(points), 80);
    assert!(matches!(st.overlay, Some(ActiveOverlay::RewindPicker(_))));

    let acts = st.handle_key(key(KeyCode::Enter), 80, 24);
    assert_eq!(
        acts,
        vec![TuiAction::ForkToEntry {
            entry_id: parent,
            restored_input: Some(raw),
        }]
    );
}

#[test]
fn incremental_thinking_matches_lines_across_deltas_and_resets() {
    let mut state = test_state();
    let turn_id = TurnId::new();
    state.show_live_thinking = true;
    state.apply_agent_event(AgentEvent::TurnStarted { turn_id }, 80);
    for delta in ["", "中\r", "\n", "\n2\n3", "\n4\n5\n6\n7\n8\n9\n", "尾"] {
        state.apply_agent_event(
            AgentEvent::ModelThinkingDelta {
                turn_id,
                delta: delta.into(),
            },
            80,
        );
        assert_eq!(
            state.thinking_line_count(),
            state.turn.thinking_buf.lines().count()
        );
    }
    let mut rows = Vec::new();
    crate::widgets::push_streaming_thinking_lines(&state, &mut rows);
    assert_eq!(rows.len(), 9);
    assert_eq!(rows[1].spans[1].content, "3");
    assert_eq!(rows[8].spans[1].content, "尾");
    state.apply_agent_event(
        AgentEvent::ModelStepReset {
            turn_id,
            reason: "retry".into(),
        },
        80,
    );
    assert_eq!(state.thinking_line_count(), 0);
    state.apply_agent_event(
        AgentEvent::ModelThinkingDelta {
            turn_id,
            delta: "new".into(),
        },
        80,
    );
    assert_eq!(state.thinking_line_count(), 1);
    state.apply_agent_event(
        AgentEvent::ModelTextDelta {
            turn_id,
            delta: "answer".into(),
        },
        80,
    );
    assert_eq!(state.thinking_line_count(), 0);
    assert!(
        state
            .transcript
            .entries()
            .iter()
            .any(|entry| matches!(entry, TranscriptEntry::Thinking { line_count: 1, .. }))
    );
}

#[test]
fn preview_scanner_handles_late_names_and_every_character_boundary() {
    let raw = r#"{"text":"ignore \"path\":\"wrong\"","path" : "测试/\"file\"\\src.rs"}"#;
    for (i, _) in raw.char_indices() {
        let mut call = StreamingToolCallState::new("id".into(), "edit_file".into(), 0);
        call.append_args(&raw[..i]);
        call.append_args(&raw[i..]);
        assert_eq!(call.preview_hint.as_deref(), Some(r#"测试/"file"\src.rs"#));
    }
    let mut call = StreamingToolCallState::new("id".into(), String::new(), 0);
    call.append_args(r#"{"path":"wrong","command":"echo "#);
    call.set_tool_name("shell_exec".into());
    call.append_args(r#"hello"}"#);
    assert_eq!(call.preview_hint.as_deref(), Some("echo hello"));
    let mut call = StreamingToolCallState::new("id".into(), "grep".into(), 0);
    call.append_args(r#"{"path":"src","#);
    assert_eq!(call.preview_hint.as_deref(), Some("src"));
    call.append_args(r#""pattern":"needle"}"#);
    assert_eq!(call.preview_hint.as_deref(), Some("needle"));
}

#[test]
fn approver_picker_filters_without_switching_worker() {
    let mut state = test_state();
    let original = state.session.model_id.clone();
    let items = ["first", "team/second"]
        .into_iter()
        .map(|name| crate::popup::QuickSelectItem {
            value: format!(":set tui-medal fixture {name}"),
            label: name.to_owned(),
            description: "fixture".into(),
            is_active: false,
            locked: false,
        })
        .collect();
    state.apply_tui_event(
        TuiEvent::OpenApproverModels {
            title: "Medal · Approval model".into(),
            items,
        },
        100,
    );
    state.handle_key(key(KeyCode::Char('s')), 100, 24);
    assert_eq!(
        state.handle_key(key(KeyCode::Enter), 100, 24),
        vec![TuiAction::ExecuteSlash {
            name: "approver".into(),
            args: ":set tui-medal fixture team/second".into()
        }]
    );
    assert_eq!(state.session.model_id, original);
    assert!(state.overlay.is_none());
}
