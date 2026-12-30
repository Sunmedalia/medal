//! Sidecar 会话元数据索引（`<root_dir>/index.json`）与原子持久化工具。
//!
//! 用于消除 `list_sessions()` 每次对全目录 `.jsonl` 文件执行 O(S × E) 全量反序列化的瓶颈：
//! 按 `(mtime_secs, mtime_nanos, size)` 校验缓存命中，仅在未命中或变更时解析单个日志文件，
//! 并通过临时文件 + `sync_all` + 原子 `rename` + 父目录 `fsync` 保证崩溃一致性。

use std::collections::{BTreeMap, HashSet};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use medal_protocol::{EntryId, EntryPayload, SessionEntry, SessionId, SessionMeta};
use serde::{Deserialize, Serialize};

use crate::{build_session_meta_with_head, extract_title_from_blocks};

/// Sidecar 索引文件名。
pub(crate) const INDEX_FILE_NAME: &str = "index.json";
/// 保护 `index.json` 跨进程读-改-写的独立锁文件（不以 `.jsonl` 结尾）。
const INDEX_LOCK_FILE_NAME: &str = ".index.lock";
/// Sidecar 索引格式版本号。
const INDEX_SCHEMA_VERSION: u16 = 1;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 用于校验 `.jsonl` 文件内容是否发生变化的轻量文件指纹 `(mtime_secs, mtime_nanos, size)`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileStamp {
    pub(crate) mtime_secs: i64,
    pub(crate) mtime_nanos: u32,
    pub(crate) size: u64,
}

impl FileStamp {
    pub(crate) fn from_metadata(meta: &Metadata) -> Self {
        let size = meta.len();
        let (mtime_secs, mtime_nanos) = match meta.modified() {
            Ok(modified) => match modified.duration_since(UNIX_EPOCH) {
                Ok(dur) => (
                    i64::try_from(dur.as_secs()).unwrap_or(i64::MAX),
                    dur.subsec_nanos(),
                ),
                Err(err) => {
                    let dur = err.duration();
                    let secs = i64::try_from(dur.as_secs()).unwrap_or(i64::MAX);
                    (-secs, dur.subsec_nanos())
                }
            },
            Err(_) => (0, 0),
        };
        Self {
            mtime_secs,
            mtime_nanos,
            size,
        }
    }

    /// 判断 `self` 是否严格领先于 `other`（用于合并并发 `append()` 与 `list_sessions()` 的索引更新）。
    pub(crate) fn is_strictly_ahead_of(self, other: Self) -> bool {
        let self_time = (self.mtime_secs, self.mtime_nanos);
        let other_time = (other.mtime_secs, other.mtime_nanos);
        (self_time > other_time && self.size >= other.size)
            || (self_time == other_time && self.size > other.size)
    }
}

/// 单个会话在 `index.json` 中的缓存记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct IndexedSession {
    pub(crate) mtime_secs: i64,
    pub(crate) mtime_nanos: u32,
    pub(crate) size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) head_entry_id: Option<EntryId>,
    pub(crate) meta: SessionMeta,
}

impl IndexedSession {
    pub(crate) fn new(stamp: FileStamp, head_entry_id: Option<EntryId>, meta: SessionMeta) -> Self {
        Self {
            mtime_secs: stamp.mtime_secs,
            mtime_nanos: stamp.mtime_nanos,
            size: stamp.size,
            head_entry_id,
            meta,
        }
    }

    pub(crate) fn stamp(&self) -> FileStamp {
        FileStamp {
            mtime_secs: self.mtime_secs,
            mtime_nanos: self.mtime_nanos,
            size: self.size,
        }
    }
}

/// 持久化到 `<root_dir>/index.json` 的目录级会话元数据索引。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionIndex {
    pub(crate) version: u16,
    pub(crate) entries: BTreeMap<String, IndexedSession>,
}

impl Default for SessionIndex {
    fn default() -> Self {
        Self {
            version: INDEX_SCHEMA_VERSION,
            entries: BTreeMap::new(),
        }
    }
}

