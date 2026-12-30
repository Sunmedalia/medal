//! 崩溃安全的只追加 JSONL 文件存储后端（`<root_dir>/<session_id>.jsonl`）。
//!
//! # 工程要点
//! 1. **进程内弱引用锁 + 跨进程 OS 文件锁**：进程内使用 `HashMap<SessionId, Weak<Mutex<()>>>`
//!    自动回收不再活跃的会话锁避免内存泄漏；磁盘 I/O 通过 `fd-lock` 对会话文件加 OS 级读写锁
//!    （追加写入独占锁、读取共享锁），防止多进程并发交错写或破坏尾部截断恢复；
//! 2. **崩溃恢复（Truncated & NUL Tail Recovery）**：若进程在写最后一行半途崩溃或掉电留下
//!    尾部 `\0` 零字节块，默认忽略最后一条不完整/含 `\0` 尾行并在下次追加时安全截断回最近合法换行边界；
//!    若中间行损坏或 `schema_version` 不兼容则返回 [`StoreError::CorruptedLog`]；
//! 3. **Sidecar 元数据索引与单文件容错**：`list_sessions()` 维护原子写入的 `index.json`，
//!    按 `(mtime_secs, mtime_nanos, size)` 命中缓存，且单个损坏或版本不兼容文件仅记录告警跳过，
//!    不影响其他健康会话的展示；新建会话文件后对父目录执行尽力而为的 `fsync`。

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use medal_core::{SessionStore, StoreError};
use medal_protocol::{EntryPayload, PROTOCOL_SCHEMA_VERSION, SessionEntry, SessionId, SessionMeta};
use tokio::sync::Mutex;

use crate::blob::{DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES, FileBlobStore};
use crate::index::{
    FileStamp, IndexLoadState, IndexedSession, SessionIndex, load_index_from_disk, lock_read_retry,
    persist_scanned_index, session_file_key, sync_dir_best_effort, update_index_after_append,
    with_write_lock,
};
use crate::{build_session_meta_with_head, sort_sessions_desc};

/// 基于本地目录的只追加 JSONL [`SessionStore`] 实现。
#[derive(Debug)]
pub struct JsonlSessionStore {
    root_dir: PathBuf,
    recover_truncated_tail: bool,
    blob_store: Option<FileBlobStore>,
    session_locks: Mutex<HashMap<SessionId, Weak<Mutex<()>>>>,
    index_lock: Mutex<()>,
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
            index_lock: Mutex::new(()),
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
            let file = match OpenOptions::new().read(true).open(&path) {
                Ok(file) => file,
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    return Err(StoreError::SessionNotFound(sid));
                }
                Err(err) => {
                    return Err(StoreError::Io {
                        message: format!("failed to read '{}': {err}", path.display()),
                    });
                }
            };

            let lock = fd_lock::RwLock::new(file);
            let guard = lock_read_retry(&lock).map_err(|err| StoreError::Io {
                message: format!("failed to lock '{}': {err}", path.display()),
            })?;
            let meta = guard.metadata().map_err(|err| StoreError::Io {
                message: format!("failed to stat '{}': {err}", path.display()),
            })?;
            let stamp = FileStamp::from_metadata(&meta);

            let mut raw = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
            (&*guard)
                .read_to_end(&mut raw)
                .map_err(|err| StoreError::Io {
                    message: format!("failed to read '{}': {err}", path.display()),
                })?;
            drop(guard);

            let (entries, _) = parse_jsonl_bytes(
                &sid,
                &raw,
                recover,
                #[cfg(test)]
                &parse_count,
            )?;
            Ok((entries, stamp))
        })
        .await
        .map_err(|err| StoreError::Io {
            message: format!("blocking read task failed for session '{session_id}': {err}"),
        })?
    }
}

struct DiscoveredSessionFile {
    session_id: SessionId,
    key: String,
    stamp: FileStamp,
}

fn scan_session_dir(
    root_dir: &Path,
) -> Result<Option<(Vec<DiscoveredSessionFile>, SessionIndex, IndexLoadState)>, StoreError> {
    let entries = match std::fs::read_dir(root_dir) {
        Ok(rd) => rd,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(StoreError::Io {
                message: format!(
                    "failed to scan session directory '{}': {err}",
                    root_dir.display()
                ),
            });
        }
    };

    let (index, load_state) = load_index_from_disk(root_dir);
    let mut discovered = Vec::new();

    for entry_res in entries {
        let dir_entry = entry_res.map_err(|err| StoreError::Io {
            message: format!("failed to read directory entry: {err}"),
        })?;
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
        let meta = match std::fs::metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "skipping unreadable session file metadata during list_sessions"
                );
                continue;
            }
        };
        if !meta.is_file() {
            continue;
        }
        discovered.push(DiscoveredSessionFile {
            session_id,
            key: session_file_key(&session_id),
            stamp: FileStamp::from_metadata(&meta),
        });
    }

    Ok(Some((discovered, index, load_state)))
}

/// 末尾含 `\0` 字节块的分类结果。
enum NulTailKind {
    /// 非合法掉电 NUL 尾（如 `\0` 后出现非零字节或无效完整对象）：必须上报 `CorruptedLog`。
    Invalid,
    /// 纯 `\0` 块或截断 JSON 后紧跟全 `\0` 字节块：可安全丢弃回上一个完整换行边界。
    Discardable,
    /// 完整合法的 `SessionEntry`（且 `schema_version` 兼容）后紧跟全 `\0` 字节块：
    /// 保留并恢复该记录，仅截断尾部 `\0` 后缀并在修复时补齐换行符。
    RecoverableEntry {
        entry: Box<SessionEntry>,
        valid_prefix_len: usize,
    },
}

