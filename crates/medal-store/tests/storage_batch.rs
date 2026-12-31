use base64::{Engine as _, engine::general_purpose::STANDARD};
use medal_core::SessionStore;
use medal_protocol::{ContentBlock, EntryPayload, SessionEntry, SessionId};
use medal_store::JsonlSessionStore;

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

async fn rename(
    store: &JsonlSessionStore,
    id: SessionId,
    parent: &SessionEntry,
    title: &str,
) -> Result<SessionEntry> {
    let entry = SessionEntry::new(
        Some(parent.id),
        parent.timestamp_ms + 1,
        EntryPayload::SessionRenamed {
            title: title.into(),
        },
    );
    store.append(&id, &entry).await?;
    Ok(entry)
}

#[tokio::test]
async fn batches_summaries_but_persists_each_entry() -> Result {
    let dir = tempfile::tempdir()?;
    let store = JsonlSessionStore::new(dir.path());
    let (id, mut head) = create(&store).await?;
    let index = dir.path().join("index.json");
    let original = std::fs::read(&index)?;
    for i in 1..32 {
        head = rename(&store, id, &head, &i.to_string()).await?;
    }
    assert_eq!(std::fs::read(&index)?, original);
    assert_eq!(
        JsonlSessionStore::new(dir.path())
            .load_entries(&id)
            .await?
            .len(),
        32
    );
    rename(&store, id, &head, "32").await?;
    assert_ne!(std::fs::read(&index)?, original);
    assert_eq!(store.list_sessions().await?[0].title.as_deref(), Some("32"));
    Ok(())
}

#[tokio::test]
async fn recovers_after_process_exit_and_discards_stale_pending_update() -> Result {
    const DIR: &str = "MEDAL_TEST_CHILD_SESSION_DIR";
    const ID: &str = "MEDAL_TEST_CHILD_SESSION_ID";
    if let Some(path) = std::env::var_os(DIR) {
        let store = JsonlSessionStore::new(path);
        let id = std::env::var(ID)?.parse()?;
        let entries = store.load_entries(&id).await?;
        rename(&store, id, entries.last().ok_or("missing root")?, "child").await?;
        // Deliberately skip destructors and runtime shutdown.
        std::process::exit(0);
    }
    let dir = tempfile::tempdir()?;
    let store = JsonlSessionStore::new(dir.path());
    let (id, root) = create(&store).await?;
    let index = dir.path().join("index.json");
    let original = std::fs::read(&index)?;
    rename(&store, id, &root, "parent").await?;
    let child = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "recovers_after_process_exit_and_discards_stale_pending_update",
        ])
        .env(DIR, dir.path())
        .env(ID, id.to_string())
        .status()?;
    assert!(child.success());
    assert_eq!(std::fs::read(&index)?, original);
    let recovered = JsonlSessionStore::new(dir.path()).list_sessions().await?;
    assert_eq!(recovered[0].title.as_deref(), Some("child"));
    assert_eq!(recovered[0].entry_count, 3);
    let rebuilt = std::fs::read(&index)?;
    assert_eq!(store.list_sessions().await?, recovered);
    assert_eq!(std::fs::read(&index)?, rebuilt);
    Ok(())
}

fn image(parent: &SessionEntry, data: String) -> SessionEntry {
    SessionEntry::new(
        Some(parent.id),
        1,
        EntryPayload::UserMessage {
            content: vec![ContentBlock::image_base64("image/png", data)],
        },
    )
}

