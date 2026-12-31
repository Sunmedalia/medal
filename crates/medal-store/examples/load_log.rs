//! Offline JSONL load benchmark. Run in a fresh process to measure peak RSS.
use std::io::{BufWriter, Write};
use std::time::Instant;

use medal_core::SessionStore;
use medal_protocol::{ContentBlock, EntryPayload, SessionEntry, SessionId};
use medal_store::JsonlSessionStore;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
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
    let file = std::fs::File::create(dir.path().join(format!("{id}.jsonl")))?;
    let mut log = BufWriter::new(file);
    serde_json::to_writer(&mut log, &root)?;
    writeln!(log)?;
    let mut head = root.id;
    for i in 1..=8192 {
        let row = SessionEntry::new(
            Some(head),
            i,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("a".repeat(8192))],
            },
        );
        serde_json::to_writer(&mut log, &row)?;
        writeln!(log)?;
        head = row.id;
    }
    let bytes = log.into_inner()?.metadata()?.len();
    let store = JsonlSessionStore::new(dir.path());
    let mut times = Vec::new();
    for i in 0..12 {
        let start = Instant::now();
        let entries = store.load_entries(&id).await?;
        let elapsed = start.elapsed();
        assert_eq!(entries.len(), 8193);
        assert_eq!(entries.last().map(|e| e.id), Some(head));
        if i != 0 {
            times.push(elapsed);
        }
    }
    times.sort_unstable();
    println!("bytes={bytes} p50={:?} p95={:?}", times[5], times[10]);
    Ok(())
}