/// 分类不含换行符的末尾残缺行是否属于掉电引起的 `\0` 零字节块损坏：
/// - 严格要求 `trimmed[first_nul..]` 全部为 `0u8`，若其后出现任何非零字节立即判定为 `Invalid`；
/// - 若 `first_nul` 之前已反序列化为完整合法的 `SessionEntry`（且版本匹配），返回 `RecoverableEntry`
///   避免静默丢失有效记录；
/// - 若为纯 `\0` 块或截断 JSON 前缀 + 全 `\0` 尾，返回 `Discardable`。
fn classify_nul_tail(line: &[u8], line_num: usize) -> Result<NulTailKind, StoreError> {
    let Some(first_non_ws) = line.iter().position(|b| !b.is_ascii_whitespace()) else {
        return Ok(NulTailKind::Invalid);
    };
    let trimmed = &line[first_non_ws..];
    let Some(first_nul) = trimmed.iter().position(|b| *b == 0) else {
        return Ok(NulTailKind::Invalid);
    };
    if !trimmed[first_nul..].iter().all(|b| *b == 0) {
        return Ok(NulTailKind::Invalid);
    }
    if first_nul == 0 {
        return Ok(NulTailKind::Discardable);
    }
    let prefix = &trimmed[..first_nul];
    match serde_json::from_slice::<SessionEntry>(prefix) {
        Ok(entry) => {
            if entry.schema_version != PROTOCOL_SCHEMA_VERSION {
                return Err(StoreError::CorruptedLog {
                    line: line_num,
                    message: format!(
                        "incompatible schema_version {} (supported: {PROTOCOL_SCHEMA_VERSION})",
                        entry.schema_version
                    ),
                });
            }
            Ok(NulTailKind::RecoverableEntry {
                entry: Box::new(entry),
                valid_prefix_len: first_non_ws + first_nul,
            })
        }
        Err(_) => match serde_json::from_slice::<serde_json::Value>(prefix) {
            Err(err) if err.is_eof() => Ok(NulTailKind::Discardable),
            Ok(_) | Err(_) => Ok(NulTailKind::Invalid),
        },
    }
}

/// 返回可恢复的记录及完整前缀字节数。按字节分行，允许断电发生在 UTF-8 字符内部或留下尾部 `\0` 块。
fn parse_jsonl_bytes(
    session_id: &SessionId,
    raw: &[u8],
    recover_truncated_tail: bool,
    #[cfg(test)] parse_count: &AtomicUsize,
) -> Result<(Vec<SessionEntry>, usize), StoreError> {
    #[cfg(test)]
    parse_count.fetch_add(1, Ordering::Relaxed);

    let mut entries = Vec::new();
    let mut offset = 0;
    for (idx, line) in raw.split_inclusive(|b| *b == b'\n').enumerate() {
        let line_num = idx + 1;
        if !line.iter().all(u8::is_ascii_whitespace) {
            match serde_json::from_slice::<SessionEntry>(line) {
                Ok(entry) => {
                    if entry.schema_version != PROTOCOL_SCHEMA_VERSION {
                        return Err(StoreError::CorruptedLog {
                            line: line_num,
                            message: format!(
                                "incompatible schema_version {} (supported: {PROTOCOL_SCHEMA_VERSION})",
                                entry.schema_version
                            ),
                        });
                    }
                    entries.push(entry);
                }
                Err(err) if recover_truncated_tail && !line.ends_with(b"\n") => {
                    if err.is_eof() {
                        tracing::warn!(
                            %session_id,
                            line = line_num,
                            error = %err,
                            "ignoring truncated trailing JSONL record during session recovery"
                        );
                        break;
                    }
                    match classify_nul_tail(line, line_num)? {
                        NulTailKind::RecoverableEntry {
                            entry,
                            valid_prefix_len,
                        } => {
                            tracing::warn!(
                                %session_id,
                                line = line_num,
                                "recovered complete trailing JSONL record before NUL tail block"
                            );
                            entries.push(*entry);
                            offset += valid_prefix_len;
                            break;
                        }
                        NulTailKind::Discardable => {
                            tracing::warn!(
                                %session_id,
                                line = line_num,
                                error = %err,
                                "ignoring NUL-corrupted trailing JSONL record during session recovery"
                            );
                            break;
                        }
                        NulTailKind::Invalid => {
                            return Err(StoreError::CorruptedLog {
                                line: line_num,
                                message: err.to_string(),
                            });
                        }
                    }
                }
                Err(err) => {
                    return Err(StoreError::CorruptedLog {
                        line: line_num,
                        message: err.to_string(),
                    });
                }
            }
        }
        offset += line.len();
    }
    Ok((entries, offset))
}

