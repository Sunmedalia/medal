//! 崩溃安全的只追加 JSONL 文件存储后端（`<root_dir>/<session_id>.jsonl`）。
//!
//! # 工程要点
//! 1. **进程内弱引用锁 + 跨进程 OS 文件锁**：进程内使用 `HashMap<SessionId, Weak<Mutex<()>>>`
//!    自动回收不再活跃的会话锁避免内存泄漏；磁盘 I/O 通过 `fd-lock` 对会话文件加 OS 级读写锁
//!    （追加写入独占锁、读取共享锁），防止多进程并发交错写或破坏尾部截断恢复；
//! 2. **崩溃恢复（Truncated & NUL Tail Recovery）**：若进程在写最后一行半途崩溃或掉电留下
//!    尾部 `\0` 零字节块，默认忽略最后一条不完整/含 `\0` 尾行并在下次追加时安全截断回最近合法换行边界；
//!    若中间行损坏或 `schema_version` 不兼容则返回 [`StoreError::CorruptedLog`]；
//! 3. **Sidecar 元数据索引与单文件容错**：`list_sessions()` 合并原子发布的快照和增量文件，快照为 `index.json`，
//!    按 `(mtime_secs, mtime_nanos, size)` 命中缓存，且单个损坏或版本不兼容文件仅记录告警跳过，
//!    不影响其他健康会话的展示；新建会话文件后对父目录执行尽力而为的 `fsync`。

mod codec;
mod lock;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use medal_core::{SessionStore, SessionWriteLock, StoreError};
use medal_protocol::{EntryPayload, SessionEntry, SessionId, SessionMeta};
use tokio::sync::Mutex;

use self::codec::{append_entry_blocking, load_entries_blocking, scan_session_dir};
use self::lock::{
    acquire_session_write_lock_blocking, acquire_unleased_append_guard_blocking,
    canonical_lock_path, lock_matches_session,
};
use crate::blob::{DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES, FileBlobStore};
use crate::index::{
    FileStamp, IndexBatch, IndexLoadState, IndexedSession, SessionIndex, persist_scanned_index,
    session_file_key, sync_dir_best_effort,
};
use crate::{build_session_meta_with_head, sort_sessions_desc};

/// 基于本地目录的只追加 JSONL [`SessionStore`] 实现。
#[derive(Debug)]
pub struct JsonlSessionStore {
    root_dir: PathBuf,
    recover_truncated_tail: bool,
    blob_store: Option<FileBlobStore>,
    session_locks: Mutex<HashMap<SessionId, Weak<Mutex<()>>>>,
    index: Arc<std::sync::Mutex<IndexBatch>>,
    #[cfg(test)]
    parse_count: Arc<AtomicUsize>,
}

impl JsonlSessionStore {
    /// 创建指向指定目录的 [`JsonlSessionStore`]（默认开启尾部崩溃残缺行恢复）。
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
            recover_truncated_tail: true,
            blob_store: None,
            session_locks: Mutex::new(HashMap::new()),
            index: Arc::default(),
            #[cfg(test)]
            parse_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 配置是否在读取日志时忽略最后一行未写完或含掉电 `\0` 块的残缺 JSON（默认 `true`）。
    #[must_use]
    pub fn with_recover_truncated_tail(mut self, enabled: bool) -> Self {
        self.recover_truncated_tail = enabled;
        self
    }

    /// 注入自定义多模态外置 [`FileBlobStore`]（默认落盘在 `<root_dir>/blobs`）。
    #[must_use]
    pub fn with_blob_store(mut self, blob_store: FileBlobStore) -> Self {
        self.blob_store = Some(blob_store);
        self
    }

    /// 返回存储根目录路径。
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// 返回关联的多模态外置 Blob 存储（默认 `<root_dir>/blobs`）。
    pub fn blob_store(&self) -> FileBlobStore {
        self.blob_store
            .clone()
            .unwrap_or_else(|| FileBlobStore::new(self.root_dir.join("blobs")))
    }

