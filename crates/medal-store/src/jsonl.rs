//! 崩溃安全的只追加 JSONL 文件存储后端（`<root_dir>/<session_id>.jsonl`）。
//!
//! # 工程要点
//! 1. **按会话粒度加锁**：为每个 `SessionId` 维护独立异步互斥锁，序列化并发追加写入与读取，
//!    既避免不同会话互相阻塞，又杜绝同一文件交错写导致 JSON 行撕裂；
//! 2. **崩溃恢复（Truncated Tail Recovery）**：若进程在写最后一行半途崩溃掉电，默认允许
//!    忽略最后一条不完整 JSON 行并发出 `tracing::warn!`；但若中间行损坏则返回
//!    [`StoreError::CorruptedLog`]，绝不静默丢弃历史数据。

use std::collections::HashMap;
use std::io::{ErrorKind, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{SessionStore, StoreError};
use medal_protocol::{EntryPayload, SessionEntry, SessionId, SessionMeta};
use tokio::fs::{self, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::blob::{DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES, FileBlobStore};
use crate::{build_session_meta, sort_sessions_desc};

/// 基于本地目录的只追加 JSONL [`SessionStore`] 实现。
#[derive(Debug)]
pub struct JsonlSessionStore {
    root_dir: PathBuf,
    recover_truncated_tail: bool,
    session_locks: Mutex<HashMap<SessionId, Arc<Mutex<()>>>>,
}

impl JsonlSessionStore {
    /// 创建指向指定目录的 [`JsonlSessionStore`]（默认开启尾部崩溃残缺行恢复）。
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
            recover_truncated_tail: true,
            session_locks: Mutex::new(HashMap::new()),
        }
    }

    /// 配置是否在读取日志时忽略最后一行未写完的残缺 JSON（默认 `true`）。
    #[must_use]
    pub fn with_recover_truncated_tail(mut self, enabled: bool) -> Self {
        self.recover_truncated_tail = enabled;
        self
    }

    /// 返回存储根目录路径。
    pub fn root_dir(&self) -> &std::path::Path {
        &self.root_dir
    }

    /// 返回关联的多模态外置 Blob 存储（`<root_dir>/blobs`）。
    pub fn blob_store(&self) -> FileBlobStore {
        FileBlobStore::new(self.root_dir.join("blobs"))
    }

    fn session_file_path(&self, session_id: &SessionId) -> PathBuf {
        self.root_dir.join(format!("{session_id}.jsonl"))
    }

    async fn lock_for(&self, session_id: SessionId) -> Arc<Mutex<()>> {
        let mut map = self.session_locks.lock().await;
        Arc::clone(
            map.entry(session_id)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    // 返回可恢复的记录及完整前缀字节数。按字节分行，允许断电发生在 UTF-8 字符内部。
    fn parse_jsonl(
        &self,
        session_id: &SessionId,
        raw: &[u8],
    ) -> Result<(Vec<SessionEntry>, usize), StoreError> {
        let mut entries = Vec::new();
        let mut offset = 0;
        for (idx, line) in raw.split_inclusive(|b| *b == b'\n').enumerate() {
            if !line.iter().all(u8::is_ascii_whitespace) {
                match serde_json::from_slice::<SessionEntry>(line) {
                    Ok(entry) => entries.push(entry),
                    Err(err)
                        if self.recover_truncated_tail
                            && !line.ends_with(b"\n")
                            && err.is_eof() =>
                    {
                        tracing::warn!(%session_id, line = idx + 1, error = %err,
                            "ignoring truncated trailing JSONL record during session recovery");
                        break;
                    }
                    Err(err) => {
                        return Err(StoreError::CorruptedLog {
                            line: idx + 1,
                            message: err.to_string(),
                        });
                    }
                }
            }
            offset += line.len();
        }
        Ok((entries, offset))
    }

    // 在同一会话写锁下修复尾部。正常路径只检查最后一个字节，纯读取永不修改日志。
    async fn prepare_append(
        &self,
        file: &mut fs::File,
        session_id: &SessionId,
    ) -> Result<(), StoreError> {
        let io_error = |err: std::io::Error| StoreError::Io {
            message: format!("failed to prepare session '{session_id}' for append: {err}"),
        };
        if file.metadata().await.map_err(io_error)?.len() == 0 {
            return Ok(());
        }
        file.seek(SeekFrom::End(-1)).await.map_err(io_error)?;
        if file.read_u8().await.map_err(io_error)? == b'\n' {
            return Ok(());
        }

        file.rewind().await.map_err(io_error)?;
        let mut raw = Vec::new();
        file.read_to_end(&mut raw).await.map_err(io_error)?;
        let (_, valid_len) = self.parse_jsonl(session_id, &raw)?;
        if valid_len < raw.len() {
            file.set_len(valid_len as u64).await.map_err(io_error)?;
        } else {
            // 最后一条 JSON 已完整写入，只缺换行符。
            file.write_all(b"\n").await.map_err(io_error)?;
        }
        Ok(())
    }
}

#[async_trait]
impl SessionStore for JsonlSessionStore {
    async fn append(&self, session_id: &SessionId, entry: &SessionEntry) -> Result<(), StoreError> {
        let mut owned_entry = entry.clone();
        let blob_store = self.blob_store();
        match &mut owned_entry.payload {
            EntryPayload::UserMessage { content }
            | EntryPayload::AssistantMessage { content, .. } => {
                let _ = blob_store
                    .offload_content_blocks(content, DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES)?;
            }
            EntryPayload::ToolResults { results, .. } => {
                let _ = blob_store
                    .offload_content_blocks(results, DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES)?;
            }
            _ => {}
        }

        let mut serialized =
            serde_json::to_string(&owned_entry).map_err(|err| StoreError::Serialization {
                message: err.to_string(),
            })?;
        serialized.push('\n');

        let session_lock = self.lock_for(*session_id).await;
        let _guard = session_lock.lock().await;

        fs::create_dir_all(&self.root_dir)
            .await
            .map_err(|err| StoreError::Io {
                message: format!(
                    "failed to create session directory '{}': {err}",
                    self.root_dir.display()
                ),
            })?;

        let path = self.session_file_path(session_id);
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(&path)
            .await
            .map_err(|err| StoreError::Io {
                message: format!("failed to open '{}': {err}", path.display()),
            })?;

        self.prepare_append(&mut file, session_id).await?;
        file.write_all(serialized.as_bytes())
            .await
            .map_err(|err| StoreError::Io {
                message: format!("failed to append to '{}': {err}", path.display()),
            })?;
        file.flush().await.map_err(|err| StoreError::Io {
            message: format!("failed to flush '{}': {err}", path.display()),
        })?;
        file.sync_data().await.map_err(|err| StoreError::Io {
            message: format!("failed to sync '{}': {err}", path.display()),
        })?;

        Ok(())
    }

    async fn load_entries(&self, session_id: &SessionId) -> Result<Vec<SessionEntry>, StoreError> {
        let session_lock = self.lock_for(*session_id).await;
        let _guard = session_lock.lock().await;

        let path = self.session_file_path(session_id);
        let raw = match fs::read(&path).await {
            Ok(content) => content,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Err(StoreError::SessionNotFound(*session_id));
            }
            Err(err) => {
                return Err(StoreError::Io {
                    message: format!("failed to read '{}': {err}", path.display()),
                });
            }
        };

        self.parse_jsonl(session_id, &raw)
            .map(|(entries, _)| entries)
    }

    async fn list_sessions(&self) -> Result<Vec<SessionMeta>, StoreError> {
        let mut dir = match fs::read_dir(&self.root_dir).await {
            Ok(rd) => rd,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(StoreError::Io {
                    message: format!(
                        "failed to scan session directory '{}': {err}",
                        self.root_dir.display()
                    ),
                });
            }
        };

        let mut metas = Vec::new();
        while let Some(dir_entry) = dir.next_entry().await.map_err(|err| StoreError::Io {
            message: format!("failed to read directory entry: {err}"),
        })? {
            let path = dir_entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let Ok(session_id) = stem.parse::<SessionId>() else {
                continue;
            };
            let entries = self.load_entries(&session_id).await?;
            if let Some(meta) = build_session_meta(session_id, &entries) {
                metas.push(meta);
            }
        }

        sort_sessions_desc(&mut metas);
        Ok(metas)
    }
}

