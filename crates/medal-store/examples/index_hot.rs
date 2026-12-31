//! Measure the first append after publishing a turn, separately from the next flush.
use medal_core::SessionStore;
use medal_protocol::{
    ContentBlock, EntryPayload, SessionEntry, SessionId, StopReason, TokenUsage, TurnId,
};
use medal_store::JsonlSessionStore;
use std::time::Instant;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let count = std::env::args()
        .nth(1)
        .map_or(Ok(5000usize), |arg| arg.parse())?;
    assert!(count > 0);
    let dir = tempfile::tempdir()?;
    let store = JsonlSessionStore::new(dir.path());
    let id = SessionId::new();
    let root = SessionEntry::new(
        None,
        0,
        EntryPayload::SessionCreated {
            model: "offline".into(),
            provider: None,
            system_prompt: "bench".into(),
            workspace_root: None,
            thinking: None,
            policy_mode: None,
        },
    );
    let mut bytes = serde_json::to_vec(&root)?;
    bytes.push(b'\n');
    for _ in 1..count {
        std::fs::write(
            dir.path().join(format!("{}.jsonl", SessionId::new())),
            &bytes,
        )?;
    }
    assert_eq!(store.list_sessions().await?.len(), count - 1);
    store.append(&id, &root).await?;
    let mut head = root.id;
    let mut first = Vec::new();
    let mut flush = Vec::new();
    for i in 0..12 {
        let user = SessionEntry::new(
            Some(head),
            2 * i + 1,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("hello")],
            },
        );
        let reply = SessionEntry::new(
            Some(user.id),
            2 * i + 2,
            EntryPayload::AssistantMessage {
                turn_id: TurnId::new(),
                content: vec![ContentBlock::text("ok")],
                usage: TokenUsage::default(),
                stop_reason: StopReason::EndTurn,
            },
        );
        let start = Instant::now();
        store.append(&id, &user).await?;
        let elapsed = start.elapsed();
        let start = Instant::now();
        store.append(&id, &reply).await?;
        if i > 0 {
            first.push(elapsed);
            flush.push(start.elapsed());
        }
        head = reply.id;
    }
    let delta = dir.path().join("index.delta.json");
    let published = if delta.exists() {
        delta
    } else {
        dir.path().join("index.json")
    };
    let bytes = std::fs::metadata(published)?.len();
    let sessions = JsonlSessionStore::new(dir.path()).list_sessions().await?;
    assert_eq!(sessions.len(), count);
    assert_eq!(sessions[0].id, id);
    assert_eq!(sessions[0].entry_count, 25);
    first.sort_unstable();
    flush.sort_unstable();
    println!(
        "sessions={count} first_p50_us={} flush_p50_us={} published_file_bytes={bytes}",
        first[5].as_micros(),
        flush[5].as_micros()
    );
    Ok(())
}