#[tokio::test]
async fn concurrent_identical_blobs_are_readable_and_bad_media_never_appends() -> Result {
    let dir = tempfile::tempdir()?;
    let store = JsonlSessionStore::new(dir.path());
    let (a, ra) = create(&store).await?;
    let (b, rb) = create(&store).await?;
    let bytes = vec![42; 1024 * 1024];
    let first = image(&ra, STANDARD.encode(&bytes));
    let second = image(&rb, STANDARD.encode(&bytes));
    tokio::try_join!(store.append(&a, &first), store.append(&b, &second))?;
    assert!(
        store
            .append(&a, &image(&first, "!".repeat(100_000)))
            .await
            .is_err()
    );
    let mut paths = Vec::new();
    for id in [a, b] {
        let entries = store.load_entries(&id).await?;
        assert_eq!(entries.len(), 2);
        let EntryPayload::UserMessage { content } = &entries[1].payload else {
            return Err("missing image".into());
        };
        let ContentBlock::Image { source, .. } = &content[0] else {
            return Err("missing source".into());
        };
        let medal_protocol::MediaSource::BlobRef {
            path: Some(path), ..
        } = source
        else {
            return Err("expected blob".into());
        };
        paths.push(path.clone());
        assert_eq!(store.blob_store().load_bytes(source)?, bytes);
    }
    assert_eq!(paths[0], paths[1]);
    assert_eq!(
        std::fs::read_dir(
            std::path::Path::new(&paths[0])
                .parent()
                .ok_or("missing bucket")?
        )?
        .count(),
        1
    );
    Ok(())
}

async fn finish_turn(store: &JsonlSessionStore, id: SessionId, head: &SessionEntry) -> Result {
    let response = SessionEntry::new(
        Some(head.id),
        head.timestamp_ms + 1,
        EntryPayload::AssistantMessage {
            turn_id: medal_protocol::TurnId::new(),
            content: vec![],
            usage: medal_protocol::TokenUsage::default(),
            stop_reason: medal_protocol::StopReason::EndTurn,
        },
    );
    store.append(&id, &response).await?;
    Ok(())
}

#[tokio::test]
async fn completed_response_publishes_summary_for_other_instances() -> Result {
    let dir = tempfile::tempdir()?;
    let store = JsonlSessionStore::new(dir.path());
    let (id, root) = create(&store).await?;
    let index = dir.path().join("index.json");
    let original = std::fs::read(&index)?;
    let head = rename(&store, id, &root, "ready").await?;
    finish_turn(&store, id, &head).await?;
    let published = std::fs::read(&index)?;
    assert_ne!(published, original);
    let list = JsonlSessionStore::new(dir.path()).list_sessions().await?;
    assert_eq!(list[0].entry_count, 3);
    assert_eq!(std::fs::read(&index)?, published);
    Ok(())
}

#[tokio::test]
async fn index_write_failure_does_not_fail_committed_append() -> Result {
    let dir = tempfile::tempdir()?;
    let index = dir.path().join("index.json");
    std::fs::create_dir(&index)?;
    let store = JsonlSessionStore::new(dir.path());
    let (id, root) = create(&store).await?;
    rename(&store, id, &root, "committed").await?;
    assert_eq!(store.load_entries(&id).await?.len(), 2);
    std::fs::remove_dir(&index)?;
    assert_eq!(
        store.list_sessions().await?[0].title.as_deref(),
        Some("committed")
    );
    assert!(index.is_file());
    Ok(())
}

// Valid JSON whitespace exercises the large snapshot path without thousands of fsyncs.
fn large_snapshot(dir: &std::path::Path) -> Result<Vec<u8>> {
    let mut bytes = br#"{"version":2,"entries":{}}"#.to_vec();
    bytes.resize(256 * 1024, b' ');
    std::fs::write(dir.join("index.json"), &bytes)?;
    Ok(bytes)
}

