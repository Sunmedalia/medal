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
use std::sync::{Arc, OnceLock, Weak};

use async_trait::async_trait;
use medal_core::{SessionStore, SessionWriteLock, StoreError};
use medal_protocol::{
    ContentBlock, EntryPayload, MediaSource, SessionEntry, SessionId, SessionMeta, ToolOutputBlock,
};
use tokio::sync::Mutex;

use self::codec::{
    DiscoveredSessionFile, LoadedSessionMeta, ScanOutcome, append_entry_blocking,
    load_entries_blocking, load_session_meta_blocking, scan_session_dir,
};
use self::lock::{
    LockMatch, acquire_session_write_lock_blocking, acquire_unleased_append_guard_blocking,
    canonical_lock_path, match_session_write_lock, verify_deferred_lock_path,
};
use crate::blob::{DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES, FileBlobStore};
use crate::index::{
    FileStamp, IndexBatch, IndexCache, IndexEntryUpdate, IndexLoadState, IndexSlot, IndexView,
    IndexedSession, LoadedIndex, SessionIndex, persist_scanned_index, session_file_key,
    sync_dir_best_effort,
};
use crate::sort_sessions_desc;

/// 小于该字节估算且不含待外置内联媒体的事件在异步侧直接序列化，省去整条 `SessionEntry::clone()`。
const DIRECT_SERIALIZE_MAX_ESTIMATED_BYTES: usize = 16 * 1024;

/// 基于本地目录的只追加 JSONL [`SessionStore`] 实现。
#[derive(Debug)]
pub struct JsonlSessionStore {
    root_dir: PathBuf,
    canonical_root: Arc<OnceLock<PathBuf>>,
    recover_truncated_tail: bool,
    blob_store: Option<FileBlobStore>,
    session_locks: Mutex<HashMap<SessionId, Weak<Mutex<()>>>>,
    index: Arc<std::sync::Mutex<IndexBatch>>,
    index_cache: Arc<std::sync::Mutex<IndexCache>>,
    #[cfg(test)]
    parse_count: Arc<AtomicUsize>,
}

impl JsonlSessionStore {
    /// 创建指向指定目录的 [`JsonlSessionStore`]（默认开启尾部崩溃残缺行恢复）。
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
            canonical_root: Arc::new(OnceLock::new()),
            recover_truncated_tail: true,
            blob_store: None,
            session_locks: Mutex::new(HashMap::new()),
            index: Arc::default(),
            index_cache: Arc::default(),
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

    async fn load_session_meta_with_stamp(
        &self,
        session_id: &SessionId,
    ) -> Result<LoadedSessionMeta, StoreError> {
        let session_lock = self.lock_for(*session_id).await;
        let _guard = session_lock.lock().await;

        let path = self.session_file_path(session_id);
        let sid = *session_id;
        let recover = self.recover_truncated_tail;
        #[cfg(test)]
        let parse_count = Arc::clone(&self.parse_count);

        tokio::task::spawn_blocking(move || {
            load_session_meta_blocking(
                &path,
                &sid,
                recover,
                #[cfg(test)]
                &parse_count,
            )
        })
        .await
        .map_err(|err| StoreError::Io {
            message: format!("blocking meta read task failed for session '{session_id}': {err}"),
        })?
    }