    fn session_file_path(&self, session_id: &SessionId) -> PathBuf {
        self.root_dir.join(session_file_key(session_id))
    }

    async fn lock_for(&self, session_id: SessionId) -> Arc<Mutex<()>> {
        let mut map = self.session_locks.lock().await;
        map.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = map.get(&session_id).and_then(Weak::upgrade) {
            return existing;
        }
        let lock = Arc::new(Mutex::new(()));
        map.insert(session_id, Arc::downgrade(&lock));
        lock
    }

    async fn load_entries_with_stamp(
        &self,
        session_id: &SessionId,
    ) -> Result<(Vec<SessionEntry>, FileStamp), StoreError> {
        let session_lock = self.lock_for(*session_id).await;
        let _guard = session_lock.lock().await;

        let path = self.session_file_path(session_id);
        let sid = *session_id;
        let recover = self.recover_truncated_tail;
        #[cfg(test)]
        let parse_count = Arc::clone(&self.parse_count);

        tokio::task::spawn_blocking(move || {
            load_entries_blocking(
                &path,
                &sid,
                recover,
                #[cfg(test)]
                &parse_count,
            )
        })
        .await
        .map_err(|err| StoreError::Io {
            message: format!("blocking read task failed for session '{session_id}': {err}"),
        })?
    }

    async fn append_inner(
        &self,
        session_id: &SessionId,
        entry: &SessionEntry,
        caller_holds_write_lock: bool,
    ) -> Result<(), StoreError> {
        let session_lock = self.lock_for(*session_id).await;
        let session_guard = session_lock.lock_owned().await;
        let blob_store = self.blob_store();
        let mut owned_entry = entry.clone();
        let index = Arc::clone(&self.index);

        let root_dir = self.root_dir.clone();
        let path = self.session_file_path(session_id);
        let sid = *session_id;
        let recover = self.recover_truncated_tail;
        let require_existing = owned_entry.parent_id.is_some();
        #[cfg(test)]
        let parse_count = Arc::clone(&self.parse_count);

        tokio::task::spawn_blocking(move || {
            // 即使等待方被取消，也要将会话锁持有到真正完成写入。
            let _guard = session_guard;
            let _shared_lease = if caller_holds_write_lock {
                None
            } else {
                Some(acquire_unleased_append_guard_blocking(&root_dir, sid)?)
            };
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
                serde_json::to_vec(&owned_entry).map_err(|err| StoreError::Serialization {
                    message: err.to_string(),
                })?;
            serialized.push(b'\n');

            let outcome = append_entry_blocking(
                &root_dir,
                &path,
                &sid,
                &serialized,
                require_existing,
                recover,
                #[cfg(test)]
                &parse_count,
            )?;
            // 主日志已 sync_data。可重建索引的失败不得让调用方重试已提交的记录。
            let mut batch = index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(err) = batch.record(
                &root_dir,
                sid,
                &owned_entry,
                outcome.prev_stamp,
                outcome.new_stamp,
                outcome.repaired,
            ) {
                tracing::warn!(session_id=%sid,error=%err,"failed to update session index");
            }
            Ok(())
        })
        .await
        .map_err(|err| StoreError::Io {
            message: format!("blocking append task failed for session '{session_id}': {err}"),
        })?
    }
}