#[cfg(test)]
mod tests {
    use medal_protocol::{ContentBlock, EntryPayload};
    use tempfile::tempdir;

    use super::*;

    #[tokio::test]
    async fn jsonl_store_round_trip_and_lists_sessions() {
        let dir = tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let s1 = SessionId::new();
        let s2 = SessionId::new();

        let e1 = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-4".to_owned(),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/tmp/repo-a".to_owned()),
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            1_500,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("build medal harness")],
            },
        );
        let s2_root = SessionEntry::new(
            None,
            2_000,
            EntryPayload::SessionCreated {
                model: "gpt-4.1".to_owned(),
                system_prompt: "sys".to_owned(),
                workspace_root: None,
            },
        );

        store.append(&s1, &e1).await.unwrap();
        store.append(&s1, &e2).await.unwrap();
        store.append(&s2, &s2_root).await.unwrap();

        let loaded = store.load_entries(&s1).await.unwrap();
        assert_eq!(loaded, vec![e1, e2]);

        let sessions = store.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].id, s2);
        assert_eq!(sessions[1].id, s1);
        assert_eq!(sessions[1].title.as_deref(), Some("build medal harness"));
    }

    #[tokio::test]
    async fn jsonl_store_recovers_truncated_tail_but_rejects_middle_corruption() {
        let dir = tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let sid = SessionId::new();

        let e1 = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "m".to_owned(),
                system_prompt: "s".to_owned(),
                workspace_root: None,
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            2_000,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("hello")],
            },
        );

        store.append(&sid, &e1).await.unwrap();
        // 模拟进程掉电留下半条残缺 JSON 行
        let path = store.session_file_path(&sid);
        let mut raw = fs::read_to_string(&path).await.unwrap();
        raw.push_str(r#"{"schema_version":1,"id":"broken"#);
        fs::write(&path, &raw).await.unwrap();

        let recovered = store.load_entries(&sid).await.unwrap();
        assert_eq!(recovered, vec![e1.clone()]);

        // 关闭尾部恢复开关则严格报错
        let strict_store = JsonlSessionStore::new(dir.path()).with_recover_truncated_tail(false);
        assert!(matches!(
            strict_store.load_entries(&sid).await,
            Err(StoreError::CorruptedLog { line: 2, .. })
        ));

        assert!(strict_store.append(&sid, &e2).await.is_err());
        store.append(&sid, &e2).await.unwrap();
        assert_eq!(
            strict_store.load_entries(&sid).await.unwrap(),
            vec![e1.clone(), e2.clone()]
        );

        let valid = serde_json::to_vec(&e1).unwrap();
        let mut broken = valid.clone();
        broken.extend_from_slice(b"\n{\"schema_version\":1,\"id\":\"\xe4\xb8");
        for input in [valid, broken] {
            fs::write(&path, input).await.unwrap();
            assert_eq!(store.load_entries(&sid).await.unwrap(), vec![e1.clone()]);
            store.append(&sid, &e2).await.unwrap();
            assert_eq!(
                strict_store.load_entries(&sid).await.unwrap(),
                vec![e1.clone(), e2.clone()]
            );
        }

        // 中间行损坏即使开启尾部恢复也必须报错
        let mut with_middle_corruption = serde_json::to_string(&e1).unwrap();
        with_middle_corruption.push('\n');
        with_middle_corruption.push_str("corrupted-middle-line\n");
        with_middle_corruption.push_str(&serde_json::to_string(&e2).unwrap());
        with_middle_corruption.push('\n');
        fs::write(&path, with_middle_corruption).await.unwrap();

        assert!(matches!(
            store.load_entries(&sid).await,
            Err(StoreError::CorruptedLog { line: 2, .. })
        ));
    }

    #[tokio::test]
    async fn missing_session_and_empty_dir_behave_cleanly() {
        let dir = tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path().join("nonexistent"));

        assert_eq!(store.list_sessions().await.unwrap(), Vec::new());
        assert!(matches!(
            store.load_entries(&SessionId::new()).await,
            Err(StoreError::SessionNotFound(_))
        ));
    }

    #[tokio::test]
    async fn session_meta_tracks_latest_model_rename_and_workspace_root() {
        let dir = tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let sid = SessionId::new();

        let e1 = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/work/medal".to_owned()),
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            200,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("initial prompt")],
            },
        );
        let e3 = SessionEntry::new(
            Some(e2.id),
            300,
            EntryPayload::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "gpt-6.3-astra".to_owned(),
            },
        );
        let e4 = SessionEntry::new(
            Some(e3.id),
            400,
            EntryPayload::SessionRenamed {
                title: "custom session title".to_owned(),
            },
        );
        for e in [&e1, &e2, &e3, &e4] {
            store.append(&sid, e).await.unwrap();
        }

        let metas = store.list_sessions().await.unwrap();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].model, "gpt-6.3-astra");
        assert_eq!(metas[0].title.as_deref(), Some("custom session title"));
        assert_eq!(metas[0].workspace_root.as_deref(), Some("/work/medal"));
    }
}
