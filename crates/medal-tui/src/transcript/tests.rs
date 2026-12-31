use super::*;
use medal_protocol::{
    ContentBlock, EntryPayload, ReasoningEffort, SessionEntry, ToolCallId, TurnId,
};
use serde_json::json;

#[test]
fn formats_smart_tool_headers_and_hydrates_entries() {
    assert_eq!(
        format_tool_header(
            "read_file",
            Some(&json!({"path": "src/lib.rs", "start_line": 10, "end_line": 20}))
        ),
        "Read(src/lib.rs L10-20)"
    );
    assert_eq!(
        format_tool_header("edit_file", Some(&json!({"path": "Cargo.toml"}))),
        "Edit(Cargo.toml)"
    );
    assert_eq!(
        format_tool_header(
            "shell_exec",
            Some(&json!({"command": "cargo test --workspace"}))
        ),
        "Bash(cargo test --workspace)"
    );

    let tid = TurnId::new();
    let cid = ToolCallId::new("c1").unwrap();
    let e1 = SessionEntry::new(
        None,
        1,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::text("check main.rs")],
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        2,
        EntryPayload::AssistantMessage {
            turn_id: tid,
            content: vec![ContentBlock::ToolUse {
                id: cid.clone(),
                name: "read_file".to_owned(),
                input: json!({"path": "src/main.rs"}),
            }],
            usage: TokenUsage::default(),
            stop_reason: StopReason::ToolUse,
        },
    );
    let e3 = SessionEntry::new(
        Some(e2.id),
        3,
        EntryPayload::ToolResults {
            turn_id: tid,
            results: vec![ContentBlock::tool_result_text(cid, "fn main() {}", false)],
            delegated_usage: TokenUsage::default(),
        },
    );
    let hydrated = hydrate_from_entries(&[e1, e2, e3], None);
    assert_eq!(hydrated.len(), 2);
    assert!(matches!(
        &hydrated[1],
        TranscriptEntry::ToolExecution { header_summary, .. } if header_summary == "Read(src/main.rs)"
    ));
}

#[test]
fn user_rows_share_the_composer_surface_without_padding_or_tinting_replies() {
    use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};
    let mut history = hydrate_from_entries(
        &[SessionEntry::new(
            None,
            1,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("先读一下这个文件，换行后继续。\n\nOK")],
            },
        )],
        None,
    );
    let TranscriptEntry::UserMessage { attachments, .. } = &mut history[0] else {
        panic!("expected a restored user message");
    };
    attachments.push(AttachmentSummary {
        display_path: "src/long-folder/文件.rs".into(),
        bytes: 80,
        is_dir: false,
    });
    for light in [false, true] {
        let theme = ThemePalette::resolve_auto(light, true);
        let surface = theme.composer_surface().unwrap();
        let mut rows = render_entry_compact(&history[0], 16, &theme, false);
        assert_eq!(rows.pop().unwrap().style.bg, None);
        assert!(rows.iter().any(|line| line.to_string().trim().is_empty()));
        assert!(rows.iter().any(|line| line.to_string() == "  OK"));
        let area = Rect::new(0, 0, 16, 1);
        for row in rows {
            assert_eq!(row.style, surface);
            for line in wrap_line(&row, area.width, None, None) {
                let mut buf = Buffer::empty(area);
                line.render(area, &mut buf);
                // 双宽字的第二格由 Ratatui 重置，终端实际只绘制字首单元格。
                let mut col = 0;
                while col < buf.content.len() {
                    let cell = &buf.content[col];
                    assert_eq!(cell.bg, surface.bg.unwrap(), "column {col}");
                    col += display_width(cell.symbol()).max(1);
                }
            }
        }
        let reply = TranscriptEntry::AssistantMarkdown {
            markdown: "OK".to_owned(),
        };
        let rows = render_entry_compact(&reply, 16, &theme, false);
        assert!(rows.iter().all(|line| line.style.bg.is_none()));
    }
    for theme in [
        ThemePalette::adaptive(false),
        ThemePalette::resolve_auto(false, false),
    ] {
        let rows = render_entry_compact(&history[0], 16, &theme, false);
        assert!(rows.iter().all(|line| line.style.bg.is_none()));
    }
}