#[async_trait]
impl SessionStore for JsonlSessionStore {
    async fn acquire_write_lock(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionWriteLock, StoreError> {
        let root_dir = self.root_dir.clone();
        let sid = *session_id;
        tokio::task::spawn_blocking(move || acquire_session_write_lock_blocking(&root_dir, sid))
            .await
            .map_err(|err| StoreError::Io {
                message: format!("blocking lock task failed for session '{session_id}': {err}"),
            })?
    }

    async fn append_locked(
        &self,
        lock: &SessionWriteLock,
        entry: &SessionEntry,
    ) -> Result<(), StoreError> {
        let session_id = lock.session_id();
        let holds_lock = lock_matches_session(lock, &self.root_dir, session_id);
        self.append_inner(&session_id, entry, holds_lock).await
    }

    async fn append(&self, session_id: &SessionId, entry: &SessionEntry) -> Result<(), StoreError> {
        self.append_inner(session_id, entry, false).await
    }

    async fn delete_session(&self, session_id: &SessionId) -> Result<(), StoreError> {
        let path = self.session_file_path(session_id);
        if !path.exists() {
            return Err(StoreError::SessionNotFound(*session_id));
        }

        let write_lock = self.acquire_write_lock(session_id).await?;
        let session_lock = self.lock_for(*session_id).await;
        let session_guard = session_lock.lock_owned().await;
        let root_dir = self.root_dir.clone();
        let sid = *session_id;
        let index = Arc::clone(&self.index);

        tokio::task::spawn_blocking(move || {
            let _guard = session_guard;
            let lock_path = canonical_lock_path(&root_dir, &sid);
            let remove_res = std::fs::remove_file(&path);
            let result = match remove_res {
                Ok(()) => {
                    let mut batch = index
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Err(err) = batch.remove(&root_dir, sid) {
                        tracing::warn!(
                            session_id = %sid,
                            error = %err,
                            "failed to remove deleted session from index"
                        );
                    }
                    let snapshots = crate::snapshots::directory(&root_dir, sid);
                    if let Err(err) = std::fs::remove_dir_all(&snapshots)
                        && err.kind() != ErrorKind::NotFound
                    {
                        tracing::warn!(%err, session_id = %sid, "failed to remove session snapshots");
                    }
                    sync_dir_best_effort(&root_dir);
                    Ok(())
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    Err(StoreError::SessionNotFound(sid))
                }
                Err(err) => Err(StoreError::Io {
                    message: format!("failed to delete '{}': {err}", path.display()),
                }),
            };
            // 删除会话后清理对应的隐藏锁文件，最后释放独占写锁。
            let _ = std::fs::remove_file(&lock_path);
            drop(write_lock);
            result
        })
        .await
        .map_err(|err| StoreError::Io {
            message: format!("blocking delete task failed for session '{session_id}': {err}"),
        })?
    }

    async fn load_entries(&self, session_id: &SessionId) -> Result<Vec<SessionEntry>, StoreError> {
        self.load_entries_with_stamp(session_id)
            .await
            .map(|(entries, _)| entries)
    }

    async fn list_sessions(&self) -> Result<Vec<SessionMeta>, StoreError> {
        let mut metas = self.scan_metas(None).await?;
        sort_sessions_desc(&mut metas);
        Ok(metas)
    }

    async fn session_ids_by_prefix(&self, prefix: &str) -> Result<Vec<SessionId>, StoreError> {
        Ok(self
            .scan_metas(Some(prefix.to_owned()))
            .await?
            .into_iter()
            .map(|m| m.id)
            .collect())
    }
}

impl JsonlSessionStore {
    /// 返回全部有效会话数和满足条件的最近若干条摘要。更新时间相同时保留完整列表的顺序。
    pub async fn recent_sessions(
        &self,
        limit: usize,
        matches: impl Fn(&SessionMeta) -> bool + Send,
    ) -> Result<(usize, Vec<SessionMeta>), StoreError> {
        let mut metas = self.scan_metas(None).await?;
        let total = metas.len();
        metas.retain(matches);
        keep_recent(&mut metas, limit);
        metas.shrink_to_fit();
        Ok((total, metas))
    }