/// 在同一会话独占 OS 写锁下修复尾部。正常路径只检查最后一个字节，纯读取永不修改日志。
fn prepare_append_sync(
    file: &mut std::fs::File,
    session_id: &SessionId,
    recover_truncated_tail: bool,
    #[cfg(test)] parse_count: &AtomicUsize,
) -> Result<bool, StoreError> {
    let io_error = |err: std::io::Error| StoreError::Io {
        message: format!("failed to prepare session '{session_id}' for append: {err}"),
    };
    if file.metadata().map_err(io_error)?.len() == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1)).map_err(io_error)?;
    let mut last_byte = [0u8; 1];
    file.read_exact(&mut last_byte).map_err(io_error)?;
    if last_byte[0] == b'\n' {
        return Ok(false);
    }

    file.rewind().map_err(io_error)?;
    let mut raw = Vec::new();
    file.read_to_end(&mut raw).map_err(io_error)?;
    let (_, valid_len) = parse_jsonl_bytes(
        session_id,
        &raw,
        recover_truncated_tail,
        #[cfg(test)]
        parse_count,
    )?;
    if valid_len < raw.len() {
        file.set_len(valid_len as u64).map_err(io_error)?;
    }
    file.seek(SeekFrom::End(0)).map_err(io_error)?;
    if valid_len > 0 && raw[valid_len - 1] != b'\n' {
        // 最后一条 JSON 完整写入（含裁去尾部 NUL 后恢复的记录）仅缺换行符时补齐 `\n`。
        file.write_all(b"\n").map_err(io_error)?;
    }
    Ok(true)
}

struct AppendOutcome {
    prev_stamp: Option<FileStamp>,
    new_stamp: FileStamp,
    repaired: bool,
}

fn append_entry_blocking(
    root_dir: &Path,
    path: &Path,
    session_id: &SessionId,
    payload_bytes: &[u8],
    recover_truncated_tail: bool,
    #[cfg(test)] parse_count: &AtomicUsize,
) -> Result<AppendOutcome, StoreError> {
    std::fs::create_dir_all(root_dir).map_err(|err| StoreError::Io {
        message: format!(
            "failed to create session directory '{}': {err}",
            root_dir.display()
        ),
    })?;

    let (file, created_new) = match OpenOptions::new()
        .create_new(true)
        .read(true)
        .append(true)
        .open(path)
    {
        Ok(file) => (file, true),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => {
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(path)
                .map_err(|open_err| StoreError::Io {
                    message: format!("failed to open '{}': {open_err}", path.display()),
                })?;
            (file, false)
        }
        Err(err) => {
            return Err(StoreError::Io {
                message: format!("failed to open '{}': {err}", path.display()),
            });
        }
    };

    let mut lock = fd_lock::RwLock::new(file);
    with_write_lock(
        &mut lock,
        |err| StoreError::Io {
            message: format!("failed to lock '{}': {err}", path.display()),
        },
        |locked_file| {
            let prev_meta = locked_file.metadata().map_err(|err| StoreError::Io {
                message: format!("failed to stat '{}': {err}", path.display()),
            })?;
            let was_empty = prev_meta.len() == 0;
            let prev_stamp = if was_empty {
                None
            } else {
                Some(FileStamp::from_metadata(&prev_meta))
            };

            let repaired = prepare_append_sync(
                locked_file,
                session_id,
                recover_truncated_tail,
                #[cfg(test)]
                parse_count,
            )?;

            locked_file
                .write_all(payload_bytes)
                .map_err(|err| StoreError::Io {
                    message: format!("failed to append to '{}': {err}", path.display()),
                })?;
            locked_file.flush().map_err(|err| StoreError::Io {
                message: format!("failed to flush '{}': {err}", path.display()),
            })?;
            locked_file.sync_data().map_err(|err| StoreError::Io {
                message: format!("failed to sync '{}': {err}", path.display()),
            })?;

            let new_meta = locked_file.metadata().map_err(|err| StoreError::Io {
                message: format!("failed to stat '{}': {err}", path.display()),
            })?;
            let new_stamp = FileStamp::from_metadata(&new_meta);

            if created_new || was_empty {
                sync_dir_best_effort(root_dir);
            }

            Ok(AppendOutcome {
                prev_stamp,
                new_stamp,
                repaired,
            })
        },
    )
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
        let _session_guard = session_lock.lock().await;

        let root_dir = self.root_dir.clone();
        let path = self.session_file_path(session_id);
        let sid = *session_id;
        let recover = self.recover_truncated_tail;
        let payload_bytes = serialized.into_bytes();
        #[cfg(test)]
        let parse_count = Arc::clone(&self.parse_count);

        let outcome = tokio::task::spawn_blocking(move || {
            append_entry_blocking(
                &root_dir,
                &path,
                &sid,
                &payload_bytes,
                recover,
                #[cfg(test)]
                &parse_count,
            )
        })
        .await
        .map_err(|err| StoreError::Io {
            message: format!("blocking append task failed for session '{session_id}': {err}"),
        })??;

        // 维护 sidecar 索引新鲜度；JSONL 主日志已安全落盘，索引更新失败仅告警降级。
        let _index_guard = self.index_lock.lock().await;
        let root_dir = self.root_dir.clone();
        let sid = *session_id;
        match tokio::task::spawn_blocking(move || {
            update_index_after_append(
                &root_dir,
                sid,
                &owned_entry,
                outcome.prev_stamp,
                outcome.new_stamp,
                outcome.repaired,
            )
        })
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                tracing::warn!(
                    session_id = %session_id,
                    error = %err,
                    "failed to refresh sidecar session index after append"
                );
            }
            Err(err) => {
                tracing::warn!(
                    session_id = %session_id,
                    error = %err,
                    "sidecar session index refresh task failed after append"
                );
            }
        }

        Ok(())
    }

    async fn load_entries(&self, session_id: &SessionId) -> Result<Vec<SessionEntry>, StoreError> {
        self.load_entries_with_stamp(session_id)
            .await
            .map(|(entries, _)| entries)
    }

    #[allow(clippy::too_many_lines)]
    async fn list_sessions(&self) -> Result<Vec<SessionMeta>, StoreError> {
        let root_dir = self.root_dir.clone();
        let scan = tokio::task::spawn_blocking(move || scan_session_dir(&root_dir))
            .await
            .map_err(|err| StoreError::Io {
                message: format!("blocking directory scan task failed: {err}"),
            })??;

        let Some((discovered, mut index, load_state)) = scan else {
            return Ok(Vec::new());
        };

        let mut metas = Vec::with_capacity(discovered.len());
        let mut seen_keys = HashSet::with_capacity(discovered.len());
        let mut index_changed = matches!(load_state, IndexLoadState::Corrupted);

        for file in discovered {
            seen_keys.insert(file.key.clone());

            if let Some(cached) = index.entries.get(&file.key)
                && cached.stamp() == file.stamp
            {
                if cached.invalid {
                    continue;
                }
                if let Some(meta) = &cached.meta
                    && meta.id == file.session_id
                {
                    metas.push(meta.clone());
                    continue;
                }
            }

            match self.load_entries_with_stamp(&file.session_id).await {
                Ok((entries, exact_stamp)) => {
                    if let Some((meta, head_entry_id)) =
                        build_session_meta_with_head(file.session_id, &entries)
                    {
                        index.entries.insert(
                            file.key,
                            IndexedSession::new(exact_stamp, head_entry_id, meta.clone()),
                        );
                        index_changed = true;
                        metas.push(meta);
                    } else if index.entries.remove(&file.key).is_some() {
                        index_changed = true;
                    }
                }
                Err(StoreError::SessionNotFound(_)) => {
                    if index.entries.remove(&file.key).is_some() {
                        index_changed = true;
                    }
                }
                Err(err @ StoreError::CorruptedLog { .. }) => {
                    tracing::warn!(
                        session_id = %file.session_id,
                        error = %err,
                        "skipping corrupted or incompatible session file during list_sessions"
                    );
                    index
                        .entries
                        .insert(file.key, IndexedSession::invalid(file.stamp));
                    index_changed = true;
                }
                Err(err) => {
                    tracing::warn!(
                        session_id = %file.session_id,
                        error = %err,
                        "skipping unreadable session file during list_sessions"
                    );
                    if index.entries.remove(&file.key).is_some() {
                        index_changed = true;
                    }
                }
            }
        }

        let before_prune = index.entries.len();
        index.entries.retain(|key, _| seen_keys.contains(key));
        if index.entries.len() != before_prune {
            index_changed = true;
        }

        if index_changed {
            let _index_guard = self.index_lock.lock().await;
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

        sort_sessions_desc(&mut metas);
        Ok(metas)
    }
}

