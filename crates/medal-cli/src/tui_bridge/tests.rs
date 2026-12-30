use std::path::Path;
use std::time::{Duration, Instant};

use medal_protocol::AgentEvent;
use medal_provider::ModelCatalog;
use medal_tui::TuiEvent;

use super::session_ops::*;
use super::slash::*;
use super::*;
use crate::commands::SlashCommandRegistry;
use crate::render::CommandSink;

use medal_core::{ContextBreakdown, HeuristicTokenEstimator};
use tempfile::tempdir;

#[test]
fn tui_command_sink_collects_notices_diffs_and_context_breakdowns() {
    let mut sink = TuiCommandSink::new(None, "/diff", true);
    sink.write_notice("working tree clean").unwrap();
    sink.write_plain("+++ a/src/lib.rs\n@@ -1 +1 @@\n+ok")
        .unwrap();
    sink.render_context_breakdown(&ContextBreakdown {
        context_window: 200_000,
        checkpoint_id: None,
        effective_input_limit: 191_808,
        compaction_trigger_tokens: 153_446,
        system_prompt_tokens: 500,
        tools_tokens: 1_000,
        compaction_summary_tokens: 0,
        messages_tokens: 2_000,
        total_estimated_tokens: 3_500,
        estimate_source: medal_core::TokenEstimateSource::Heuristic,
        utilization_percent: 2,
        active_entry_count: 4,
        active_message_count: 2,
        total_dag_entries: 4,
        needs_compaction: false,
    })
    .unwrap();

    let (evts, _) = sink.drain();
    assert_eq!(evts.len(), 3);
    assert!(matches!(
        evts[0],
        TuiEvent::Notice {
            is_error: false,
            ..
        }
    ));
    assert!(matches!(
        evts[1],
        TuiEvent::CommandReport { is_diff: true, .. }
    ));
    assert!(matches!(evts[2], TuiEvent::ContextBreakdown(_)));
    let _ = HeuristicTokenEstimator;
}

#[test]
fn history_round_trip_supports_multiline_and_v2_header() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.txt");
    let entries = vec![
        "first line".to_owned(),
        "line a\nline b".to_owned(),
        r#"printf("hi\n"); C:\Users\test\new"#.to_owned(),
        "trailing\\".to_owned(),
    ];
    save_history_lines(&path, &entries).unwrap();
    let loaded = load_history_lines(&path);
    assert_eq!(loaded, entries);
}

#[cfg(unix)]
#[test]
fn history_replaces_existing_file_privately() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    let path = dir.path().join("history.txt");
    std::fs::write(&path, "old").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let old = dir.path().join("old");
    std::fs::hard_link(&path, &old).unwrap();
    save_history_lines(&path, &["private".to_owned()]).unwrap();
    assert_eq!(std::fs::read_to_string(old).unwrap(), "old");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(load_history_lines(&path), ["private"]);
    assert_eq!(
        history_parent_dir(Path::new("bare_history.txt")),
        Path::new(".")
    );
    assert_eq!(
        history_parent_dir(Path::new("sub/bare_history.txt")),
        Path::new("sub")
    );
}

#[test]
fn registry_and_catalog_map_cleanly_for_tui_popups() {
    let reg = SlashCommandRegistry::build(Vec::new());
    let items = collect_slash_items(&reg);
    assert!(items.iter().any(|c| c.name == "model"));
    assert!(items.iter().any(|c| c.name == "rewind"));

    let catalog = ModelCatalog::builtin();
    let models = collect_model_options(&catalog);
    assert!(models.iter().any(|m| m.model_id == "claude-sonnet-5-6"));
}

#[test]
fn frame_pacer_throttles_streaming_deltas_and_allows_immediate_frames() {
    let t0 = Instant::now();
    let mut pacer = FramePacer::new(t0);
    // 16ms 窗口内纯流式事件延后合批，交互/状态边界事件立即渲染
    assert!(!pacer.should_render_now(false, t0 + Duration::from_millis(4)));
    assert!(pacer.should_render_now(true, t0 + Duration::from_millis(4)));
    assert!(pacer.should_render_now(false, t0 + FRAME_INTERVAL));

    pacer.dirty = true;
    pacer.mark_rendered(t0 + FRAME_INTERVAL);
    assert!(!pacer.dirty);

    let tid = medal_protocol::TurnId::new();
    assert!(is_streamable_agent_event(&AgentEvent::ModelTextDelta {
        turn_id: tid,
        delta: "hi".to_owned(),
    }));
    assert!(!is_streamable_agent_event(&AgentEvent::TurnStarted {
        turn_id: tid,
    }));
}