    async fn scan_metas(&self, prefix: Option<String>) -> Result<Vec<SessionMeta>, StoreError> {
        let partial = prefix.is_some();
        let root_dir = self.root_dir.clone();
        let index = Arc::clone(&self.index);
        let scan = tokio::task::spawn_blocking(move || {
            if let Err(err) = index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .flush(&root_dir)
            {
                tracing::warn!(error=%err,"failed to flush session index before listing");
            }
            scan_session_dir(&root_dir, prefix.as_deref())
        })
        .await
        .map_err(|err| StoreError::Io {
            message: format!("blocking directory scan task failed: {err}"),
        })??;

        let Some((discovered, mut index, load_state)) = scan else {
            return Ok(Vec::new());
        };

        // 按目录顺序移出命中的记录。剩下的索引项即本次未发现的文件。
        let mut records = Vec::with_capacity(discovered.len());
        let mut skipped = Vec::new();
        let mut changed = load_state == IndexLoadState::Corrupted;
        for file in discovered {
            let cached = index.entries.remove(&file.key);
            let was_indexed = cached.is_some();
            if let Some(entry) = cached
                && entry.stamp() == file.stamp
                && (entry.invalid || entry.meta.as_ref().is_some_and(|m| m.id == file.session_id))
            {
                records.push((file.key, entry));
                continue;
            }

            changed |= was_indexed;
            let entry = match self.load_entries_with_stamp(&file.session_id).await {
                Ok((entries, stamp)) => build_session_meta_with_head(file.session_id, &entries)
                    .map(|(meta, head)| IndexedSession::new(stamp, head, meta)),
                Err(StoreError::SessionNotFound(_)) => None,
                Err(err @ StoreError::CorruptedLog { .. }) => {
                    tracing::warn!(session_id=%file.session_id, error=%err,
                        "skipping corrupted or incompatible session file during list_sessions");
                    Some(IndexedSession::invalid(file.stamp))
                }
                Err(err) => {
                    tracing::warn!(session_id=%file.session_id, error=%err,
                        "skipping unreadable session file during list_sessions");
                    None
                }
            };
            if let Some(entry) = entry {
                changed = true;
                records.push((file.key, entry));
            } else {
                skipped.push(file.key);
            }
        }

        // 前缀查询不代表完整目录，不能以此清理其他会话。全命中时直接移动摘要。
        if partial || (!changed && index.entries.is_empty()) {
            return Ok(records
                .into_iter()
                .filter_map(|(_, entry)| if entry.invalid { None } else { entry.meta })
                .collect());
        }

        let metas = records
            .iter()
            .filter(|(_, entry)| !entry.invalid)
            .filter_map(|(_, entry)| entry.meta.clone())
            .collect();
        let seen_keys: HashSet<_> = records
            .iter()
            .map(|(key, _)| key.clone())
            .chain(skipped)
            .collect();
        let index = SessionIndex {
            entries: records.into_iter().collect(),
            ..SessionIndex::default()
        };
        self.persist_scan(index, seen_keys).await;
        Ok(metas)
    }

    async fn persist_scan(&self, index: SessionIndex, seen_keys: HashSet<String>) {
        let root_dir = self.root_dir.clone();
        match tokio::task::spawn_blocking(move || {
            persist_scanned_index(&root_dir, index, &seen_keys)
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::warn!(
                    dir = %self.root_dir.display(),
                    error = %err,
                    "failed to persist sidecar session index"
                );
            }
            Err(err) => {
                tracing::warn!(
                    dir = %self.root_dir.display(),
                    error = %err,
                    "sidecar session index persistence task failed"
                );
            }
        }
    }
}

// 用扫描序号打破时间戳平局。只对小键做线性选择，保留前 K 条后再稳定排序。
fn keep_recent(metas: &mut Vec<SessionMeta>, limit: usize) {
    if limit == 0 {
        metas.clear();
        return;
    }
    if limit == 1
        && let Some((first, _)) = metas
            .iter()
            .enumerate()
            .min_by_key(|(_, m)| std::cmp::Reverse(m.updated_at_ms))
    {
        metas.swap(0, first);
        metas.truncate(1);
        return;
    }
    if limit < metas.len() {
        let mut ranks: Vec<_> = metas
            .iter()
            .enumerate()
            .map(|(i, meta)| (std::cmp::Reverse(meta.updated_at_ms), i))
            .collect();
        let cutoff = *ranks.select_nth_unstable(limit - 1).1;
        let mut i = 0;
        metas.retain(|meta| {
            let keep = (std::cmp::Reverse(meta.updated_at_ms), i) <= cutoff;
            i += 1;
            keep
        });
    }
    sort_sessions_desc(metas);
}
