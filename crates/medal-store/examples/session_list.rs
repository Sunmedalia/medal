//! Compare warm listing, recent results and a unique prefix on real JSONL files.
use std::time::{Duration, Instant};

use medal_core::SessionStore;
use medal_protocol::{EntryPayload, SessionEntry, SessionId};
use medal_store::JsonlSessionStore;

fn report(name: &str, mut times: Vec<Duration>) {
    times.sort_unstable();
    println!("{name}_p50_us={}", times[times.len() / 2].as_micros());
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let store = JsonlSessionStore::new(dir.path());
    let n = 5000u32;
    for i in 0..n {
        let id = format!("{i:08x}-0000-7000-8000-000000000000").parse::<SessionId>()?;
        let root = SessionEntry::new(
            None,
            i64::from(i),
            EntryPayload::SessionCreated {
                model: "offline".into(),
                provider: Some("local".into()),
                system_prompt: "bench".into(),
                workspace_root: Some(format!("/workspace/{}", i % 5)),
                thinking: None,
                policy_mode: None,
            },
        );
        let mut bytes = serde_json::to_vec(&root)?;
        bytes.push(b'\n');
        std::fs::write(dir.path().join(format!("{id}.jsonl")), bytes)?;
    }
    assert_eq!(store.list_sessions().await?.len(), n as usize);
    let prefix = "000000AB";
    let mut full = Vec::new();
    let mut recent = Vec::new();
    let mut lookup = Vec::new();
    for i in 0..12 {
        let start = Instant::now();
        let list = store.list_sessions().await?;
        let t1 = start.elapsed();
        assert_eq!(list.len(), n as usize);
        drop(list);
        let start = Instant::now();
        let (_, top) = store
            .recent_sessions(10, |m| m.workspace_root.as_deref() == Some("/workspace/2"))
            .await?;
        let t2 = start.elapsed();
        assert_eq!(top.len(), 10);
        assert_eq!(top[0].updated_at_ms, 4997);
        let start = Instant::now();
        let ids = store.session_ids_by_prefix(prefix).await?;
        let t3 = start.elapsed();
        assert_eq!(ids.len(), 1);
        assert!(ids[0].to_string().starts_with("000000ab"));
        if i > 0 {
            full.push(t1);
            recent.push(t2);
            lookup.push(t3);
        }
    }
    report("full", full);
    report("recent", recent);
    report("prefix", lookup);
    Ok(())
}