#[test]
fn narrow_banner_expanded_error_tool_and_truncated_notice_work() {
    let theme = ThemePalette::adaptive(true);
    let banner = BannerInfo {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        model_id: "claude-sonnet-5-6".to_owned(),
        provider_id: "anthropic".to_owned(),
        api_key_status: "missing".to_owned(),
        provider_ready: false,
        protocol: WireProtocol::AnthropicMessages,
        thinking: ThinkingMode::Disabled,
        effort: None,
        policy_mode: PolicyMode::Standard,
        sandbox_enabled: true,
        workspace: "/tmp/very/long/workspace/path".to_owned(),
        git_branch: Some("feat/rich-tui".to_owned()),
        session_id: SessionId::new(),
        memory_count: 1,
        builtin_command_count: 29,
        custom_command_count: 2,
        skill_count: 0,
    };
    let rendered = render_banner(&banner, 30, &theme);
    assert_eq!(rendered.len(), 3);
    assert!(rendered[0].to_string().contains("medal"));
    assert!(rendered[1].to_string().contains("/login"));
    for line in &rendered {
        assert!(line.width() <= 30);
        assert!(!line.to_string().contains(['╭', '│', '╰']));
    }

    let failed_entry = TranscriptEntry::ToolExecution {
        call_id: "c_err".to_owned(),
        tool_name: "shell_exec".to_owned(),
        header_summary: "Bash(false)".to_owned(),
        input: Some(json!({"command": "false"})),
        output_preview: "fatal error line".to_owned(),
        full_output: Some("fatal error line\nmore details".to_owned()),
        spill_path: None,
        original_output_bytes: None,
        loaded_spill_output: None,
        is_error: true,
        duration_ms: 120,
    };
    let expanded_lines = render_entry_inspector(&failed_entry, 80, &theme, true);
    let joined: String = expanded_lines
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("$ false"), "{joined}");
    let err_line = expanded_lines
        .iter()
        .find(|l| l.to_string().contains("fatal error line"))
        .expect("error output line");
    assert_eq!(err_line.spans[1].style.fg, theme.error.fg);

    let tid = TurnId::new();
    let cid = ToolCallId::new("c_trunc").unwrap();
    let e1 = SessionEntry::new(
        None,
        1,
        EntryPayload::AssistantMessage {
            turn_id: tid,
            content: vec![ContentBlock::ToolUse {
                id: cid.clone(),
                name: "shell_exec".to_owned(),
                input: json!({"command": "cat huge.log"}),
            }],
            usage: TokenUsage::default(),
            stop_reason: StopReason::ToolUse,
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        2,
        EntryPayload::ToolResults {
            turn_id: tid,
            results: vec![ContentBlock::ToolResult {
                tool_use_id: cid,
                content: vec![
                    medal_protocol::ToolOutputBlock::text("head line"),
                    medal_protocol::ToolOutputBlock::TruncatedNotice {
                        original_bytes: 10_000,
                        kept_bytes: 512,
                        spill_path: Some("/tmp/spill.log".to_owned()),
                    },
                ],
                is_error: false,
            }],
            delegated_usage: TokenUsage::default(),
        },
    );
    let hydrated = hydrate_from_entries(&[e1, e2], None);
    assert_eq!(hydrated.len(), 1);
    assert!(matches!(
        &hydrated[0],
        TranscriptEntry::ToolExecution { full_output: Some(full), .. }
            if full.contains("head line")
                && full.contains("[truncated: kept 512 of 10000 bytes; full output saved to /tmp/spill.log]")
    ));
}

