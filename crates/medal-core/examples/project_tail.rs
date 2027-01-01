//! Offline projection benchmark. Keep the live tail constant as covered history grows.
//! Run with `cargo run --release --locked -p medal-core --example project_tail`.
use medal_core::{
    ContextBudget, ContextProjector, HeuristicTokenEstimator, ProjectionConfig, SessionState,
    ToolRegistry,
};
use medal_protocol::{ContentBlock, EntryPayload, SessionEntry, SessionId, TokenUsage};
use std::{error::Error, hint::black_box, time::Instant};

fn fixture(covered: usize, tail: usize) -> Result<SessionState, Box<dyn Error>> {
    let mut state = SessionState::new(SessionId::new());
    state.apply(SessionEntry::new(
        None,
        0,
        EntryPayload::SessionCreated {
            model: "test".into(),
            provider: None,
            system_prompt: "Review this change.".into(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    ))?;
    for i in 0..covered + tail {
        if i == covered && covered > 0 {
            state.apply(SessionEntry::new(
                state.head(),
                0,
                EntryPayload::CompactionCheckpoint {
                    summary: "Previously reviewed changes.".into(),
                    covers_up_to: state.head().ok_or("missing head")?,
                    original_entry_count: covered,
                    estimated_tokens: 8,
                    usage: TokenUsage::default(),
                },
            ))?;
        }
        state.apply(SessionEntry::new(
            state.head(),
            0,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text(format!("Review file {i}."))],
            },
        ))?;
    }
    Ok(state)
}

fn main() -> Result<(), Box<dyn Error>> {
    let tools = ToolRegistry::new();
    let config = ProjectionConfig::default();
    let budget = ContextBudget::default();
    println!("covered,tail,p50_ns,p95_ns");
    for (covered, tail) in [
        (0, 1_000),
        (100, 32),
        (1_000, 32),
        (10_000, 32),
        (100_000, 32),
    ] {
        let state = fixture(covered, tail)?;
        let project = || {
            ContextProjector::project(
                black_box(&state),
                &tools,
                &budget,
                &HeuristicTokenEstimator,
                &config,
            )
        };
        assert_eq!(project()?.message_count, tail + usize::from(covered > 0));
        let mut samples = Vec::new();
        for _ in 0..101 {
            let start = Instant::now();
            let projected = black_box(project()?);
            samples.push(start.elapsed().as_nanos());
            drop(projected);
        }
        samples.sort_unstable();
        println!("{covered},{tail},{},{}", samples[50], samples[95]);
    }
    Ok(())
}