#[cfg(test)]
mod tests {
    use medal_protocol::{ContentBlock, EntryPayload};
    use tempfile::tempdir;
    use tokio::fs;

    use super::*;
    use crate::index::INDEX_FILE_NAME;

    impl JsonlSessionStore {
        fn parse_count(&self) -> usize {
            self.parse_count.load(Ordering::Relaxed)
        }

        fn reset_parse_count(&self) {
            self.parse_count.store(0, Ordering::Relaxed);
        }
    }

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
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/tmp/repo-a".to_owned()),
                thinking: None,
                policy_mode: None,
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
                provider: Some("openai".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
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
                provider: None,
                system_prompt: "s".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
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
    #[allow(clippy::too_many_lines)]
    async fn jsonl_store_recovers_trailing_nul_blocks_and_partial_json_nul_tail() {
        let dir = tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let strict_store = JsonlSessionStore::new(dir.path()).with_recover_truncated_tail(false);
        let sid = SessionId::new();

        let e1 = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-4".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            2_000,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("after power loss")],
            },
        );
        let valid_line = format!("{}\n", serde_json::to_string(&e1).unwrap());
        let path = store.session_file_path(&sid);

        let nul_cases: Vec<Vec<u8>> = vec![
            // 1. 纯 NUL 零字节块尾
            [valid_line.as_bytes(), &[0u8; 4096]].concat(),
            // 2. 部分 JSON + NUL 尾
            [
                valid_line.as_bytes(),
                br#"{"schema_version":1,"id":"partial"#,
                &[0u8; 1024],
            ]
            .concat(),
            // 3. UTF-8 字符截断 + NUL 尾
            [
                valid_line.as_bytes(),
                b"{\"schema_version\":1,\"id\":\"\xe4\xb8",
                &[0u8; 512],
            ]
            .concat(),
            // 4. 仅含空白后跟全 NUL 尾
            [valid_line.as_bytes(), b"   \0\0\0\0"].concat(),
        ];

        for corrupted in nul_cases {
            fs::write(&path, &corrupted).await.unwrap();

            // 容错模式下可读出完整前缀，且严格模式下拒绝
            assert_eq!(store.load_entries(&sid).await.unwrap(), vec![e1.clone()]);
            assert!(matches!(
                strict_store.load_entries(&sid).await,
                Err(StoreError::CorruptedLog { line: 2, .. })
            ));

            // 追加新记录时将尾部 NUL 块截断回上一个合法换行边界，随后严格模式可读通
            store.append(&sid, &e2).await.unwrap();
            assert_eq!(
                strict_store.load_entries(&sid).await.unwrap(),
                vec![e1.clone(), e2.clone()]
            );
        }