/// 读取 `index.json` 时的初始健康状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IndexLoadState {
    /// 磁盘存在且版本与 JSON 结构均合法。
    Valid,
    /// 索引文件尚不存在。
    Missing,
    /// 索引文件损坏或版本不兼容，需要重建覆写。
    Corrupted,
}

/// 统一生成会话文件在 `index.json` 中的键名（`<session_id>.jsonl`）。
pub(crate) fn session_file_key(session_id: &SessionId) -> String {
    format!("{session_id}.jsonl")
}

/// 尽力而为地对父目录执行 `fsync`（在不支持目录 `sync_all` 的平台上静默降级）。
pub(crate) fn sync_dir_best_effort(dir: &Path) {
    match File::open(dir) {
        Ok(dir_file) => {
            if let Err(err) = dir_file.sync_all() {
                tracing::debug!(
                    dir = %dir.display(),
                    error = %err,
                    "best-effort parent directory fsync unsupported or failed"
                );
            }
        }
        Err(err) => {
            tracing::debug!(
                dir = %dir.display(),
                error = %err,
                "failed to open parent directory for best-effort fsync"
            );
        }
    }
}

/// 带 `EINTR` 重试的独占 OS 文件锁执行辅助函数。
pub(crate) fn with_write_lock<T, E>(
    lock: &mut fd_lock::RwLock<File>,
    map_lock_err: impl Fn(std::io::Error) -> E,
    f: impl FnOnce(&mut File) -> Result<T, E>,
) -> Result<T, E> {
    loop {
        match lock.write() {
            Ok(mut guard) => return f(&mut guard),
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(map_lock_err(err)),
        }
    }
}

/// 带 `EINTR` 重试的共享 OS 文件锁获取辅助函数。
pub(crate) fn lock_read_retry(
    lock: &fd_lock::RwLock<File>,
) -> std::io::Result<fd_lock::RwLockReadGuard<'_, File>> {
    loop {
        match lock.read() {
            Ok(guard) => return Ok(guard),
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

/// 从磁盘加载 `index.json`；若缺失、损坏或版本不兼容则优雅回退为空索引。
pub(crate) fn load_index_from_disk(root_dir: &Path) -> (SessionIndex, IndexLoadState) {
    let path = root_dir.join(INDEX_FILE_NAME);
    match std::fs::read(&path) {
        Ok(bytes) => match serde_json::from_slice::<SessionIndex>(&bytes) {
            Ok(index) if index.version == INDEX_SCHEMA_VERSION => (index, IndexLoadState::Valid),
            Ok(index) => {
                tracing::warn!(
                    path = %path.display(),
                    version = index.version,
                    expected = INDEX_SCHEMA_VERSION,
                    "session index version mismatch; rebuilding index"
                );
                (SessionIndex::default(), IndexLoadState::Corrupted)
            }
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "corrupted session index; rebuilding index"
                );
                (SessionIndex::default(), IndexLoadState::Corrupted)
            }
        },
        Err(err) if err.kind() == ErrorKind::NotFound => {
            (SessionIndex::default(), IndexLoadState::Missing)
        }
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to read session index; rebuilding index"
            );
            (SessionIndex::default(), IndexLoadState::Corrupted)
        }
    }
}

fn open_index_lock(root_dir: &Path) -> std::io::Result<fd_lock::RwLock<File>> {
    let lock_path = root_dir.join(INDEX_LOCK_FILE_NAME);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)?;
    Ok(fd_lock::RwLock::new(file))
}

/// 通过同目录唯一临时文件 + `sync_all` + 原子 `rename` + 父目录 `fsync` 写入 `index.json`。
fn write_index_atomic(root_dir: &Path, index: &SessionIndex) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(index)
        .map_err(|err| std::io::Error::new(ErrorKind::InvalidData, err))?;

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_path = root_dir.join(format!(".{INDEX_FILE_NAME}.{pid}.{seq}.tmp"));
    let final_path = root_dir.join(INDEX_FILE_NAME);

    let write_res = (|| -> std::io::Result<()> {
        let mut tmp_file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp_path)?;
        tmp_file.write_all(&bytes)?;
        tmp_file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp_path, &final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    sync_dir_best_effort(root_dir);
    Ok(())
}