    async fn append_inner(
        &self,
        session_id: &SessionId,
        entry: &SessionEntry,
        lock_match: LockMatch,
    ) -> Result<(), StoreError> {
        let session_lock = self.lock_for(*session_id).await;
        let session_guard = session_lock.lock_owned().await;
        let index = Arc::clone(&self.index);
        let canonical_root = Arc::clone(&self.canonical_root);

        let root_dir = self.root_dir.clone();
        let path = self.session_file_path(session_id);
        let sid = *session_id;
        let recover = self.recover_truncated_tail;
        let require_existing = entry.parent_id.is_some();
        #[cfg(test)]
        let parse_count = Arc::clone(&self.parse_count);

        let prepared = if entry_needs_blocking_prep(entry) {
            PreparedAppend::Deferred {
                entry: Box::new(entry.clone()),
                blob_store: self.blob_store(),
            }
        } else {
            let mut serialized =
                serde_json::to_vec(entry).map_err(|err| StoreError::Serialization {
                    message: err.to_string(),
                })?;
            serialized.push(b'\n');
            PreparedAppend::Ready {
                serialized,
                update: Box::new(IndexEntryUpdate::from_entry(sid, entry)),
            }
        };

        tokio::task::spawn_blocking(move || {
            // 即使等待方被取消，也要将会话锁持有到真正完成写入。
            let _guard = session_guard;
            let caller_holds_write_lock = match &lock_match {
                LockMatch::Matched => true,
                LockMatch::Unmatched => false,
                LockMatch::Deferred(guard_path) => {
                    verify_deferred_lock_path(guard_path, &canonical_root, &root_dir, sid)
                }
            };
            let _shared_lease = if caller_holds_write_lock {
                None
            } else {
                Some(acquire_unleased_append_guard_blocking(
                    &canonical_root,
                    &root_dir,
                    sid,
                )?)
            };

            let (serialized, update) = finalize_prepared_append(sid, prepared)?;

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
            if let Err(err) = batch.record_update(
                &root_dir,
                sid,
                update,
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

enum PreparedAppend {
    Ready {
        serialized: Vec<u8>,
        update: Box<IndexEntryUpdate>,
    },
    Deferred {
        entry: Box<SessionEntry>,
        blob_store: FileBlobStore,
    },
}

fn finalize_prepared_append(
    sid: SessionId,
    prepared: PreparedAppend,
) -> Result<(Vec<u8>, IndexEntryUpdate), StoreError> {
    match prepared {
        PreparedAppend::Ready { serialized, update } => Ok((serialized, *update)),
        PreparedAppend::Deferred {
            entry: mut owned_entry,
            blob_store,
        } => {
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
                serde_json::to_vec(&*owned_entry).map_err(|err| StoreError::Serialization {
                    message: err.to_string(),
                })?;
            serialized.push(b'\n');
            let update = IndexEntryUpdate::from_entry(sid, &owned_entry);
            Ok((serialized, update))
        }
    }
}

fn blocks_need_blocking_prep(blocks: &[ContentBlock]) -> bool {
    let mut est_bytes = 0usize;
    for block in blocks {
        match block {
            ContentBlock::Text { text } => est_bytes = est_bytes.saturating_add(text.len()),
            ContentBlock::Thinking {
                text, signature, ..
            } => {
                est_bytes = est_bytes
                    .saturating_add(text.len())
                    .saturating_add(signature.as_ref().map_or(0, String::len));
            }
            ContentBlock::Image { source, .. } => {
                if matches!(source, MediaSource::Base64 { .. })
                    && source.approx_byte_len() >= DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES
                {
                    return true;
                }
                est_bytes = est_bytes.saturating_add(source.approx_byte_len());
            }
            ContentBlock::Document {
                source,
                extracted_text,
                ..
            } => {
                if matches!(source, MediaSource::Base64 { .. })
                    && source.approx_byte_len() >= DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES
                {
                    return true;
                }
                est_bytes = est_bytes
                    .saturating_add(source.approx_byte_len())
                    .saturating_add(extracted_text.as_ref().map_or(0, String::len));
            }
            ContentBlock::ToolUse { .. } => {
                // ToolUse may carry large nested JSON values; keep conservative estimate.
                return true;
            }
            ContentBlock::ToolResult { content, .. } => {
                for out in content {
                    match out {
                        ToolOutputBlock::Text { text } => {
                            est_bytes = est_bytes.saturating_add(text.len());
                        }
                        ToolOutputBlock::Image { source, .. } => {
                            if matches!(source, MediaSource::Base64 { .. })
                                && source.approx_byte_len() >= DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES
                            {
                                return true;
                            }
                            est_bytes = est_bytes.saturating_add(source.approx_byte_len());
                        }
                        ToolOutputBlock::Resource { source, text, .. } => {
                            if let Some(src) = source {
                                if matches!(src, MediaSource::Base64 { .. })
                                    && src.approx_byte_len() >= DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES
                                {
                                    return true;
                                }
                                est_bytes = est_bytes.saturating_add(src.approx_byte_len());
                            }
                            est_bytes =
                                est_bytes.saturating_add(text.as_ref().map_or(0, String::len));
                        }
                        _ => {}
                    }
                    if est_bytes > DIRECT_SERIALIZE_MAX_ESTIMATED_BYTES {
                        return true;
                    }
                }
            }
            _ => {}
        }
        if est_bytes > DIRECT_SERIALIZE_MAX_ESTIMATED_BYTES {
            return true;
        }
    }
    false
}

fn entry_needs_blocking_prep(entry: &SessionEntry) -> bool {
    match &entry.payload {
        EntryPayload::SessionCreated { system_prompt, .. } => {
            system_prompt.len() > DIRECT_SERIALIZE_MAX_ESTIMATED_BYTES
        }
        EntryPayload::UserMessage { content } | EntryPayload::AssistantMessage { content, .. } => {
            blocks_need_blocking_prep(content)
        }
        EntryPayload::ToolResults { results, .. } => blocks_need_blocking_prep(results),
        EntryPayload::CompactionCheckpoint { summary, .. } => {
            summary.len() > DIRECT_SERIALIZE_MAX_ESTIMATED_BYTES
        }
        EntryPayload::SystemNote { note } => note.len() > DIRECT_SERIALIZE_MAX_ESTIMATED_BYTES,
        EntryPayload::SessionRenamed { title } => {
            title.len() > DIRECT_SERIALIZE_MAX_ESTIMATED_BYTES
        }
        _ => false,
    }
}

#[async_trait]
impl SessionStore for JsonlSessionStore {
    async fn acquire_write_lock(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionWriteLock, StoreError> {
        let canonical_root = Arc::clone(&self.canonical_root);
        let root_dir = self.root_dir.clone();
        let sid = *session_id;
        tokio::task::spawn_blocking(move || {
            acquire_session_write_lock_blocking(&canonical_root, &root_dir, sid)
        })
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
        let lock_match = match_session_write_lock(lock, &self.canonical_root, session_id);
        self.append_inner(&session_id, entry, lock_match).await
    }

    async fn append(&self, session_id: &SessionId, entry: &SessionEntry) -> Result<(), StoreError> {
        self.append_inner(session_id, entry, LockMatch::Unmatched)
            .await
    }

    async fn delete_session(&self, session_id: &SessionId) -> Result<(), StoreError> {
        let path = self.session_file_path(session_id);
        if matches!(tokio::fs::try_exists(&path).await, Ok(false)) {
            return Err(StoreError::SessionNotFound(*session_id));
        }

        let write_lock = self.acquire_write_lock(session_id).await?;
        let session_lock = self.lock_for(*session_id).await;
        let session_guard = session_lock.lock_owned().await;
        let canonical_root = Arc::clone(&self.canonical_root);
        let root_dir = self.root_dir.clone();
        let sid = *session_id;
        let index = Arc::clone(&self.index);

        tokio::task::spawn_blocking(move || {
            let _guard = session_guard;
            let lock_path = canonical_lock_path(&canonical_root, &root_dir, &sid);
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
        let Some(outcome) = self.scan_dir_with_cache(Some(prefix.to_owned())).await? else {
            return Ok(Vec::new());
        };
        match outcome {
            ScanOutcome::WarmHit { view, slots } => Ok(slots
                .into_iter()
                .filter_map(|slot| {
                    let entry = view.get_slot(slot)?;
                    (!entry.invalid).then(|| entry.meta.as_ref().map(|m| m.id))?
                })
                .collect()),
            ScanOutcome::NeedsResolve { discovered, index } => Ok(self
                .resolve_scanned_metas(discovered, index, true)
                .await?
                .into_iter()
                .map(|m| m.id)
                .collect()),
        }
    }
}

impl JsonlSessionStore {
    /// 返回全部有效会话数和满足条件的最近若干条摘要。更新时间相同时保留完整列表的顺序。
    pub async fn recent_sessions(
        &self,
        limit: usize,
        matches: impl Fn(&SessionMeta) -> bool + Send,
    ) -> Result<(usize, Vec<SessionMeta>), StoreError> {
        let Some(outcome) = self.scan_dir_with_cache(None).await? else {
            return Ok((0, Vec::new()));
        };
        match outcome {
            ScanOutcome::WarmHit { view, slots } => {
                Ok(select_recent_from_slots(&view, &slots, limit, matches))
            }
            ScanOutcome::NeedsResolve { discovered, index } => {
                let mut metas = self.resolve_scanned_metas(discovered, index, false).await?;
                let total = metas.len();
                metas.retain(matches);
                keep_recent(&mut metas, limit);
                metas.shrink_to_fit();
                Ok((total, metas))
            }
        }
    }

    async fn scan_dir_with_cache(
        &self,
        prefix: Option<String>,
    ) -> Result<Option<ScanOutcome>, StoreError> {
        let root_dir = self.root_dir.clone();
        let index = Arc::clone(&self.index);
        let index_cache = Arc::clone(&self.index_cache);
        tokio::task::spawn_blocking(move || {
            if let Err(err) = index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .flush(&root_dir)
            {
                tracing::warn!(error=%err,"failed to flush session index before listing");
            }
            let mut cache = index_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            scan_session_dir(&root_dir, prefix.as_deref(), &mut cache)
        })
        .await
        .map_err(|err| StoreError::Io {
            message: format!("blocking directory scan task failed: {err}"),
        })?
    }

    async fn scan_metas(&self, prefix: Option<String>) -> Result<Vec<SessionMeta>, StoreError> {
        let partial = prefix.is_some();
        let Some(outcome) = self.scan_dir_with_cache(prefix).await? else {
            return Ok(Vec::new());
        };
        match outcome {
            ScanOutcome::WarmHit { view, slots } => Ok(slots
                .into_iter()
                .filter_map(|slot| {
                    let entry = view.get_slot(slot)?;
                    if entry.invalid {
                        None
                    } else {
                        entry.meta.clone()
                    }
                })
                .collect()),
            ScanOutcome::NeedsResolve { discovered, index } => {
                self.resolve_scanned_metas(discovered, index, partial).await
            }
        }
    }

    async fn resolve_scanned_metas(
        &self,
        discovered: Vec<DiscoveredSessionFile>,
        loaded_index: LoadedIndex,
        partial: bool,
    ) -> Result<Vec<SessionMeta>, StoreError> {
        let (mut index_entries, load_state) = match loaded_index {
            LoadedIndex::Cached(view) => (view.into_owned_map(), IndexLoadState::Valid),
            LoadedIndex::Uncached(index, state) => (index.entries, state),
        };

        // 按目录顺序移出命中的记录。剩下的索引项即本次未发现的文件。
        let mut records = Vec::with_capacity(discovered.len());
        let mut skipped = Vec::new();
        let mut changed = load_state == IndexLoadState::Corrupted;
        for file in discovered {
            let cached = index_entries.remove(&file.key);
            let was_indexed = cached.is_some();
            if let Some(entry) = cached
                && entry.stamp() == file.stamp
                && (entry.invalid || entry.meta.as_ref().is_some_and(|m| m.id == file.session_id))
            {
                records.push((file.key, entry));
                continue;
            }

            changed |= was_indexed;
            let entry = match self.load_session_meta_with_stamp(&file.session_id).await {
                Ok((Some((meta, head)), stamp)) => Some(IndexedSession::new(stamp, head, meta)),
                Ok((None, _)) | Err(StoreError::SessionNotFound(_)) => None,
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
        if partial || (!changed && index_entries.is_empty()) {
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

fn select_recent_from_slots(
    view: &IndexView,
    slots: &[IndexSlot],
    limit: usize,
    matches: impl Fn(&SessionMeta) -> bool,
) -> (usize, Vec<SessionMeta>) {
    let mut total = 0usize;
    if limit == 0 {
        for &slot in slots {
            if let Some(entry) = view.get_slot(slot)
                && !entry.invalid
                && entry.meta.is_some()
            {
                total += 1;
            }
        }
        return (total, Vec::new());
    }

    if limit == 1 {
        let mut best: Option<(std::cmp::Reverse<i64>, usize, &SessionMeta)> = None;
        for (idx, &slot) in slots.iter().enumerate() {
            if let Some(entry) = view.get_slot(slot)
                && !entry.invalid
                && let Some(meta) = entry.meta.as_ref()
            {
                total += 1;
                if matches(meta) {
                    let key = (std::cmp::Reverse(meta.updated_at_ms), idx);
                    if best.is_none_or(|(b_ts, b_idx, _)| key < (b_ts, b_idx)) {
                        best = Some((key.0, key.1, meta));
                    }
                }
            }
        }
        return (total, best.into_iter().map(|(_, _, m)| m.clone()).collect());
    }

    let mut candidates: Vec<(std::cmp::Reverse<i64>, usize, &SessionMeta)> = Vec::new();
    for (idx, &slot) in slots.iter().enumerate() {
        if let Some(entry) = view.get_slot(slot)
            && !entry.invalid
            && let Some(meta) = entry.meta.as_ref()
        {
            total += 1;
            if matches(meta) {
                candidates.push((std::cmp::Reverse(meta.updated_at_ms), idx, meta));
            }
        }
    }
    if limit < candidates.len() {
        candidates.select_nth_unstable_by_key(limit - 1, |&(ts, idx, _)| (ts, idx));
        candidates.truncate(limit);
    }
    candidates.sort_unstable_by_key(|&(ts, idx, _)| (ts, idx));
    let out = candidates.into_iter().map(|(_, _, m)| m.clone()).collect();
    (total, out)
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

#[cfg(test)]
mod perf_benches {
    use std::hint::black_box;
    use std::io::{BufWriter, Write};
    use std::time::Instant;

    use medal_core::SessionStore;
    use medal_protocol::{
        ContentBlock, EntryPayload, MediaSource, PolicyMode, ReasoningEffort, SessionEntry,
        SessionId, StopReason, ThinkingConfig, TokenUsage, ToolCallId, ToolOutputBlock, TurnId,
    };
    use tempfile::tempdir;

    use super::{JsonlSessionStore, entry_needs_blocking_prep};

    #[test]
    fn blocking_prep_accounts_for_large_text_alongside_small_blob_source() {
        let large_text = "x".repeat(64 * 1024);
        let small_blob = MediaSource::BlobRef {
            blob_id: "a".repeat(64),
            byte_len: 128,
            path: None,
        };

        let resource_entry = SessionEntry::new(
            None,
            1,
            EntryPayload::ToolResults {
                turn_id: TurnId::new(),
                results: vec![ContentBlock::ToolResult {
                    tool_use_id: ToolCallId::new("c1").unwrap(),
                    content: vec![ToolOutputBlock::resource(
                        "doc.pdf",
                        "application/pdf",
                        None,
                        Some(large_text.clone()),
                        Some(small_blob.clone()),
                    )],
                    is_error: false,
                }],
                delegated_usage: TokenUsage::default(),
            },
        );
        assert!(entry_needs_blocking_prep(&resource_entry));

        let doc_entry = SessionEntry::new(
            None,
            2,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::Document {
                    media_type: "application/pdf".into(),
                    source: small_blob,
                    title: Some("doc.pdf".into()),
                    extracted_text: Some(large_text),
                }],
            },
        );
        assert!(entry_needs_blocking_prep(&doc_entry));
    }

    fn write_realistic_session(dir: &std::path::Path, sid: SessionId, turns: i64) {
        let file = std::fs::File::create(dir.join(format!("{sid}.jsonl"))).unwrap();
        let mut out = BufWriter::new(file);
        let root = SessionEntry::new(
            None,
            1_700_000_000_000,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "System prompt guidance.\n".repeat(400),
                workspace_root: Some("/repo/medal".to_owned()),
                thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::High)),
                policy_mode: Some(PolicyMode::Standard),
            },
        );
        serde_json::to_writer(&mut out, &root).unwrap();
        writeln!(out).unwrap();
        let mut head = root.id;
        let escaped = "fn demo(s: &str) {\n    println!(\"{s}\\t\\\\done\");\n}\n".repeat(30);
        for i in 1..=turns {
            let turn = TurnId::new();
            let call_id = ToolCallId::new(format!("toolu_bench_{i:05}")).unwrap();
            let user = SessionEntry::new(
                Some(head),
                1_700_000_000_000 + i * 10,
                EntryPayload::UserMessage {
                    content: vec![
                        ContentBlock::text(format!("Fix bug {i} in parser")),
                        ContentBlock::Image {
                            media_type: "image/png".to_owned(),
                            source: MediaSource::BlobRef {
                                blob_id: "b".repeat(64),
                                byte_len: 65_536,
                                path: None,
                            },
                            detail: None,
                        },
                    ],
                },
            );
            let assistant = SessionEntry::new(
                Some(user.id),
                1_700_000_000_000 + i * 10 + 1,
                EntryPayload::AssistantMessage {
                    turn_id: turn,
                    content: vec![
                        ContentBlock::Thinking {
                            text: "Reasoning over code paths.\n".repeat(6),
                            signature: Some("sig_xyz".to_owned()),
                            redacted: false,
                        },
                        ContentBlock::ToolUse {
                            id: call_id.clone(),
                            name: "edit_file".to_owned(),
                            input: serde_json::json!({
                                "path": format!("src/f{i}.rs"),
                                "old_string": "a\nb",
                                "new_string": "c\nd"
                            }),
                        },
                    ],
                    usage: TokenUsage {
                        input_tokens: 5_000,
                        output_tokens: 300,
                        cache_read_tokens: 40_000,
                        cache_write_tokens: 0,
                    },
                    stop_reason: StopReason::ToolUse,
                },
            );
            let tool_res = SessionEntry::new(
                Some(assistant.id),
                1_700_000_000_000 + i * 10 + 2,
                EntryPayload::ToolResults {
                    turn_id: turn,
                    results: vec![ContentBlock::ToolResult {
                        tool_use_id: call_id,
                        content: vec![ToolOutputBlock::Text {
                            text: escaped.clone(),
                        }],
                        is_error: false,
                    }],
                    delegated_usage: TokenUsage::default(),
                },
            );
            for entry in [&user, &assistant, &tool_res] {
                serde_json::to_writer(&mut out, entry).unwrap();
                writeln!(out).unwrap();
            }
            head = tool_res.id;
        }
        out.flush().unwrap();
    }

    #[tokio::test]
    #[ignore = "micro-benchmark; run with --release -- --ignored --nocapture"]
    #[allow(clippy::too_many_lines)]
    async fn bench_mixed_load_cold_list_and_multi_session_append() {
        // 1. Mixed realistic log load_entries (~6 MiB, 2401 entries)
        let dir = tempdir().unwrap();
        let sid = SessionId::new();
        write_realistic_session(dir.path(), sid, 800);
        let log_bytes = std::fs::metadata(dir.path().join(format!("{sid}.jsonl")))
            .unwrap()
            .len();
        let store = JsonlSessionStore::new(dir.path());
        let mut load_times = Vec::new();
        for run in 0..12 {
            let start = Instant::now();
            let entries = store.load_entries(&sid).await.unwrap();
            let elapsed = start.elapsed();
            assert_eq!(entries.len(), 2401);
            black_box(&entries);
            if run > 0 {
                load_times.push(elapsed);
            }
        }
        load_times.sort_unstable();
        println!(
            "mixed_load_entries: bytes={} p50_us={} p95_us={}",
            log_bytes,
            load_times[load_times.len() / 2].as_micros(),
            load_times[(load_times.len() * 95) / 100].as_micros(),
        );

        // 2. Cold list_sessions across 12 realistic ~750 KiB sessions (~9 MiB total)
        let cold_dir = tempdir().unwrap();
        for _ in 0..12 {
            write_realistic_session(cold_dir.path(), SessionId::new(), 100);
        }
        let mut cold_times = Vec::new();
        for run in 0..6 {
            let _ = std::fs::remove_file(cold_dir.path().join("index.json"));
            let _ = std::fs::remove_file(cold_dir.path().join("index.delta.json"));
            let cold_store = JsonlSessionStore::new(cold_dir.path());
            let start = Instant::now();
            let metas = cold_store.list_sessions().await.unwrap();
            let elapsed = start.elapsed();
            assert_eq!(metas.len(), 12);
            black_box(&metas);
            if run > 0 {
                cold_times.push(elapsed);
            }
        }
        cold_times.sort_unstable();
        println!(
            "cold_list_sessions_12x100t: p50_us={}",
            cold_times[cold_times.len() / 2].as_micros(),
        );

        // 3. Interleaved multi-session append_locked across 4 active sessions in 5000-session dir
        let multi_dir = tempdir().unwrap();
        let multi_store = JsonlSessionStore::new(multi_dir.path());
        let root_tmpl = SessionEntry::new(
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
        let mut root_bytes = serde_json::to_vec(&root_tmpl).unwrap();
        root_bytes.push(b'\n');
        for _ in 0..4_996 {
            std::fs::write(
                multi_dir.path().join(format!("{}.jsonl", SessionId::new())),
                &root_bytes,
            )
            .unwrap();
        }
        let mut active = Vec::new();
        for _ in 0..4 {
            let s = SessionId::new();
            let lock = multi_store.acquire_write_lock(&s).await.unwrap();
            let r = SessionEntry::new(None, 1, root_tmpl.payload.clone());
            multi_store.append_locked(&lock, &r).await.unwrap();
            active.push((lock, r.id));
        }
        assert_eq!(multi_store.list_sessions().await.unwrap().len(), 5_000);
        // Remove delta if any so index.json holds all 5000 sessions cleanly
        let mut first_append_times = Vec::new();
        for round in 0..8_i64 {
            for (idx, (lock, head)) in active.iter_mut().enumerate() {
                let user = SessionEntry::new(
                    Some(*head),
                    100 + round * 10 + i64::try_from(idx).unwrap(),
                    EntryPayload::UserMessage {
                        content: vec![ContentBlock::text("hello")],
                    },
                );
                let reply = SessionEntry::new(
                    Some(user.id),
                    101 + round * 10 + i64::try_from(idx).unwrap(),
                    EntryPayload::AssistantMessage {
                        turn_id: TurnId::new(),
                        content: vec![ContentBlock::text("ok")],
                        usage: TokenUsage::default(),
                        stop_reason: StopReason::EndTurn,
                    },
                );
                let start = Instant::now();
                multi_store.append_locked(lock, &user).await.unwrap();
                let t_first = start.elapsed();
                multi_store.append_locked(lock, &reply).await.unwrap();
                *head = reply.id;
                if round > 0 {
                    first_append_times.push(t_first);
                }
            }
        }
        first_append_times.sort_unstable();
        println!(
            "multi_session_interleaved_first_append: samples={} p50_us={} p95_us={}",
            first_append_times.len(),
            first_append_times[first_append_times.len() / 2].as_micros(),
            first_append_times[(first_append_times.len() * 95) / 100].as_micros(),
        );
    }
}
