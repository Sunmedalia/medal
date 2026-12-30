//! Measure durable appends and interference on a single-thread Tokio runtime.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use medal_core::SessionStore;
use medal_protocol::{ContentBlock, EntryPayload, SessionEntry, SessionId};
use medal_store::JsonlSessionStore;
use std::time::{Duration, Instant};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn create(store: &JsonlSessionStore) -> Result<(SessionId, SessionEntry)> {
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
    store.append(&id, &root).await?;
    Ok((id, root))
}

fn report(name: &str, mut values: Vec<Duration>) {
    values.sort_unstable();
    let n = values.len();
    println!(
        "{name},{n},{},{}",
        values[n.div_ceil(2) - 1].as_micros(),
        values[(n * 95).div_ceil(100) - 1].as_micros()
    );
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result {
    let dir = tempfile::tempdir()?;
    let store = JsonlSessionStore::new(dir.path());
    let (other, _) = create(&store).await?;
    let (id, root) = create(&store).await?;
    let mut head = root.id;
    let mut small = Vec::new();
    for i in 1..=128 {
        let entry = SessionEntry::new(
            Some(head),
            i,
            EntryPayload::SessionRenamed {
                title: i.to_string(),
            },
        );
        let start = Instant::now();
        store.append(&id, &entry).await?;
        small.push(start.elapsed());
        head = entry.id;
    }
    let start = Instant::now();
    assert_eq!(store.list_sessions().await?.len(), 2);
    let list = start.elapsed();
    println!("operation,samples,p50_us,p95_us");
    report("append", small);
    report("list_after_burst", vec![list]);
    let mut save = Vec::new();
    let mut probe = Vec::new();
    let mut dispatch = Vec::new();
    for i in 0_u8..=21 {
        // Distinct 8 MiB inputs avoid hitting the content-addressed cache.
        let encoded = STANDARD.encode(vec![i; 8 * 1024 * 1024]);
        let entry = SessionEntry::new(
            Some(head),
            200 + i64::from(i),
            EntryPayload::UserMessage {
                content: vec![ContentBlock::image_base64("image/png", encoded)],
            },
        );
        let start = Instant::now();
        let (saved, read) = tokio::join!(biased;
            async {store.append(&id,&entry).await.map(|()|start.elapsed())},
            async {
                let first_poll=start.elapsed();
                store.load_entries(&other).await.map(|_|(first_poll,start.elapsed()))
            }
        );
        let elapsed = saved?;
        let (first, loaded) = read?;
        if i != 0 {
            save.push(elapsed);
            dispatch.push(first);
            probe.push(loaded);
        }
        head = entry.id;
    }
    report("save_8mib", save);
    report("other_first_poll", dispatch);
    report("other_read", probe);
    Ok(())
}