#[test]
fn formats_phase3_tool_headers() {
    assert_eq!(
        format_tool_header(
            "todo_write",
            Some(&json!({"items": [
                {"id": "1", "content": "A", "status": "completed"},
                {"id": "2", "content": "B", "status": "in_progress"}
            ]}))
        ),
        "Todo(1/2 done)"
    );
    assert_eq!(
        format_tool_header("ask_user", Some(&json!({"question": "Which DB?"}))),
        "Ask(\"Which DB?\")"
    );
    assert_eq!(
        format_tool_header("shell_bg_start", Some(&json!({"command": "npm run dev"}))),
        "BgStart(npm run dev)"
    );
    assert_eq!(
        format_tool_header("shell_bg_poll", Some(&json!({"job_id": "bg_1"}))),
        "BgPoll(bg_1)"
    );
    assert_eq!(
        format_tool_header("shell_bg_stop", Some(&json!({"job_id": "bg_1"}))),
        "BgStop(bg_1)"
    );
    assert_eq!(
        format_tool_header(
            "spawn_subagent",
            Some(&json!({"prompt": "scan crate", "model": "fast", "effort": "low"}))
        ),
        "Subagent[fast,effort=low](scan crate)"
    );
}

#[test]
fn format_shell_command_lines_respects_quotes_escapes_and_operators() {
    assert_eq!(format_shell_command_lines(""), Vec::<String>::new());
    assert_eq!(
        format_shell_command_lines("echo 'a && b | c; d'"),
        vec!["echo 'a && b | c; d'"]
    );
    assert_eq!(
        format_shell_command_lines(r#"echo "foo || bar" && ls | grep rs; echo done"#),
        vec![
            r#"echo "foo || bar" &&"#,
            "  ls |",
            "  grep rs;",
            "  echo done",
        ]
    );
    assert_eq!(
        format_shell_command_lines(r"echo a\;b && foo 2>&1 || bar"),
        vec![r"echo a\;b &&", "  foo 2>&1 ||", "  bar"]
    );
    let long_pipe = (1..=15)
        .map(|i| format!("step_{i} --arg={i}"))
        .collect::<Vec<_>>()
        .join(" && ");
    let lines = format_shell_command_lines(&long_pipe);
    assert_eq!(lines.len(), 15);
    assert!(lines[0].ends_with("&&"));
    assert!(lines[1].starts_with("  step_2"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn progressive_stage0_shows_cmd_badge_and_never_stale_fs_hint_in_fullscreen() {
    let theme = ThemePalette::adaptive(false);
    let cfg = ExpandConfig::default();
    let long_cmd = "cd /repo && cargo fmt --check && cargo clippy --workspace --all-targets && cargo test --workspace --locked";
    let header = format_tool_header("shell_exec", Some(&json!({"command": long_cmd})));
    let cmd_only_entry = TranscriptEntry::ToolExecution {
        call_id: "c_cmd".to_owned(),
        tool_name: "shell_exec".to_owned(),
        header_summary: header,
        input: Some(json!({"command": long_cmd})),
        output_preview: "ok".to_owned(),
        full_output: Some("ok".to_owned()),
        spill_path: None,
        original_output_bytes: None,
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 420,
    };
    assert!(cmd_only_entry.is_command_truncated());
    assert!(!cmd_only_entry.is_output_truncated());
    assert_eq!(cmd_only_entry.raw_command_text().as_deref(), Some(long_cmd));

    // Fullscreen Stage 0 shows chevron, [+3L · Nc] badge, [Expand], [Inspect], and NEVER (/fs to expand)
    let fs_rendered = render_entry_progressive(
        &cmd_only_entry,
        120,
        &theme,
        false,
        ToolExpandLevel::Collapsed,
        true,
        &cfg,
        MarkdownRenderOptions::default(),
    );
    let fs_text: String = fs_rendered
        .lines
        .iter()
        .map(|(l, _)| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(fs_text.contains("▸ "), "{fs_text}");
    assert!(fs_text.contains("+3L · "), "{fs_text}");
    assert!(fs_text.contains("[Expand]"), "{fs_text}");
    assert!(fs_text.contains("[Inspect]"), "{fs_text}");
    assert!(!fs_text.contains("(/fs to expand)"), "{fs_text}");
    assert!(
        fs_rendered
            .hit_zones
            .iter()
            .any(|hz| hz.action == EntryClickAction::ToggleCollapse)
    );
    assert!(
        fs_rendered
            .hit_zones
            .iter()
            .any(|hz| hz.action == EntryClickAction::OpenDrawer)
    );

    // Inline Stage 0 shows subtle Ctrl+O inspect hint
    let inline_rendered = render_entry_progressive(
        &cmd_only_entry,
        120,
        &theme,
        false,
        ToolExpandLevel::Collapsed,
        false,
        &cfg,
        MarkdownRenderOptions::default(),
    );
    let inline_text: String = inline_rendered
        .lines
        .iter()
        .map(|(l, _)| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(inline_text.contains("Ctrl+O inspect"), "{inline_text}");

    // Long output entry in Fullscreen Stage 0 shows [Peek +24] [Inspect] and NEVER (/fs to expand)
    let long_out = (1..=40)
        .map(|i| format!("output line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let out_entry = TranscriptEntry::ToolExecution {
        call_id: "c_out".to_owned(),
        tool_name: "shell_exec".to_owned(),
        header_summary: "Bash(cat log)".to_owned(),
        input: Some(json!({"command": "cat log"})),
        output_preview: "output line 1".to_owned(),
        full_output: Some(long_out),
        spill_path: None,
        original_output_bytes: None,
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 100,
    };
    let fs_out = render_entry_progressive(
        &out_entry,
        100,
        &theme,
        false,
        ToolExpandLevel::Collapsed,
        true,
        &cfg,
        MarkdownRenderOptions::default(),
    );
    let fs_out_text: String = fs_out
        .lines
        .iter()
        .map(|(l, _)| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(fs_out_text.contains("[Peek +24]"), "{fs_out_text}");
    assert!(fs_out_text.contains("[Inspect]"), "{fs_out_text}");
    assert!(!fs_out_text.contains("(/fs to expand)"), "{fs_out_text}");

    // Inline Stage 0 truncated output shows Ctrl+O inspect
    let inline_out = render_entry_progressive(
        &out_entry,
        100,
        &theme,
        false,
        ToolExpandLevel::Collapsed,
        false,
        &cfg,
        MarkdownRenderOptions::default(),
    );
    let inline_out_text: String = inline_out
        .lines
        .iter()
        .map(|(l, _)| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        inline_out_text.contains("Ctrl+O inspect"),
        "{inline_out_text}"
    );
}

#[test]
fn expand_config_serde_defaults_and_hydrate_thinking_and_model_changed() {
    let cfg: ExpandConfig = serde_json::from_str("{}").unwrap();
    assert_eq!(cfg, ExpandConfig::default());
    assert_eq!(cfg.peek_command_lines, 10);
    assert_eq!(cfg.peek_output_lines, 24);
    assert_eq!(cfg.peek_output_step, 30);
    assert_eq!(cfg.peek_output_max_lines, 120);

    let e1 = SessionEntry::new(
        None,
        1,
        EntryPayload::ThinkingChanged {
            thinking: medal_protocol::ThinkingConfig::adaptive(ReasoningEffort::High),
        },
    );
    let e2 = SessionEntry::new(
        Some(e1.id),
        2,
        EntryPayload::ModelChanged {
            previous: "a".to_owned(),
            current: "b".to_owned(),
            provider: Some("openai".to_owned()),
        },
    );
    let hydrated = hydrate_from_entries(&[e1, e2], None);
    assert_eq!(hydrated.len(), 2);
    assert!(matches!(
        &hydrated[0],
        TranscriptEntry::Notice { text, is_error: false } if text.contains("thinking effort: high")
    ));
    assert!(matches!(
        &hydrated[1],
        TranscriptEntry::Notice { text, is_error: false } if text == "model: a -> b"
    ));

    let e3 = SessionEntry::new(
        None,
        3,
        EntryPayload::ModelAndPolicyChanged {
            previous: "b".to_owned(),
            current: "b".to_owned(),
            provider: Some("proxy".to_owned()),
            previous_mode: medal_protocol::PolicyMode::Standard,
            current_mode: medal_protocol::PolicyMode::Plan,
        },
    );
    let hydrated_same = hydrate_from_entries(&[e3], None);
    assert_eq!(hydrated_same.len(), 2);
    assert!(matches!(
        &hydrated_same[0],
        TranscriptEntry::Notice { text, is_error: false } if text == "model: proxy/b"
    ));
    assert!(matches!(
        &hydrated_same[1],
        TranscriptEntry::Notice { text, is_error: false } if text == "policy mode: Standard -> Plan"
    ));
}

#[test]
fn banner_limits_width_and_keeps_the_project_visible() {
    let theme = ThemePalette::resolve_auto(false, true);
    let banner = BannerInfo {
        version: "0.0.4".to_owned(),
        model_id: "claude-sonnet-5-6".to_owned(),
        provider_id: "anthropic".to_owned(),
        api_key_status: "auth.json".to_owned(),
        provider_ready: true,
        protocol: WireProtocol::AnthropicMessages,
        thinking: ThinkingMode::Adaptive {
            display: medal_core::ThinkingDisplay::Summarized,
        },
        effort: Some("high".to_owned()),
        policy_mode: PolicyMode::AutoEdit,
        sandbox_enabled: true,
        workspace: "/Volumes/l/medal".to_owned(),
        git_branch: Some("main".to_owned()),
        session_id: SessionId::new(),
        memory_count: 2,
        builtin_command_count: 32,
        custom_command_count: 1,
        skill_count: 0,
    };
    let wide = render_banner(&banner, 90, &theme);
    assert_eq!(wide.len(), 7);
    assert!(wide[1].to_string().contains("▀█▄ ▄█▀"));
    assert!(wide[1].to_string().contains("medal v0.0.4"));
    assert!(wide[3].to_string().contains("███❯███"));
    for width in [24, 39, 40, 51] {
        let rows = render_banner(&banner, width, &theme);
        let title = &rows[usize::from(width >= 40)];
        assert!(title.to_string().contains("❯ medal v0.0.4"));
    }
    let joined_wide: String = wide
        .iter()
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined_wide.contains("claude-sonnet-5-6"), "{joined_wide}");
    assert!(joined_wide.contains("high"), "{joined_wide}");
    assert!(joined_wide.contains("/Volumes/l/medal"), "{joined_wide}");
    assert!(!joined_wide.contains("cmds"), "{joined_wide}");
    assert!(joined_wide.contains("/model"), "{joined_wide}");
    let mut with_skills = banner.clone();
    with_skills.skill_count = 2;
    let rendered_skills = render_banner(&with_skills, 90, &theme);
    assert!(
        rendered_skills
            .iter()
            .any(|line| line.to_string().contains("2 skills")
                && line.to_string().contains("/skills"))
    );

    let mut long = banner;
    long.workspace = format!("/tmp/{}/项目", "路径".repeat(30));
    long.sandbox_enabled = false;
    for width in [12, 24, 39, 40, 51, 52, 60, 120] {
        let rows = render_banner(&long, width, &theme);
        assert!(
            rows.iter()
                .all(|line| line.width() <= usize::from(width.min(64)))
        );
        assert!(rows.iter().any(|line| line.to_string().contains("项目")));
        assert!(
            rows.iter()
                .any(|line| line.to_string().contains("sandbox off"))
        );
        if width >= 40 {
            assert!(
                rows.iter()
                    .filter(|row| row.width() > 0)
                    .all(|row| row.width() == rows[0].width())
            );
        }
    }
}

#[test]
fn tool_headers_show_diff_stats_and_quiet_summaries() {
    let theme = ThemePalette::resolve_auto(false, true);
    let edit_entry = TranscriptEntry::ToolExecution {
        call_id: "c_edit".to_owned(),
        tool_name: "edit_file".to_owned(),
        header_summary: "Edit(src/lib.rs)".to_owned(),
        input: Some(json!({"path": "src/lib.rs"})),
        output_preview: String::new(),
        full_output: Some(
            "--- src/lib.rs\n+++ src/lib.rs\n@@ -1,3 +1,4 @@\n ctx\n-old\n+new1\n+new2\n"
                .to_owned(),
        ),
        spill_path: None,
        original_output_bytes: None,
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 80,
    };
    let lines = render_entry_compact(&edit_entry, 80, &theme, false);
    let header = lines[0].to_string();
    assert!(header.contains("Edit(src/lib.rs)"), "{header}");
    assert!(
        !lines
            .iter()
            .any(|line| line.to_string().contains("--- src/lib.rs"))
    );
    let narrow = render_entry_compact(&edit_entry, 20, &theme, false);
    assert!(
        narrow
            .iter()
            .any(|line| line.to_string().contains("--- src/lib.rs"))
    );
    assert!(header.contains("+2"), "{header}");
    assert!(header.contains("-1"), "{header}");
    assert!(header.contains("0.08s"), "{header}");

    // Turn summary hides raw Rust EndTurn debug name and uses clean typography
    let summary_entry = TranscriptEntry::TurnSummary {
        stop_reason: StopReason::EndTurn,
        usage: TokenUsage {
            input_tokens: 2_000,
            cache_read_tokens: 8_000,
            cache_write_tokens: 0,
            output_tokens: 1_500,
        },
        duration_ms: 4_200,
        estimated_cost_usd: Some(0.012),
    };
    let summary_text = render_entry_compact(&summary_entry, 80, &theme, false)[0].to_string();
    assert!(!summary_text.contains("EndTurn"), "{summary_text}");
    assert!(summary_text.contains("4.2s"), "{summary_text}");
    assert!(summary_text.contains("80% cached"), "{summary_text}");
    let short = render_entry_compact(&summary_entry, 24, &theme, false);
    assert!(short[0].width() <= 24);
    assert!(short[0].to_string().contains("4.2s"));

    let max_tok_entry = TranscriptEntry::TurnSummary {
        stop_reason: StopReason::MaxTokens,
        usage: TokenUsage::default(),
        duration_ms: 1_000,
        estimated_cost_usd: None,
    };
    let max_tok_text = render_entry_compact(&max_tok_entry, 80, &theme, false)[0].to_string();
    assert!(max_tok_text.contains("max tokens"), "{max_tok_text}");

    // Semantic notice icons replace [medal]/[error] prefixes
    let ok_notice = render_entry_compact(
        &TranscriptEntry::Notice {
            text: "Switched theme".to_owned(),
            is_error: false,
        },
        80,
        &theme,
        false,
    )[0]
    .to_string();
    assert!(ok_notice.contains("ℹ Switched theme"), "{ok_notice}");
    let err_notice = render_entry_compact(
        &TranscriptEntry::Notice {
            text: "Failed to save".to_owned(),
            is_error: true,
        },
        80,
        &theme,
        false,
    )[0]
    .to_string();
    assert!(err_notice.contains("✗ Failed to save"), "{err_notice}");
}

#[test]
fn unified_diff_stats_respects_hunk_boundaries_and_blank_context_lines() {
    let theme = ThemePalette::resolve_auto(false, true);
    let tricky_diff = "\
--- a/query.sql
+++ b/query.sql
@@ -1,4 +1,4 @@
 SELECT 1;

--- old comment
-SELECT 2;
+++ new marker
+SELECT 3;
--- trailing separator
- not a diff line
--- a/other.rs
+++ b/other.rs
@@ -1,1 +1,2 @@
 keep
+added_in_second
+ spurious trailing note
";
    let tricky_entry = TranscriptEntry::ToolExecution {
        call_id: "c_tricky".to_owned(),
        tool_name: "edit_file".to_owned(),
        header_summary: "Edit(query.sql)".to_owned(),
        input: Some(json!({"path": "query.sql"})),
        output_preview: String::new(),
        full_output: Some(tricky_diff.to_owned()),
        spill_path: None,
        original_output_bytes: None,
        loaded_spill_output: None,
        is_error: false,
        duration_ms: 40,
    };
    let tricky_header = render_entry_compact(&tricky_entry, 80, &theme, false)[0].to_string();
    assert!(tricky_header.contains("+3"), "{tricky_header}");
    assert!(tricky_header.contains("-2"), "{tricky_header}");
}