/// 在 OS 索引锁保护下持久化 `list_sessions()` 扫描结果，同时保留并发 `append()` 写入的更新记录。
pub(crate) fn persist_scanned_index(
    root_dir: &Path,
    mut scanned: SessionIndex,
    seen_keys: &HashSet<String>,
) -> std::io::Result<()> {
    let mut lock = open_index_lock(root_dir)?;
    with_write_lock(&mut lock, std::convert::identity, |_| {
        let (on_disk, state) = load_index_from_disk(root_dir);
        if state == IndexLoadState::Valid {
            for (key, disk_entry) in on_disk.entries {
                if !seen_keys.contains(&key) {
                    continue;
                }
                let keep_disk = scanned.entries.get(&key).is_some_and(|scanned_entry| {
                    disk_entry
                        .stamp()
                        .is_strictly_ahead_of(scanned_entry.stamp())
                });
                if keep_disk {
                    scanned.entries.insert(key, disk_entry);
                }
            }
        }

        write_index_atomic(root_dir, &scanned)
    })
}

/// 在 `append()` 落盘后更新或失效对应会话的索引条目，避免下次 `list_sessions()` 全量重扫。
pub(crate) fn update_index_after_append(
    root_dir: &Path,
    session_id: SessionId,
    entry: &SessionEntry,
    prev_stamp: Option<FileStamp>,
    new_stamp: FileStamp,
    repaired: bool,
) -> std::io::Result<()> {
    let mut lock = open_index_lock(root_dir)?;
    with_write_lock(&mut lock, std::convert::identity, |_| {
        let (mut index, state) = load_index_from_disk(root_dir);
        let key = session_file_key(&session_id);

        if let Some(existing) = index.entries.get(&key)
            && existing.stamp().is_strictly_ahead_of(new_stamp)
        {
            return Ok(());
        }

        let is_fresh_file = !repaired && prev_stamp.is_none_or(|stamp| stamp.size == 0);
        if is_fresh_file {
            if let Some((meta, head_entry_id)) =
                build_session_meta_with_head(session_id, std::slice::from_ref(entry))
            {
                index
                    .entries
                    .insert(key, IndexedSession::new(new_stamp, head_entry_id, meta));
                write_index_atomic(root_dir, &index)?;
            }
            return Ok(());
        }

        if !repaired
            && let Some(existing) = index.entries.get(&key)
            && prev_stamp == Some(existing.stamp())
            && let Some(updated) = apply_incremental_append(existing, entry, new_stamp)
        {
            index.entries.insert(key, updated);
            write_index_atomic(root_dir, &index)?;
            return Ok(());
        }

        // 发生分叉切换、尾部修复或本地缓存基线不一致时，移除旧条目，下次 list_sessions 仅重读该单文件。
        if index.entries.remove(&key).is_some() && state == IndexLoadState::Valid {
            write_index_atomic(root_dir, &index)?;
        }

        Ok(())
    })
}

fn apply_incremental_append(
    existing: &IndexedSession,
    entry: &SessionEntry,
    new_stamp: FileStamp,
) -> Option<IndexedSession> {
    if matches!(
        entry.payload,
        EntryPayload::BranchSwitched { .. } | EntryPayload::SessionCreated { .. }
    ) {
        return None;
    }
    if existing.head_entry_id.is_none() || entry.parent_id != existing.head_entry_id {
        return None;
    }

    let mut meta = existing.meta.clone();
    meta.updated_at_ms = entry.timestamp_ms;
    meta.entry_count = meta.entry_count.saturating_add(1);

    match &entry.payload {
        EntryPayload::ModelChanged { current, .. } => {
            meta.model.clone_from(current);
        }
        EntryPayload::SessionRenamed { title } => {
            meta.title = Some(title.clone());
        }
        EntryPayload::UserMessage { content } if meta.title.is_none() => {
            meta.title = extract_title_from_blocks(content);
        }
        _ => {}
    }

    Some(IndexedSession::new(new_stamp, Some(entry.id), meta))
}