        // 5. 完整合法的 SessionEntry 后仅跟纯 NUL 字节块时必须恢复该条目（而非静默删除！），
        // 并在下次追加时仅截断 NUL 后缀并补齐换行符
        let e3 = SessionEntry::new(
            Some(e2.id),
            3_000,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("after recovered nul entry")],
            },
        );
        let valid_before_nul = [
            valid_line.as_bytes(),
            serde_json::to_string(&e2).unwrap().as_bytes(),
            &[0u8; 512],
        ]
        .concat();
        fs::write(&path, &valid_before_nul).await.unwrap();
        assert_eq!(
            store.load_entries(&sid).await.unwrap(),
            vec![e1.clone(), e2.clone()]
        );
        store.append(&sid, &e3).await.unwrap();
        assert_eq!(
            strict_store.load_entries(&sid).await.unwrap(),
            vec![e1.clone(), e2.clone(), e3.clone()]
        );

        // 6. NUL 之后若出现任何非 NUL 字节（非掉电尾部清零块），必须上报 CorruptedLog 而非静默吞掉
        for non_zero_after_nul in [
            [valid_line.as_bytes(), b"\0\0\0{\"schema_version\":1"].concat(),
            [
                valid_line.as_bytes(),
                serde_json::to_string(&e2).unwrap().as_bytes(),
                b"\0\0trailing-garbage",
            ]
            .concat(),
        ] {
            fs::write(&path, &non_zero_after_nul).await.unwrap();
            assert!(matches!(
                store.load_entries(&sid).await,
                Err(StoreError::CorruptedLog { line: 2, .. })
            ));
        }

        // 文件仅含纯 NUL 块（首条写入前掉电）也可干净截断恢复
        fs::write(&path, vec![0u8; 512]).await.unwrap();
        assert_eq!(store.load_entries(&sid).await.unwrap().len(), 0);
        store.append(&sid, &e1).await.unwrap();
        assert_eq!(
            strict_store.load_entries(&sid).await.unwrap(),
            vec![e1.clone()]
        );

        // 中间行含 NUL 且以换行结束时绝不静默跳过
        let mid_nul = [
            valid_line.as_bytes(),
            b"\0\0\0\n",
            serde_json::to_string(&e2).unwrap().as_bytes(),
            b"\n",
        ]
        .concat();
        fs::write(&path, mid_nul).await.unwrap();
        assert!(matches!(
            store.load_entries(&sid).await,
            Err(StoreError::CorruptedLog { line: 2, .. })
        ));
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn list_sessions_uses_index_cache_and_updates_on_change_or_removal() {
        let dir = tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let s1 = SessionId::new();
        let s2 = SessionId::new();

        let s1_e1 = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "m1".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/repo/one".to_owned()),
                thinking: None,
                policy_mode: None,
            },
        );
        let s2_e1 = SessionEntry::new(
            None,
            2_000,
            EntryPayload::SessionCreated {
                model: "m2".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/repo/two".to_owned()),
                thinking: None,
                policy_mode: None,
            },
        );

        // 直接写盘（模拟历史目录尚未生成 index.json）
        fs::write(
            store.session_file_path(&s1),
            format!("{}\n", serde_json::to_string(&s1_e1).unwrap()),
        )
        .await
        .unwrap();
        fs::write(
            store.session_file_path(&s2),
            format!("{}\n", serde_json::to_string(&s2_e1).unwrap()),
        )
        .await
        .unwrap();

        let index_path = dir.path().join(INDEX_FILE_NAME);
        assert!(!index_path.exists());

        // 首次 list_sessions：冷缓存解析 2 个文件并落盘 index.json
        store.reset_parse_count();
        let first = store.list_sessions().await.unwrap();
        assert_eq!(first.len(), 2);
        assert_eq!(store.parse_count(), 2);
        assert!(index_path.exists());

        // 第二次 list_sessions：全部命中 index.json，零文件解析
        store.reset_parse_count();
        let second = store.list_sessions().await.unwrap();
        assert_eq!(second, first);
        assert_eq!(store.parse_count(), 0);

        // 外部修改 s1.jsonl 后：仅重解析变更的 s1，s2 依然命中缓存
        let s1_e2 = SessionEntry::new(
            Some(s1_e1.id),
            3_000,
            EntryPayload::SessionRenamed {
                title: "updated externally".to_owned(),
            },
        );
        let updated_raw = format!(
            "{}\n{}\n",
            serde_json::to_string(&s1_e1).unwrap(),
            serde_json::to_string(&s1_e2).unwrap()
        );
        fs::write(store.session_file_path(&s1), updated_raw)
            .await
            .unwrap();

        store.reset_parse_count();
        let third = store.list_sessions().await.unwrap();
        assert_eq!(store.parse_count(), 1);
        assert_eq!(third.len(), 2);
        assert_eq!(third[0].id, s1);
        assert_eq!(third[0].title.as_deref(), Some("updated externally"));
        assert_eq!(third[0].entry_count, 2);

        // 再次调用 list_sessions：更新后也全部命中缓存
        store.reset_parse_count();
        let fourth = store.list_sessions().await.unwrap();
        assert_eq!(store.parse_count(), 0);
        assert_eq!(fourth, third);

        // 通过 store.append() 追加：增量刷新 index.json，下次 list_sessions 零解析即得最新元数据
        let s2_e2 = SessionEntry::new(
            Some(s2_e1.id),
            4_000,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("appended fresh title")],
            },
        );
        store.reset_parse_count();
        store.append(&s2, &s2_e2).await.unwrap();
        let fifth = store.list_sessions().await.unwrap();
        assert_eq!(store.parse_count(), 0);
        assert_eq!(fifth[0].id, s2);
        assert_eq!(fifth[0].title.as_deref(), Some("appended fresh title"));
        assert_eq!(fifth[0].entry_count, 2);

        // 删除 s1.jsonl：list_sessions 从结果和 index.json 中同步清理已删会话
        fs::remove_file(store.session_file_path(&s1)).await.unwrap();
        store.reset_parse_count();
        let sixth = store.list_sessions().await.unwrap();
        assert_eq!(store.parse_count(), 0);
        assert_eq!(sixth.len(), 1);
        assert_eq!(sixth[0].id, s2);

        let on_disk_index: SessionIndex =
            serde_json::from_slice(&fs::read(&index_path).await.unwrap()).unwrap();
        assert_eq!(on_disk_index.entries.len(), 1);
        assert!(on_disk_index.entries.contains_key(&session_file_key(&s2)));
        assert!(!on_disk_index.entries.contains_key(&session_file_key(&s1)));
    }

    #[tokio::test]
    async fn list_sessions_rebuilds_corrupted_or_outdated_index_gracefully() {
        let dir = tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let sid = SessionId::new();
        let root = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "m1".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        store.append(&sid, &root).await.unwrap();

        let index_path = dir.path().join(INDEX_FILE_NAME);
        fs::write(&index_path, b"{not-valid-json").await.unwrap();

        store.reset_parse_count();
        let rebuilt = store.list_sessions().await.unwrap();
        assert_eq!(store.parse_count(), 1);
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(rebuilt[0].id, sid);

        // 重建后的 index.json 可供下次命中缓存
        store.reset_parse_count();
        let cached = store.list_sessions().await.unwrap();
        assert_eq!(store.parse_count(), 0);
        assert_eq!(cached, rebuilt);

        // 未来版本索引同样优雅回退重建
        fs::write(&index_path, br#"{"version":99,"entries":{}}"#)
            .await
            .unwrap();
        store.reset_parse_count();
        let upgraded = store.list_sessions().await.unwrap();
        assert_eq!(store.parse_count(), 1);
        assert_eq!(upgraded, rebuilt);
    }

    #[tokio::test]
    async fn append_invalidates_index_on_branch_switch_so_list_reflects_active_branch() {
        let dir = tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let sid = SessionId::new();

        let root = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "model-a".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let abandoned_rename = SessionEntry::new(
            Some(root.id),
            200,
            EntryPayload::SessionRenamed {
                title: "abandoned branch title".to_owned(),
            },
        );
        let abandoned_model = SessionEntry::new(
            Some(abandoned_rename.id),
            210,
            EntryPayload::ModelChanged {
                previous: "model-a".to_owned(),
                current: "model-b".to_owned(),
                provider: None,
            },
        );
        store.append(&sid, &root).await.unwrap();
        store.append(&sid, &abandoned_rename).await.unwrap();
        store.append(&sid, &abandoned_model).await.unwrap();

        let before_switch = store.list_sessions().await.unwrap();
        assert_eq!(before_switch[0].model, "model-b");
        assert_eq!(
            before_switch[0].title.as_deref(),
            Some("abandoned branch title")
        );

        let switch = SessionEntry::new(
            Some(root.id),
            300,
            EntryPayload::BranchSwitched {
                target_entry_id: root.id,
            },
        );
        store.append(&sid, &switch).await.unwrap();

        // BranchSwitched 失效单条缓存，list_sessions 重算活跃分支后回到 model-a 与空标题
        store.reset_parse_count();
        let after_switch = store.list_sessions().await.unwrap();
        assert_eq!(store.parse_count(), 1);
        assert_eq!(after_switch[0].model, "model-a");
        assert_eq!(after_switch[0].title, None);
        assert_eq!(after_switch[0].entry_count, 4);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn list_sessions_skips_corrupted_and_incompatible_files_without_failing() {
        let dir = tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());

        let healthy_a = SessionId::new();
        let healthy_b = SessionId::new();
        let mid_corrupt = SessionId::new();
        let future_schema = SessionId::new();
        let unknown_payload = SessionId::new();

        let e_a = SessionEntry::new(
            None,
            1_000,
            EntryPayload::SessionCreated {
                model: "m-a".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let e_b = SessionEntry::new(
            None,
            2_000,
            EntryPayload::SessionCreated {
                model: "m-b".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );

        store.append(&healthy_a, &e_a).await.unwrap();
        store.append(&healthy_b, &e_b).await.unwrap();

        // 1. 中间行损坏
        let bad_mid = format!(
            "{}\nnot-valid-json\n{}\n",
            serde_json::to_string(&e_a).unwrap(),
            serde_json::to_string(&e_b).unwrap()
        );
        fs::write(store.session_file_path(&mid_corrupt), bad_mid)
            .await
            .unwrap();

        // 2. 不兼容的未来 schema_version
        let mut future_entry = e_a.clone();
        future_entry.schema_version = PROTOCOL_SCHEMA_VERSION + 99;
        fs::write(
            store.session_file_path(&future_schema),
            format!("{}\n", serde_json::to_string(&future_entry).unwrap()),
        )
        .await
        .unwrap();

        // 3. 未知事件变体（高版本协议字段）
        let unknown_json = format!(
            r#"{{"schema_version":1,"id":"{}","timestamp_ms":3000,"payload":{{"kind":"future_event_v99"}}}}"#,
            e_a.id
        );
        fs::write(
            store.session_file_path(&unknown_payload),
            format!("{unknown_json}\n"),
        )
        .await
        .unwrap();

        // 单独读取损坏/不兼容文件仍严格报错
        assert!(matches!(
            store.load_entries(&mid_corrupt).await,
            Err(StoreError::CorruptedLog { line: 2, .. })
        ));
        assert!(matches!(
            store.load_entries(&future_schema).await,
            Err(StoreError::CorruptedLog { line: 1, .. })
        ));
        assert!(matches!(
            store.load_entries(&unknown_payload).await,
            Err(StoreError::CorruptedLog { line: 1, .. })
        ));

        // 但 list_sessions() 跳过全部异常文件，正常返回健康会话
        store.reset_parse_count();
        let listed = store.list_sessions().await.unwrap();
        let ids: Vec<SessionId> = listed.iter().map(|m| m.id).collect();
        assert_eq!(ids, vec![healthy_b, healthy_a]);
        assert!(store.parse_count() >= 3);

        // 负缓存命中：再次调用 list_sessions() 时不再重复解析未变化的损坏/未来 schema 文件
        store.reset_parse_count();
        let listed_again = store.list_sessions().await.unwrap();
        assert_eq!(listed_again, listed);
        assert_eq!(
            store.parse_count(),
            0,
            "negative cache should skip re-parsing unchanged corrupted/incompatible files"
        );

        // 一旦异常文件被修复（FileStamp 变化），应重新解析并恢复展示
        let repaired_entry = SessionEntry::new(
            None,
            3_000,
            EntryPayload::SessionCreated {
                model: "m-repaired".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        fs::write(
            store.session_file_path(&mid_corrupt),
            format!("{}\n", serde_json::to_string(&repaired_entry).unwrap()),
        )
        .await
        .unwrap();
        store.reset_parse_count();
        let after_repair = store.list_sessions().await.unwrap();
        assert_eq!(store.parse_count(), 1);
        let after_ids: Vec<SessionId> = after_repair.iter().map(|m| m.id).collect();
        assert_eq!(after_ids, vec![mid_corrupt, healthy_b, healthy_a]);
    }

    #[tokio::test]
    async fn concurrent_multi_handle_appends_are_serialized_by_os_file_lock() {
        let dir = tempdir().unwrap();
        let sid = SessionId::new();

        // 预先写入含尾部 NUL 块的初始日志，验证并发多句柄下尾部恢复与追加不会相互破坏
        let root = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-4".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let init_store = JsonlSessionStore::new(dir.path());
        init_store.append(&sid, &root).await.unwrap();
        let path = init_store.session_file_path(&sid);
        let mut with_nul = fs::read(&path).await.unwrap();
        with_nul.extend_from_slice(&[0u8; 256]);
        fs::write(&path, with_nul).await.unwrap();

        // 8 个彼此独立的 JsonlSessionStore 实例（不共享进程内 session_locks），完全依赖 OS fd-lock 串行化
        let handle_count = 8usize;
        let entries_per_handle = 10usize;
        let mut tasks = Vec::new();
        for worker in 0..handle_count {
            let root_path = dir.path().to_path_buf();
            let parent_id = root.id;
            tasks.push(tokio::spawn(async move {
                let store = JsonlSessionStore::new(&root_path);
                for seq in 0..entries_per_handle {
                    let entry = SessionEntry::new(
                        Some(parent_id),
                        1_000 + i64::try_from(worker * 100 + seq).unwrap(),
                        EntryPayload::UserMessage {
                            content: vec![ContentBlock::text(format!(
                                "worker-{worker}-seq-{seq}-{}",
                                "x".repeat(256)
                            ))],
                        },
                    );
                    store.append(&sid, &entry).await.unwrap();
                    if seq % 3 == 0 {
                        let snapshot = store.load_entries(&sid).await.unwrap();
                        assert_ne!(snapshot.len(), 0);
                    }
                }
            }));
        }

        for task in tasks {
            task.await.unwrap();
        }

        let strict_verifier = JsonlSessionStore::new(dir.path()).with_recover_truncated_tail(false);
        let all_entries = strict_verifier.load_entries(&sid).await.unwrap();
        assert_eq!(all_entries.len(), 1 + handle_count * entries_per_handle);
        assert_eq!(all_entries[0], root);

        let metas = strict_verifier.list_sessions().await.unwrap();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].id, sid);
        assert_eq!(metas[0].entry_count, 1 + handle_count * entries_per_handle);
    }

    #[tokio::test]
    async fn session_locks_weak_map_reclaims_unused_entries() {
        let dir = tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());

        let mut held_ids = Vec::new();
        for _ in 0..20 {
            let sid = SessionId::new();
            let entry = SessionEntry::new(
                None,
                100,
                EntryPayload::SessionCreated {
                    model: "m".to_owned(),
                    provider: None,
                    system_prompt: "s".to_owned(),
                    workspace_root: None,
                    thinking: None,
                    policy_mode: None,
                },
            );
            store.append(&sid, &entry).await.unwrap();
            held_ids.push(sid);
        }

        // 所有 append 返回后不再持有任何 Arc<Mutex<()>>，所有 Weak 均已失效
        {
            let map = store.session_locks.lock().await;
            assert!(map.values().all(|w| w.upgrade().is_none()));
        }

        // 下一次获取任意新会话锁时自动清理已失效条目，map 仅保留当前活跃条目
        let active_sid = SessionId::new();
        let active_guard = store.lock_for(active_sid).await;
        {
            let map = store.session_locks.lock().await;
            assert_eq!(map.len(), 1);
            assert!(map.contains_key(&active_sid));
            assert!(map.get(&active_sid).and_then(Weak::upgrade).is_some());
        }

        // 同会话并发持有时复用同一把锁
        let same_guard = store.lock_for(active_sid).await;
        assert!(Arc::ptr_eq(&active_guard, &same_guard));
        drop(same_guard);
        drop(active_guard);

        let next_sid = SessionId::new();
        let _next_guard = store.lock_for(next_sid).await;
        {
            let map = store.session_locks.lock().await;
            assert_eq!(map.len(), 1);
            assert!(map.contains_key(&next_sid));
            assert!(!map.contains_key(&active_sid));
        }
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
    async fn combined_change_matches_incremental_index_and_replay() {
        use medal_protocol::PolicyMode;
        let dir = tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let sid = SessionId::new();
        let root = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "shared-model".into(),
                provider: Some("old".into()),
                system_prompt: "sys".into(),
                workspace_root: None,
                thinking: None,
                policy_mode: Some(PolicyMode::Standard),
            },
        );
        let change = SessionEntry::new(
            Some(root.id),
            200,
            EntryPayload::ModelAndPolicyChanged {
                previous: "shared-model".into(),
                current: "shared-model".into(),
                provider: Some("new".into()),
                previous_mode: PolicyMode::Standard,
                current_mode: PolicyMode::Plan,
            },
        );
        store.append(&sid, &root).await.unwrap();
        store.append(&sid, &change).await.unwrap();
        store.reset_parse_count();
        let indexed = store.list_sessions().await.unwrap();
        assert_eq!(store.parse_count(), 0);
        let entries = store.load_entries(&sid).await.unwrap();
        assert_eq!(entries, vec![root, change]);
        let meta = medal_protocol::build_session_meta(sid, &entries).unwrap();
        assert_eq!(meta.provider.as_deref(), Some("new"));
        assert_eq!(meta.policy_mode, Some(PolicyMode::Plan));
        assert_eq!(indexed, vec![meta]);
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
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/work/medal".to_owned()),
                thinking: Some(medal_protocol::ThinkingConfig::adaptive(
                    medal_protocol::ReasoningEffort::Medium,
                )),
                policy_mode: Some(medal_protocol::PolicyMode::Standard),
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
                provider: Some("openai".to_owned()),
            },
        );
        let e4 = SessionEntry::new(
            Some(e3.id),
            400,
            EntryPayload::SessionRenamed {
                title: "custom session title".to_owned(),
            },
        );
        let e5 = SessionEntry::new(
            Some(e4.id),
            500,
            EntryPayload::PolicyModeChanged {
                previous: medal_protocol::PolicyMode::Standard,
                current: medal_protocol::PolicyMode::AutoEdit,
            },
        );
        let e6 = SessionEntry::new(
            Some(e5.id),
            600,
            EntryPayload::ThinkingChanged {
                thinking: medal_protocol::ThinkingConfig::adaptive(
                    medal_protocol::ReasoningEffort::High,
                ),
            },
        );
        for e in [&e1, &e2, &e3, &e4, &e5, &e6] {
            store.append(&sid, e).await.unwrap();
        }

        store.reset_parse_count();
        let metas = store.list_sessions().await.unwrap();
        assert_eq!(store.parse_count(), 0);
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].model, "gpt-6.3-astra");
        assert_eq!(metas[0].provider.as_deref(), Some("openai"));
        assert_eq!(
            metas[0].policy_mode,
            Some(medal_protocol::PolicyMode::AutoEdit)
        );
        assert_eq!(
            metas[0].thinking_effort,
            Some(medal_protocol::ReasoningEffort::High)
        );
        assert_eq!(metas[0].title.as_deref(), Some("custom session title"));
        assert_eq!(metas[0].workspace_root.as_deref(), Some("/work/medal"));
    }

    #[tokio::test]
    async fn append_offloads_large_inline_media_to_blob_store_with_index_cache() {
        use base64::Engine as _;
        use base64::engine::general_purpose::STANDARD as BASE64;
        use medal_protocol::MediaSource;

        let dir = tempdir().unwrap();
        let store = JsonlSessionStore::new(dir.path());
        let sid = SessionId::new();

        let root = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let raw_png = vec![0x89u8; DEFAULT_BLOB_OFFLOAD_THRESHOLD_BYTES + 1024];
        let media_entry = SessionEntry::new(
            Some(root.id),
            200,
            EntryPayload::UserMessage {
                content: vec![
                    ContentBlock::text("inspect screenshot"),
                    ContentBlock::image_base64("image/png", BASE64.encode(&raw_png)),
                ],
            },
        );

        store.append(&sid, &root).await.unwrap();
        store.append(&sid, &media_entry).await.unwrap();

        let loaded = store.load_entries(&sid).await.unwrap();
        assert_eq!(loaded.len(), 2);
        let EntryPayload::UserMessage { content } = &loaded[1].payload else {
            panic!("expected user message");
        };
        let ContentBlock::Image { source, .. } = &content[1] else {
            panic!("expected image content block");
        };
        assert!(matches!(source, MediaSource::BlobRef { .. }));
        assert_eq!(store.blob_store().load_bytes(source).unwrap(), raw_png);

        // 增量索引缓存应零解析命中
        store.reset_parse_count();
        let metas = store.list_sessions().await.unwrap();
        assert_eq!(store.parse_count(), 0);
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].title.as_deref(), Some("inspect screenshot"));
        assert_eq!(metas[0].entry_count, 2);
    }
}
