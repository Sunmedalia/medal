//! Offline benchmark. Run one size and shape per process for independent peak RSS.
use clap::Parser;
use medal_cli::{
    auth::AuthStore,
    cli::Cli,
    config::resolve_config_with_auth,
    wiring::{build_provider_for_interactive, spawn_wired_session},
};
use medal_core::{
    ContextBudget, ContextProjector, HeuristicTokenEstimator, ProjectionConfig, SessionState,
    SessionStore, ThinkingMode, TokenEstimator, ToolRegistry,
};
use medal_protocol::{
    ContentBlock, EntryPayload, PolicyMode, SessionEntry, SessionId, StopReason, TokenUsage,
    TurnId, WireProtocol,
};
use medal_provider::ModelCatalog;
use medal_store::JsonlSessionStore;
use medal_tui::{
    StatusBarConfig, TuiConfig, TuiEvent, TuiSessionInfo, TuiState, hydrate_from_entries,
    render_fullscreen_workspace,
};
use ratatui::{buffer::Buffer, layout::Rect};
use std::{
    fs::File,
    hint::black_box,
    io::{BufWriter, Write},
    time::Instant,
};
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn fixture(n: usize, shape: &str) -> Result<Vec<SessionEntry>> {
    let mut entries = vec![SessionEntry::new(
        None,
        0,
        EntryPayload::SessionCreated {
            model: "deepseek-flash".into(),
            provider: None,
            system_prompt: "You are Medal.".into(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    )];
    let mut head = entries[0].id;
    for i in 1..n {
        let content = vec![ContentBlock::text(format!(
            "Message {i}: review the changes in the workspace and summarize the result."
        ))];
        let payload = if shape == "fork" && i == n / 2 {
            EntryPayload::BranchSwitched {
                target_entry_id: entries[n / 4].id,
            }
        } else if shape == "rewind" && i % 10 == 0 {
            EntryPayload::BranchSwitched {
                target_entry_id: entries[i - 2].id,
            }
        } else if shape == "compact" && i == n * 4 / 5 {
            EntryPayload::CompactionCheckpoint {
                summary: "Earlier work summarized".into(),
                covers_up_to: head,
                original_entry_count: i - 1,
                estimated_tokens: 8,
                usage: TokenUsage::default(),
            }
        } else if i % 2 == 1 {
            EntryPayload::UserMessage { content }
        } else {
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content,
                usage: TokenUsage::default(),
                stop_reason: StopReason::EndTurn,
            }
        };
        let entry = SessionEntry::new(Some(head), i64::try_from(i)?, payload);
        head = if let EntryPayload::BranchSwitched { target_entry_id } = entry.payload {
            target_entry_id
        } else {
            entry.id
        };
        entries.push(entry);
    }
    Ok(entries)
}
fn frame_state(use_color: bool, git_branch: Option<&str>) -> TuiState {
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
    TuiState::new(cfg, sess, Vec::new(), Vec::new(), 120)
}
fn first_frame(entries: &[SessionEntry]) -> Buffer {
    let mut ui = frame_state(true, None);
    ui.apply_tui_event(
        TuiEvent::SyncTranscript(hydrate_from_entries(entries, None)),
        120,
    );
    let area = Rect::new(0, 0, 120, 40);
    let mut buf = Buffer::empty(area);
    black_box(render_fullscreen_workspace(&mut ui, area, &mut buf));
    buf
}

fn parse_args() -> Result<(usize, String, usize)> {
    let mut args = std::env::args().skip(1);
    let n: usize = args.next().ok_or("size")?.parse()?;
    let shape = args.next().ok_or("linear|fork|rewind|compact")?;
    let samples: usize = args.next().unwrap_or_else(|| "21".into()).parse()?;
    if n < 10 || !matches!(shape.as_str(), "linear" | "fork" | "rewind" | "compact") || samples == 0
    {
        return Err("invalid benchmark arguments".into());
    }
    Ok((n, shape, samples))
}

fn write_log(root: &std::path::Path, id: SessionId, entries: &[SessionEntry]) -> Result {
    let mut log = BufWriter::new(File::create(root.join(format!("{id}.jsonl")))?);
    for entry in entries {
        serde_json::to_writer(&mut log, entry)?;
        writeln!(log)?;
    }
    drop(log.into_inner()?);
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result {
    let (n, shape, samples) = parse_args()?;
    let dir = tempfile::tempdir()?;
    let root = dir.path();
    let id = SessionId::new();
    let store = JsonlSessionStore::new(root);
    let entries = fixture(n, &shape)?;
    write_log(root, id, &entries)?;
    let state = SessionState::from_entries(id, entries)?;
    let tools = ToolRegistry::new();
    let mut cli = Cli::try_parse_from(["medal", "--no-sandbox", "--model", "deepseek-flash"])?;
    cli.workspace = root.into();
    cli.session_dir = Some(root.into());
    let mut cfg = resolve_config_with_auth(
        &cli,
        None,
        None,
        &ModelCatalog::builtin(),
        false,
        &AuthStore::default(),
        |_| None,
    )?;
    cfg.medal_home = root.into();
    let (provider, _) = build_provider_for_interactive(&cfg)?;
    let wired = spawn_wired_session(&cfg, provider, Some(id), None).await?;
    let handle = &wired.handle;
    let branch = handle.active_branch().await?;
    macro_rules! measure {
        ($name:literal,$op:expr $(,setup=$setup:expr)?) => {{
            let mut times = Vec::new();
            for i in 0..=samples {
                $($setup;)?
                let start = Instant::now();
                let _result = black_box($op);
                let elapsed = start.elapsed().as_nanos();

                if i != 0 {
                    times.push(elapsed);
                }
            }
            times.sort_unstable();
            println!(
                "{n},{shape},{},{},{}",
                $name,
                times[samples.div_ceil(2) - 1],
                times[(samples * 95).div_ceil(100) - 1]
            );
        }};
    }
    measure!("count_via_rewind_points", state.rewind_points()?.len());
    measure!("active_turn_count", black_box(&state).user_turn_count());
    measure!("branch_state", handle.branch_state().await?);
    measure!("policy_mode", handle.policy_mode().await?);
    measure!("snapshot", handle.snapshot().await?);
    measure!("status", handle.status().await?);
    measure!(
        "project",
        ContextProjector::project(
            &state,
            &tools,
            &ContextBudget::default(),
            &HeuristicTokenEstimator,
            &ProjectionConfig::default()
        )?
    );
    let projected = ContextProjector::project(
        &state,
        &tools,
        &ContextBudget::default(),
        &HeuristicTokenEstimator,
        &ProjectionConfig::default(),
    )?;
    measure!(
        "estimate",
        HeuristicTokenEstimator.estimate_request(&projected.request)
    );
    drop(projected);
    measure!(
        "restore",
        SessionState::from_entries(id, store.load_entries(&id).await?)?
    );
    if shape == "rewind" {
        let mut replay_entries;
        measure!(
            "replay",
            SessionState::from_entries(id, replay_entries)?,
            setup = replay_entries = store.load_entries(&id).await?
        );
    }
    measure!("frame", first_frame(&branch));
    measure!("append", handle.rename_confirmed("benchmark").await?);
    measure!(
        "status_after_append",
        handle.status().await?,
        setup = handle.rename_confirmed("invalidate").await?
    );
    wired.shutdown().await;
    Ok(())
}