#[tokio::test]
async fn large_index_merges_concurrent_publications_across_processes() -> Result {
    const CHILD: &str = "MEDAL_TEST_INDEX_DELTA_DIR";
    if let Some(path) = std::env::var_os(CHILD) {
        create(&JsonlSessionStore::new(path)).await?;
        std::process::exit(0);
    }
    let dir = tempfile::tempdir()?;
    let original = large_snapshot(dir.path())?;
    let mut children = Vec::new();
    for _ in 0..4 {
        children.push(
            std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "large_index_merges_concurrent_publications_across_processes",
                ])
                .env(CHILD, dir.path())
                .spawn()?,
        );
    }
    for mut child in children {
        assert!(child.wait()?.success());
    }
    let store = JsonlSessionStore::new(dir.path());
    let sessions = store.list_sessions().await?;
    assert_eq!(sessions.len(), 4);
    // A missed publication would trigger log replay and rewrite the snapshot.
    let index = dir.path().join("index.json");
    let delta = dir.path().join("index.delta.json");
    assert_eq!(std::fs::read(&index)?, original);
    assert!(std::fs::metadata(&delta)?.len() <= 64 * 1024);
    store.delete_session(&sessions[0].id).await?;
    assert!(!delta.exists());
    let checkpoint = std::fs::read(&index)?;
    let remaining = JsonlSessionStore::new(dir.path()).list_sessions().await?;
    assert_eq!(remaining.len(), 3);
    assert!(remaining.iter().all(|m| m.id != sessions[0].id));
    assert_eq!(std::fs::read(&index)?, checkpoint);
    Ok(())
}

#[tokio::test]
async fn delta_coalesces_repeated_updates_and_checkpoints_on_overflow() -> Result {
    let dir = tempfile::tempdir()?;
    let original = large_snapshot(dir.path())?;
    let index = dir.path().join("index.json");
    let delta = dir.path().join("index.delta.json");
    let store = JsonlSessionStore::new(dir.path());
    let (a, mut head) = create(&store).await?;
    let (b, root) = create(&store).await?;
    for i in 0..3 {
        let next = JsonlSessionStore::new(dir.path());
        let title = format!("turn-{i}");
        head = rename(&next, a, &head, &title).await?;
        let metas = next.list_sessions().await?;
        assert_eq!(metas[0].title.as_ref(), Some(&title));
        assert_eq!(std::fs::read(&index)?, original);
        let value: serde_json::Value = serde_json::from_slice(&std::fs::read(&delta)?)?;
        assert_eq!(
            value["index"]["entries"]
                .as_object()
                .ok_or("missing entries")?
                .len(),
            2
        );
    }
    let title = "x".repeat(64 * 1024);
    let renamed = rename(&store, b, &root, &title).await?;
    finish_turn(&store, b, &renamed).await?;
    assert!(!delta.exists());
    let checkpoint = std::fs::read(&index)?;
    assert_ne!(checkpoint, original);
    let metas = store.list_sessions().await?;
    assert_eq!(metas.len(), 2);
    assert_eq!(metas[0].title.as_deref(), Some("turn-2"));
    assert_eq!(metas[1].title.as_ref(), Some(&title));
    assert_eq!(
        JsonlSessionStore::new(dir.path()).list_sessions().await?,
        metas
    );
    assert_eq!(std::fs::read(&index)?, checkpoint);
    Ok(())
}

#[tokio::test]
async fn damaged_or_obsolete_delta_replays_the_primary_log() -> Result {
    for failure in [
        "missing",
        "partial",
        "oversized",
        "snapshot-replaced",
        "write-error",
    ] {
        let dir = tempfile::tempdir()?;
        let mut original = large_snapshot(dir.path())?;
        let index = dir.path().join("index.json");
        let delta = dir.path().join("index.delta.json");
        if failure == "write-error" {
            std::fs::create_dir(&delta)?;
        }
        let store = JsonlSessionStore::new(dir.path());
        let (id, root) = create(&store).await?;
        assert_eq!(store.load_entries(&id).await?, [root]);
        match failure {
            "missing" => std::fs::remove_file(&delta)?,
            "partial" => std::fs::write(&delta, b"{")?,
            "oversized" => {
                let mut bytes = std::fs::read(&delta)?;
                bytes.resize(64 * 1024 + 1, b' ');
                std::fs::write(&delta, bytes)?;
            }
            "snapshot-replaced" => {
                original.push(b' ');
                std::fs::write(&index, &original)?;
            }
            _ => std::fs::remove_dir(&delta)?,
        }
        let list = JsonlSessionStore::new(dir.path()).list_sessions().await?;
        assert_eq!(list.len(), 1, "{failure}");
        assert_eq!(list[0].id, id);
        assert_ne!(std::fs::read(&index)?, original, "{failure}");
        assert!(!delta.exists());
    }
    Ok(())
}
