//! Sidecar 会话元数据索引（`<root_dir>/index.json`）、有界增量与原子持久化工具。
//!
//! 用于消除 `list_sessions()` 每次对全目录 `.jsonl` 文件执行 O(S × E) 全量反序列化的瓶颈：
//! 按 `(mtime_secs, mtime_nanos, size)` 校验缓存命中，仅在未命中或变更时解析单个日志文件，
//! 并通过临时文件 + `sync_all` + 原子 `rename` + 父目录 `fsync` 保证崩溃一致性。

mod delta;

use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{BufWriter, ErrorKind, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use medal_protocol::{
    EntryId, EntryPayload, PolicyMode, ReasoningEffort, SessionEntry, SessionId, SessionMeta,
    StopReason,
};
use serde::{Deserialize, Serialize};

use crate::{build_session_meta_with_head, extract_title_from_blocks};

/// Sidecar 索引文件名。
pub(crate) const INDEX_FILE_NAME: &str = "index.json";
/// 保护 `index.json` 及其增量跨进程读-改-写的独立锁文件（不以 `.jsonl` 结尾）。
const INDEX_LOCK_FILE_NAME: &str = ".index.lock";
/// Sidecar 索引格式版本号（v2 新增 `provider` / `policy_mode` / `thinking_effort` 索引字段）。
const INDEX_SCHEMA_VERSION: u16 = 2;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 用于校验 `.jsonl` 文件内容是否发生变化的轻量文件指纹 `(mtime_secs, mtime_nanos, size)`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

    #[cfg(unix)]
    #[allow(clippy::useless_conversion)]
    pub(crate) fn from_unix_stat(st: &rustix::fs::Stat) -> Self {
        let st_mtime = i64::from(st.st_mtime);
        let st_mtime_nsec = i64::from(st.st_mtime_nsec);
        let size = u64::try_from(st.st_size).unwrap_or(0);
        let nsec = u32::try_from(st_mtime_nsec).unwrap_or(0);
        let (mtime_secs, mtime_nanos) = if st_mtime < 0 && nsec > 0 {
            (
                st_mtime.saturating_add(1),
                1_000_000_000_u32.saturating_sub(nsec),
            )
        } else {
            (st_mtime, nsec)
        };
        Self {
            mtime_secs,
            mtime_nanos,
            size,
        }
    }

    /// 判断 `self` 是否严格领先于 `other`（用于合并并发 `append()` 与 `list_sessions()` 的索引更新）。
    ///
    /// 只要修改时间严格更新（包含 NUL 尾部截断修复导致文件变小的场景），即视为领先。
    pub(crate) fn is_strictly_ahead_of(self, other: Self) -> bool {
        let self_time = (self.mtime_secs, self.mtime_nanos);
        let other_time = (other.mtime_secs, other.mtime_nanos);
        self_time > other_time || (self_time == other_time && self.size > other.size)
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(flag: &bool) -> bool {
    !*flag
}

/// 单个会话在 `index.json` 中的缓存记录（同时支持损坏/不兼容文件的负缓存哨兵）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct IndexedSession {
    pub(crate) mtime_secs: i64,
    pub(crate) mtime_nanos: u32,
    pub(crate) size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) head_entry_id: Option<EntryId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) meta: Option<SessionMeta>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) invalid: bool,
}

impl IndexedSession {
    pub(crate) fn new(stamp: FileStamp, head_entry_id: Option<EntryId>, meta: SessionMeta) -> Self {
        Self {
            mtime_secs: stamp.mtime_secs,
            mtime_nanos: stamp.mtime_nanos,
            size: stamp.size,
            head_entry_id,
            meta: Some(meta),
            invalid: false,
        }
    }

    /// 构造损坏或 schema 不兼容会话文件的负缓存哨兵，文件指纹未变前免于重复解析。
    pub(crate) fn invalid(stamp: FileStamp) -> Self {
        Self {
            mtime_secs: stamp.mtime_secs,
            mtime_nanos: stamp.mtime_nanos,
            size: stamp.size,
            head_entry_id: None,
            meta: None,
            invalid: true,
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

/// 进程内索引缓存使用的文件版本标识：除 `(mtime, size)` 外在 Unix 上附带 `(dev, ino, ctime)`，
/// 准确识别原子 `rename`、原地覆写与截断，杜绝跨进程陈旧缓存。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    pub(crate) stamp: FileStamp,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(unix)]
    ctime_secs: i64,
    #[cfg(unix)]
    ctime_nanos: i64,
}

impl FileIdentity {
    pub(crate) fn from_metadata(meta: &Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self {
                stamp: FileStamp::from_metadata(meta),
                dev: meta.dev(),
                ino: meta.ino(),
                ctime_secs: meta.ctime(),
                ctime_nanos: meta.ctime_nsec(),
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                stamp: FileStamp::from_metadata(meta),
            }
        }
    }
}

/// 持久化到 `<root_dir>/index.json` 的目录级会话元数据索引。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SessionIndex {
    pub(crate) version: u16,
    pub(crate) entries: HashMap<String, IndexedSession>,
}

impl Default for SessionIndex {
    fn default() -> Self {
        Self {
            version: INDEX_SCHEMA_VERSION,
            entries: HashMap::new(),
        }
    }
}

#[derive(Debug)]
struct CachedTable {
    by_key: HashMap<Arc<str>, u32>,
    items: Vec<(Arc<str>, IndexedSession)>,
}

impl CachedTable {
    fn from_entries(entries: HashMap<String, IndexedSession>) -> Self {
        let mut by_key = HashMap::with_capacity(entries.len());
        let mut items = Vec::with_capacity(entries.len());
        for (k, v) in entries {
            if let Ok(idx) = u32::try_from(items.len()) {
                let key: Arc<str> = Arc::from(k);
                by_key.insert(Arc::clone(&key), idx);
                items.push((key, v));
            }
        }
        Self { by_key, items }
    }

    fn len(&self) -> usize {
        self.items.len()
    }

    fn contains_key(&self, key: &str) -> bool {
        self.by_key.contains_key(key)
    }
}

#[derive(Debug)]
struct CachedSnapshot {
    id: FileIdentity,
    table: Arc<CachedTable>,
}

#[derive(Debug)]
struct CachedDelta {
    id: FileIdentity,
    snapshot_stamp: FileStamp,
    table: Arc<CachedTable>,
    extra_keys: usize,
}

/// 分别缓存大快照（`index.json`）与有界增量（`index.delta.json`），避免每次列举全量重解析。
#[derive(Debug, Default)]
pub(crate) struct IndexCache {
    snapshot: Option<CachedSnapshot>,
    delta: Option<CachedDelta>,
}

impl IndexCache {
    pub(crate) fn matches_snapshot_metadata(&self, meta: &Metadata) -> bool {
        let id = FileIdentity::from_metadata(meta);
        self.snapshot.as_ref().is_some_and(|snap| snap.id == id)
    }

    fn clear(&mut self) {
        self.snapshot = None;
        self.delta = None;
    }
}

/// 指向已缓存 [`IndexView`] 内部槽位的紧凑句柄（8 字节），热路径下避免每文件分配 `String` 键。
#[derive(Debug, Clone, Copy)]
pub(crate) enum IndexSlot {
    Snapshot(u32),
    Delta(u32),
}

/// 不可变共享索引视图：热命中时直接按槽位下标 O(1) 读取，无需复制整个索引映射。
#[derive(Debug)]
pub(crate) struct IndexView {
    snapshot: Arc<CachedTable>,
    delta: Option<Arc<CachedTable>>,
    total_keys: usize,
}

impl IndexView {
    pub(crate) fn lookup_slot(&self, key: &str) -> Option<(IndexSlot, &IndexedSession)> {
        if let Some(delta) = self.delta.as_deref()
            && let Some(&idx) = delta.by_key.get(key)
        {
            return delta
                .items
                .get(idx as usize)
                .map(|(_, entry)| (IndexSlot::Delta(idx), entry));
        }
        let &idx = self.snapshot.by_key.get(key)?;
        self.snapshot
            .items
            .get(idx as usize)
            .map(|(_, entry)| (IndexSlot::Snapshot(idx), entry))
    }

    pub(crate) fn get_slot(&self, slot: IndexSlot) -> Option<&IndexedSession> {
        match slot {
            IndexSlot::Snapshot(idx) => self.snapshot.items.get(idx as usize).map(|(_, e)| e),
            IndexSlot::Delta(idx) => self
                .delta
                .as_deref()?
                .items
                .get(idx as usize)
                .map(|(_, e)| e),
        }
    }

    pub(crate) fn get_slot_with_key(&self, slot: IndexSlot) -> Option<(&str, &IndexedSession)> {
        match slot {
            IndexSlot::Snapshot(idx) => self
                .snapshot
                .items
                .get(idx as usize)
                .map(|(k, e)| (k.as_ref(), e)),
            IndexSlot::Delta(idx) => self
                .delta
                .as_deref()?
                .items
                .get(idx as usize)
                .map(|(k, e)| (k.as_ref(), e)),
        }
    }

    pub(crate) fn total_keys(&self) -> usize {
        self.total_keys
    }

    pub(crate) fn into_owned_map(self) -> HashMap<String, IndexedSession> {
        let mut map = HashMap::with_capacity(self.total_keys);
        for (k, v) in &self.snapshot.items {
            map.insert(k.to_string(), v.clone());
        }
        if let Some(delta) = self.delta {
            for (k, v) in &delta.items {
                map.insert(k.to_string(), v.clone());
            }
        }
        map
    }
}

/// 目录扫描加载索引的结果：要么命中共享缓存视图，要么回退为可重建的空索引。
pub(crate) enum LoadedIndex {
    Cached(IndexView),
    Uncached(SessionIndex, IndexLoadState),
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

// 在同一个文件描述符上读取快照和版本标识，避免并发 rename 时混用两个版本。
fn read_snapshot_with_identity(path: &Path) -> std::io::Result<(Vec<u8>, FileIdentity)> {
    let mut file = File::open(path)?;
    let identity = FileIdentity::from_metadata(&file.metadata()?);
    let mut bytes = Vec::with_capacity(usize::try_from(identity.stamp.size).unwrap_or(0));
    file.read_to_end(&mut bytes)?;
    Ok((bytes, identity))
}

/// 从磁盘加载 `index.json`；若缺失、损坏或版本不兼容则优雅回退为空索引。
pub(crate) fn load_index_from_disk(root_dir: &Path) -> (SessionIndex, IndexLoadState) {
    let (mut index, state, stamp) = load_snapshot(root_dir);
    if let Some(stamp) = stamp {
        delta::overlay(root_dir, stamp, &mut index);
    }
    (index, state)
}

fn refresh_cached_snapshot(root_dir: &Path, cache: &mut IndexCache) -> Option<IndexLoadState> {
    let path = root_dir.join(INDEX_FILE_NAME);
    let snap_meta = match std::fs::metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            cache.clear();
            return Some(IndexLoadState::Missing);
        }
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to stat session index; rebuilding index"
            );
            cache.clear();
            return Some(IndexLoadState::Corrupted);
        }
    };

    let disk_id = FileIdentity::from_metadata(&snap_meta);
    if cache.snapshot.as_ref().is_some_and(|s| s.id == disk_id) {
        return None;
    }

    match read_snapshot_with_identity(&path) {
        Ok((bytes, actual_id)) => match serde_json::from_slice::<SessionIndex>(&bytes) {
            Ok(index) if index.version == INDEX_SCHEMA_VERSION => {
                cache.snapshot = Some(CachedSnapshot {
                    id: actual_id,
                    table: Arc::new(CachedTable::from_entries(index.entries)),
                });
                cache.delta = None;
                None
            }
            Ok(index) => {
                tracing::warn!(
                    path = %path.display(),
                    version = index.version,
                    expected = INDEX_SCHEMA_VERSION,
                    "session index version mismatch; rebuilding index"
                );
                cache.clear();
                Some(IndexLoadState::Corrupted)
            }
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "corrupted session index; rebuilding index"
                );
                cache.clear();
                Some(IndexLoadState::Corrupted)
            }
        },
        Err(err) if err.kind() == ErrorKind::NotFound => {
            cache.clear();
            Some(IndexLoadState::Missing)
        }
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to read session index; rebuilding index"
            );
            cache.clear();
            Some(IndexLoadState::Corrupted)
        }
    }
}

fn refresh_cached_delta(
    root_dir: &Path,
    snap_table: &CachedTable,
    snap_stamp: FileStamp,
    cache: &mut IndexCache,
) -> (Option<Arc<CachedTable>>, usize) {
    if snap_stamp.size < delta::MIN_SNAPSHOT_BYTES {
        cache.delta = None;
        return (None, 0);
    }
    let delta_path = root_dir.join(delta::FILE_NAME);
    let Ok(dm) = std::fs::metadata(&delta_path) else {
        cache.delta = None;
        return (None, 0);
    };
    if dm.len() > delta::MAX_BYTES as u64 {
        cache.delta = None;
        return (None, 0);
    }
    let delta_id = FileIdentity::from_metadata(&dm);
    let cache_hit = cache
        .delta
        .as_ref()
        .is_some_and(|cd| cd.id == delta_id && cd.snapshot_stamp == snap_stamp);
    if !cache_hit {
        if let Some((delta_index, actual_delta_id)) =
            delta::read_with_identity(root_dir, snap_stamp)
        {
            let extra = delta_index
                .entries
                .keys()
                .filter(|k| !snap_table.contains_key(k))
                .count();
            cache.delta = Some(CachedDelta {
                id: actual_delta_id,
                snapshot_stamp: snap_stamp,
                table: Arc::new(CachedTable::from_entries(delta_index.entries)),
                extra_keys: extra,
            });
        } else {
            cache.delta = None;
        }
    }
    cache
        .delta
        .as_ref()
        .map_or((None, 0), |cd| (Some(Arc::clone(&cd.table)), cd.extra_keys))
}

/// 带进程内缓存校验地加载 `index.json` 与 `index.delta.json`。
/// 仅当磁盘文件身份发生变化时才读取并反序列化对应文件；增量变更无需重读主快照。
pub(crate) fn load_cached_index(root_dir: &Path, cache: &mut IndexCache) -> LoadedIndex {
    if let Some(state) = refresh_cached_snapshot(root_dir, cache) {
        return LoadedIndex::Uncached(SessionIndex::default(), state);
    }
    let Some(snap) = &cache.snapshot else {
        return LoadedIndex::Uncached(SessionIndex::default(), IndexLoadState::Missing);
    };
    let snap_table = Arc::clone(&snap.table);
    let snap_stamp = snap.id.stamp;
    let (delta_table, extra_keys) = refresh_cached_delta(root_dir, &snap_table, snap_stamp, cache);

    let total_keys = snap_table.len().saturating_add(extra_keys);
    LoadedIndex::Cached(IndexView {
        snapshot: snap_table,
        delta: delta_table,
        total_keys,
    })
}

fn load_snapshot(root_dir: &Path) -> (SessionIndex, IndexLoadState, Option<FileStamp>) {
    let path = root_dir.join(INDEX_FILE_NAME);
    match read_snapshot_with_identity(&path) {
        Ok((bytes, identity)) => match serde_json::from_slice::<SessionIndex>(&bytes) {
            Ok(index) if index.version == INDEX_SCHEMA_VERSION => {
                (index, IndexLoadState::Valid, Some(identity.stamp))
            }
            Ok(index) => {
                tracing::warn!(
                    path = %path.display(),
                    version = index.version,
                    expected = INDEX_SCHEMA_VERSION,
                    "session index version mismatch; rebuilding index"
                );
                (SessionIndex::default(), IndexLoadState::Corrupted, None)
            }
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "corrupted session index; rebuilding index"
                );
                (SessionIndex::default(), IndexLoadState::Corrupted, None)
            }
        },
        Err(err) if err.kind() == ErrorKind::NotFound => {
            (SessionIndex::default(), IndexLoadState::Missing, None)
        }
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to read session index; rebuilding index"
            );
            (SessionIndex::default(), IndexLoadState::Corrupted, None)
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
    write_atomic(root_dir, INDEX_FILE_NAME, |file| {
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        serde_json::to_writer(&mut writer, index)?;
        writer.flush()
    })?;
    // 快照已同步并替换。即使清理前退出，旧增量的快照指纹也会失配。
    if let Err(err) = std::fs::remove_file(root_dir.join(delta::FILE_NAME))
        && err.kind() != ErrorKind::NotFound
    {
        tracing::warn!(error=%err, "failed to remove obsolete session index delta");
    }
    Ok(())
}

fn write_atomic(
    root_dir: &Path,
    name: &str,
    write: impl FnOnce(&mut File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    const MAX_TMP_ATTEMPTS: usize = 32;

    let pid = std::process::id();
    let final_path = root_dir.join(name);

    let (tmp_path, mut tmp_file) = {
        let mut created = None;
        for _ in 0..MAX_TMP_ATTEMPTS {
            let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = root_dir.join(format!(".{name}.{pid}.{seq}.tmp"));
            match OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&candidate)
            {
                Ok(file) => {
                    created = Some((candidate, file));
                    break;
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        created.ok_or_else(|| {
            std::io::Error::new(
                ErrorKind::AlreadyExists,
                "exhausted unique temporary filename attempts for session index",
            )
        })?
    };

    let write_res = write(&mut tmp_file).and_then(|()| tmp_file.sync_all());
    drop(tmp_file);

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

/// 在 OS 索引锁保护下持久化 `list_sessions()` 扫描结果，同时保留并发 `append()` 写入或新建的更新记录。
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
                    // 仅当磁盘上该会话文件依然存在（说明是本次目录扫描之后并发新建的会话）时保留，
                    // 避免并发新建会话被旧扫描结果驱逐；已删除文件正常丢弃。
                    if root_dir.join(&key).exists() {
                        scanned.entries.insert(key, disk_entry);
                    }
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

/// 从 [`SessionEntry`] 提取出的轻量索引增量载荷，避免在非媒体小事件路径上整条克隆 `SessionEntry`。
#[derive(Debug)]
pub(crate) struct IndexEntryUpdate {
    id: EntryId,
    parent_id: Option<EntryId>,
    timestamp_ms: i64,
    is_end_turn: bool,
    kind: IndexEntryKind,
}

#[derive(Debug)]
enum IndexEntryKind {
    SessionCreated {
        initial: Option<Box<(SessionMeta, Option<EntryId>)>>,
    },
    BranchSwitched,
    ModelChanged {
        previous: String,
        current: String,
        provider: Option<String>,
    },
    ModelAndPolicyChanged {
        previous: String,
        current: String,
        provider: Option<String>,
        current_mode: PolicyMode,
    },
    PolicyModeChanged {
        current: PolicyMode,
    },
    ThinkingChanged {
        effort: Option<ReasoningEffort>,
    },
    SessionRenamed {
        title: String,
    },
    UserMessage {
        preview: Option<String>,
    },
    Other,
}

impl IndexEntryUpdate {
    pub(crate) fn from_entry(session_id: SessionId, entry: &SessionEntry) -> Self {
        let is_end_turn = matches!(
            entry.payload,
            EntryPayload::AssistantMessage {
                stop_reason: StopReason::EndTurn,
                ..
            }
        );
        let kind = match &entry.payload {
            EntryPayload::SessionCreated { .. } => IndexEntryKind::SessionCreated {
                initial: build_session_meta_with_head(session_id, std::slice::from_ref(entry))
                    .map(Box::new),
            },
            EntryPayload::BranchSwitched { .. } => IndexEntryKind::BranchSwitched,
            EntryPayload::ModelChanged {
                previous,
                current,
                provider,
            } => IndexEntryKind::ModelChanged {
                previous: previous.clone(),
                current: current.clone(),
                provider: provider.clone(),
            },
            EntryPayload::ModelAndPolicyChanged {
                previous,
                current,
                provider,
                current_mode,
                ..
            } => IndexEntryKind::ModelAndPolicyChanged {
                previous: previous.clone(),
                current: current.clone(),
                provider: provider.clone(),
                current_mode: *current_mode,
            },
            EntryPayload::PolicyModeChanged { current, .. } => {
                IndexEntryKind::PolicyModeChanged { current: *current }
            }
            EntryPayload::ThinkingChanged { thinking } => IndexEntryKind::ThinkingChanged {
                effort: if thinking.is_enabled() {
                    thinking.effort
                } else {
                    None
                },
            },
            EntryPayload::SessionRenamed { title } => IndexEntryKind::SessionRenamed {
                title: title.clone(),
            },
            EntryPayload::UserMessage { content } => IndexEntryKind::UserMessage {
                preview: extract_title_from_blocks(content),
            },
            _ => IndexEntryKind::Other,
        };
        Self {
            id: entry.id,
            parent_id: entry.parent_id,
            timestamp_ms: entry.timestamp_ms,
            is_end_turn,
            kind,
        }
    }

    fn initial_indexed(
        self,
        session_id: SessionId,
        new_stamp: FileStamp,
    ) -> Option<IndexedSession> {
        let (meta, head) = match self.kind {
            IndexEntryKind::SessionCreated { initial } => *initial?,
            IndexEntryKind::BranchSwitched => return None,
            other => {
                let mut meta = SessionMeta {
                    id: session_id,
                    title: None,
                    model: String::new(),
                    provider: None,
                    workspace_root: None,
                    policy_mode: None,
                    thinking_effort: None,
                    created_at_ms: self.timestamp_ms,
                    updated_at_ms: self.timestamp_ms,
                    entry_count: 1,
                };
                match other {
                    IndexEntryKind::ModelChanged {
                        previous,
                        current,
                        provider,
                    } => {
                        if provider.is_some() {
                            meta.provider = provider;
                        } else if current != previous {
                            meta.provider = None;
                        }
                        meta.model = current;
                    }
                    IndexEntryKind::ModelAndPolicyChanged {
                        previous,
                        current,
                        provider,
                        current_mode,
                    } => {
                        meta.policy_mode = Some(current_mode);
                        if provider.is_some() {
                            meta.provider = provider;
                        } else if current != previous {
                            meta.provider = None;
                        }
                        meta.model = current;
                    }
                    IndexEntryKind::PolicyModeChanged { current } => {
                        meta.policy_mode = Some(current);
                    }
                    IndexEntryKind::ThinkingChanged { effort } => {
                        meta.thinking_effort = effort;
                    }
                    IndexEntryKind::SessionRenamed { title } => {
                        meta.title = Some(title);
                    }
                    IndexEntryKind::UserMessage { preview } => {
                        meta.title = preview;
                    }
                    IndexEntryKind::Other
                    | IndexEntryKind::SessionCreated { .. }
                    | IndexEntryKind::BranchSwitched => {}
                }
                (meta, Some(self.id))
            }
        };
        Some(IndexedSession::new(new_stamp, head, meta))
    }
}

/// 仅暂存摘要，每个会话最多一条。进程退出后文件指纹不符会触发单文件回放。
#[derive(Debug, Default)]
pub(crate) struct IndexBatch {
    pending: HashMap<String, IndexedSession>,
    // 保留最近成功发布的活跃会话基线（有界容量），多会话交替写入时不回读完整 index.json。
    published: HashMap<String, IndexedSession>,
    writes: usize,
}

impl IndexBatch {
    const LIMIT: usize = 32;
    const PUBLISHED_CAP: usize = 32;

    #[cfg(test)]
    pub(crate) fn record(
        &mut self,
        root_dir: &Path,
        session_id: SessionId,
        entry: &SessionEntry,
        prev_stamp: Option<FileStamp>,
        new_stamp: FileStamp,
        repaired: bool,
    ) -> std::io::Result<()> {
        let update = IndexEntryUpdate::from_entry(session_id, entry);
        self.record_update(
            root_dir, session_id, update, prev_stamp, new_stamp, repaired,
        )
    }

    pub(crate) fn record_update(
        &mut self,
        root_dir: &Path,
        session_id: SessionId,
        update: IndexEntryUpdate,
        prev_stamp: Option<FileStamp>,
        new_stamp: FileStamp,
        repaired: bool,
    ) -> std::io::Result<()> {
        let key = session_file_key(&session_id);
        let previous = self.take_baseline(&key);
        if repaired || matches!(update.kind, IndexEntryKind::BranchSwitched) {
            // 修复可能使文件缩短，分叉则需要从活跃路径重新推导元数据。
            return invalidate(root_dir, &key);
        }
        let end_turn = update.is_end_turn;
        let updated = if prev_stamp.is_none() {
            update.initial_indexed(session_id, new_stamp)
        } else {
            // 不保留旧快照中的其他会话，避免覆盖并发进程的更新；若本地暂存基线已被其他进程推进，再尝试读取磁盘最新基线。
            let previous = previous
                .filter(|old| Some(old.stamp()) == prev_stamp)
                .or_else(|| {
                    delta::lookup(root_dir, &key).filter(|old| Some(old.stamp()) == prev_stamp)
                })
                .or_else(|| {
                    load_snapshot(root_dir)
                        .0
                        .entries
                        .remove(&key)
                        .filter(|old| Some(old.stamp()) == prev_stamp)
                });
            previous.and_then(|old| apply_incremental_update(old, update, new_stamp))
        };
        if let Some(updated) = updated {
            self.pending.insert(key, updated);
            self.writes += 1;
            // CLI 列表往往由另一实例读取，正常回复结束时就发布摘要。
            if prev_stamp.is_none() || end_turn || self.writes >= Self::LIMIT {
                self.flush(root_dir)?;
            }
        }
        // 未命中的旧基线保持旧指纹，list_sessions 会按主日志重建。
        Ok(())
    }

    fn take_baseline(&mut self, key: &str) -> Option<IndexedSession> {
        let published = self.published.remove(key);
        self.pending.remove(key).or(published)
    }

    pub(crate) fn remove(&mut self, root_dir: &Path, session_id: SessionId) -> std::io::Result<()> {
        let key = session_file_key(&session_id);
        self.take_baseline(&key);
        invalidate(root_dir, &key)
    }

    pub(crate) fn flush(&mut self, root_dir: &Path) -> std::io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut pending = std::mem::take(&mut self.pending);
        self.writes = 0;
        let mut lock = open_index_lock(root_dir)?;
        with_write_lock(&mut lock, std::convert::identity, |_| {
            // 延迟刷盘前复查文件，跳过其他进程已经追加、删除或修复的会话。
            pending.retain(|key, updated| {
                std::fs::metadata(root_dir.join(key))
                    .is_ok_and(|m| FileStamp::from_metadata(&m) == updated.stamp())
            });
            if !pending.is_empty() {
                let flushed_keys: Vec<String> = pending.keys().cloned().collect();
                let mut published = delta::publish(root_dir, pending)?;
                if self.published.len().saturating_add(flushed_keys.len()) > Self::PUBLISHED_CAP {
                    self.published.clear();
                }
                for key in flushed_keys {
                    if let Some((k, v)) = published.entries.remove_entry(&key) {
                        self.published.insert(k, v);
                    }
                }
            }
            Ok(())
        })
    }
}

fn invalidate(root_dir: &Path, key: &str) -> std::io::Result<()> {
    let mut lock = open_index_lock(root_dir)?;
    with_write_lock(&mut lock, std::convert::identity, |_| {
        let (mut index, _) = load_index_from_disk(root_dir);
        if index.entries.remove(key).is_some() {
            write_index_atomic(root_dir, &index)?;
        }
        Ok(())
    })
}

fn apply_incremental_update(
    existing: IndexedSession,
    update: IndexEntryUpdate,
    new_stamp: FileStamp,
) -> Option<IndexedSession> {
    if existing.invalid {
        return None;
    }
    if matches!(
        update.kind,
        IndexEntryKind::BranchSwitched | IndexEntryKind::SessionCreated { .. }
    ) {
        return None;
    }
    if existing.head_entry_id.is_none() || update.parent_id != existing.head_entry_id {
        return None;
    }

    let mut meta = existing.meta?;
    meta.updated_at_ms = update.timestamp_ms;
    meta.entry_count = meta.entry_count.saturating_add(1);

    match update.kind {
        IndexEntryKind::ModelChanged {
            previous,
            current,
            provider,
        } => {
            if provider.is_some() {
                meta.provider = provider;
            } else if current != previous {
                meta.provider = None;
            }
            meta.model = current;
        }
        IndexEntryKind::ModelAndPolicyChanged {
            previous,
            current,
            provider,
            current_mode,
        } => {
            meta.policy_mode = Some(current_mode);
            if provider.is_some() {
                meta.provider = provider;
            } else if current != previous {
                meta.provider = None;
            }
            meta.model = current;
        }
        IndexEntryKind::PolicyModeChanged { current } => {
            meta.policy_mode = Some(current);
        }
        IndexEntryKind::ThinkingChanged { effort } => {
            meta.thinking_effort = effort;
        }
        IndexEntryKind::SessionRenamed { title } => {
            meta.title = Some(title);
        }
        IndexEntryKind::UserMessage { preview } if meta.title.is_none() => {
            meta.title = preview;
        }
        IndexEntryKind::UserMessage { .. }
        | IndexEntryKind::Other
        | IndexEntryKind::BranchSwitched
        | IndexEntryKind::SessionCreated { .. } => {}
    }

    Some(IndexedSession::new(new_stamp, Some(update.id), meta))
}

#[cfg(test)]
fn apply_incremental_append(
    existing: IndexedSession,
    entry: &SessionEntry,
    new_stamp: FileStamp,
) -> Option<IndexedSession> {
    let sid = existing.meta.as_ref().map_or_else(SessionId::new, |m| m.id);
    apply_incremental_update(
        existing,
        IndexEntryUpdate::from_entry(sid, entry),
        new_stamp,
    )
}

#[cfg(test)]
mod tests {
    use medal_protocol::EntryPayload;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn file_stamp_treats_newer_mtime_as_ahead_even_when_size_shrinks() {
        let older_larger = FileStamp {
            mtime_secs: 100,
            mtime_nanos: 0,
            size: 4096,
        };
        let newer_smaller = FileStamp {
            mtime_secs: 101,
            mtime_nanos: 0,
            size: 256,
        };
        assert!(newer_smaller.is_strictly_ahead_of(older_larger));
        assert!(!older_larger.is_strictly_ahead_of(newer_smaller));

        let same_time_larger = FileStamp {
            mtime_secs: 100,
            mtime_nanos: 500,
            size: 512,
        };
        let same_time_smaller = FileStamp {
            mtime_secs: 100,
            mtime_nanos: 500,
            size: 256,
        };
        assert!(same_time_larger.is_strictly_ahead_of(same_time_smaller));
        assert!(!same_time_smaller.is_strictly_ahead_of(same_time_larger));
    }

    #[test]
    fn update_index_after_append_invalidates_stale_entry_on_repair_despite_size_shrink() {
        let dir = tempdir().unwrap();
        let sid = SessionId::new();
        let key = session_file_key(&sid);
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
        let (meta, head) = build_session_meta_with_head(sid, std::slice::from_ref(&root)).unwrap();
        let large_nul_stamp = FileStamp {
            mtime_secs: 200,
            mtime_nanos: 0,
            size: 8192,
        };
        let mut initial = SessionIndex::default();
        initial.entries.insert(
            key.clone(),
            IndexedSession::new(large_nul_stamp, head, meta),
        );
        write_index_atomic(dir.path(), &initial).unwrap();

        // 修复截断 NUL 尾后文件缩小且在同一时间戳内，repaired = true 仍必须使旧条目失效
        let repaired_smaller_stamp = FileStamp {
            mtime_secs: 200,
            mtime_nanos: 0,
            size: 512,
        };
        IndexBatch::default()
            .record(
                dir.path(),
                sid,
                &root,
                Some(large_nul_stamp),
                repaired_smaller_stamp,
                true,
            )
            .unwrap();

        let (after, state) = load_index_from_disk(dir.path());
        assert_eq!(state, IndexLoadState::Valid);
        assert!(
            !after.entries.contains_key(&key),
            "repaired append must invalidate stale index entry even when size shrank at equal mtime"
        );
    }

    #[test]
    fn persist_scanned_index_preserves_concurrently_created_session_on_disk() {
        let dir = tempdir().unwrap();
        let existing_sid = SessionId::new();
        let concurrent_sid = SessionId::new();
        let existing_key = session_file_key(&existing_sid);
        let concurrent_key = session_file_key(&concurrent_sid);

        // 并发新建的会话文件与索引条目已经落盘，但不在旧扫描的 seen_keys 中
        std::fs::write(dir.path().join(&concurrent_key), b"{}\n").unwrap();
        let entry = SessionEntry::new(
            None,
            2_000,
            EntryPayload::SessionCreated {
                model: "m-concurrent".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let (meta, head) =
            build_session_meta_with_head(concurrent_sid, std::slice::from_ref(&entry)).unwrap();
        let mut on_disk = SessionIndex::default();
        on_disk.entries.insert(
            concurrent_key.clone(),
            IndexedSession::new(
                FileStamp {
                    mtime_secs: 300,
                    mtime_nanos: 0,
                    size: 128,
                },
                head,
                meta,
            ),
        );
        // 同时放入一个已从磁盘删除的旧会话，验证它会被正常清理
        let deleted_sid = SessionId::new();
        let deleted_key = session_file_key(&deleted_sid);
        let (del_meta, del_head) =
            build_session_meta_with_head(deleted_sid, std::slice::from_ref(&entry)).unwrap();
        on_disk.entries.insert(
            deleted_key.clone(),
            IndexedSession::new(
                FileStamp {
                    mtime_secs: 100,
                    mtime_nanos: 0,
                    size: 64,
                },
                del_head,
                del_meta,
            ),
        );
        write_index_atomic(dir.path(), &on_disk).unwrap();

        let mut seen = HashSet::new();
        seen.insert(existing_key);
        persist_scanned_index(dir.path(), SessionIndex::default(), &seen).unwrap();

        let (merged, state) = load_index_from_disk(dir.path());
        assert_eq!(state, IndexLoadState::Valid);
        assert!(merged.entries.contains_key(&concurrent_key));
        assert!(!merged.entries.contains_key(&deleted_key));
    }

    #[test]
    fn write_index_atomic_retries_when_tmp_name_already_exists() {
        let dir = tempdir().unwrap();
        let pid = std::process::id();
        let next_seq = TMP_COUNTER.load(Ordering::Relaxed);
        let colliding = dir
            .path()
            .join(format!(".{INDEX_FILE_NAME}.{pid}.{next_seq}.tmp"));
        std::fs::write(&colliding, b"occupied").unwrap();

        write_index_atomic(dir.path(), &SessionIndex::default()).unwrap();
        let (_, state) = load_index_from_disk(dir.path());
        assert_eq!(state, IndexLoadState::Valid);
    }

    #[test]
    fn incremental_append_updates_provider_policy_mode_and_thinking_effort() {
        use medal_protocol::{PolicyMode, ReasoningEffort, ThinkingConfig};

        let sid = SessionId::new();
        let root = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "claude-sonnet-5-6".to_owned(),
                provider: Some("anthropic".to_owned()),
                system_prompt: "sys".to_owned(),
                workspace_root: Some("/repo".to_owned()),
                thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::Medium)),
                policy_mode: Some(PolicyMode::Standard),
            },
        );
        let (meta, head) = build_session_meta_with_head(sid, std::slice::from_ref(&root)).unwrap();
        let stamp0 = FileStamp {
            mtime_secs: 1,
            mtime_nanos: 0,
            size: 100,
        };
        let indexed = IndexedSession::new(stamp0, head, meta);

        let e_model = SessionEntry::new(
            Some(root.id),
            200,
            EntryPayload::ModelChanged {
                previous: "claude-sonnet-5-6".to_owned(),
                current: "gpt-6.3-astra".to_owned(),
                provider: Some("openai".to_owned()),
            },
        );
        let stamp1 = FileStamp {
            mtime_secs: 2,
            mtime_nanos: 0,
            size: 200,
        };
        let after_model = apply_incremental_append(indexed, &e_model, stamp1).unwrap();
        let meta1 = after_model.meta.as_ref().unwrap();
        assert_eq!(meta1.model, "gpt-6.3-astra");
        assert_eq!(meta1.provider.as_deref(), Some("openai"));

        let e_policy = SessionEntry::new(
            Some(e_model.id),
            300,
            EntryPayload::PolicyModeChanged {
                previous: PolicyMode::Standard,
                current: PolicyMode::AutoEdit,
            },
        );
        let stamp2 = FileStamp {
            mtime_secs: 3,
            mtime_nanos: 0,
            size: 300,
        };
        let after_policy = apply_incremental_append(after_model, &e_policy, stamp2).unwrap();
        assert_eq!(
            after_policy.meta.as_ref().unwrap().policy_mode,
            Some(PolicyMode::AutoEdit)
        );

        let e_think = SessionEntry::new(
            Some(e_policy.id),
            400,
            EntryPayload::ThinkingChanged {
                thinking: ThinkingConfig::adaptive(ReasoningEffort::XHigh),
            },
        );
        let stamp3 = FileStamp {
            mtime_secs: 4,
            mtime_nanos: 0,
            size: 400,
        };
        let after_think = apply_incremental_append(after_policy, &e_think, stamp3).unwrap();
        assert_eq!(
            after_think.meta.as_ref().unwrap().thinking_effort,
            Some(ReasoningEffort::XHigh)
        );

        let e_think_off = SessionEntry::new(
            Some(e_think.id),
            500,
            EntryPayload::ThinkingChanged {
                thinking: ThinkingConfig::disabled(),
            },
        );
        let stamp4 = FileStamp {
            mtime_secs: 5,
            mtime_nanos: 0,
            size: 500,
        };
        let after_off = apply_incremental_append(after_think, &e_think_off, stamp4).unwrap();
        assert_eq!(after_off.meta.as_ref().unwrap().thinking_effort, None);
    }

    #[test]
    fn published_baseline_survives_sidecar_loss_but_not_deletion_or_external_append() {
        let dir = tempdir().unwrap();
        let sid = SessionId::new();
        let key = session_file_key(&sid);
        let path = dir.path().join(&key);
        let save = |data: &str| {
            std::fs::write(&path, data).unwrap();
            FileStamp::from_metadata(&std::fs::metadata(&path).unwrap())
        };
        let root = SessionEntry::new(
            None,
            1,
            EntryPayload::SessionCreated {
                model: "m".into(),
                provider: None,
                system_prompt: String::new(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let rename = |parent, title: &str| {
            SessionEntry::new(
                Some(parent),
                2,
                EntryPayload::SessionRenamed {
                    title: title.into(),
                },
            )
        };
        let mut batch = IndexBatch::default();
        let stamp = save("1");
        batch
            .record(dir.path(), sid, &root, None, stamp, false)
            .unwrap();
        std::fs::remove_file(dir.path().join(INDEX_FILE_NAME)).unwrap();
        let local = rename(root.id, "local");
        let next = save("12");
        batch
            .record(dir.path(), sid, &local, Some(stamp), next, false)
            .unwrap();
        assert_eq!(batch.pending[&key].head_entry_id, Some(local.id));
        batch.flush(dir.path()).unwrap();

        // 其他进程先推进主日志并发布新基线，本实例须丢弃旧缓存。
        let other = rename(local.id, "other");
        let advanced = save("123");
        let mut external = IndexBatch::default();
        external
            .record(dir.path(), sid, &other, Some(next), advanced, false)
            .unwrap();
        external.flush(dir.path()).unwrap();
        let last = rename(other.id, "last");
        batch
            .record(dir.path(), sid, &last, Some(advanced), save("1234"), false)
            .unwrap();
        assert_eq!(batch.pending[&key].meta.as_ref().unwrap().entry_count, 4);
        batch.flush(dir.path()).unwrap();
        assert!(!batch.published.is_empty());
        batch.remove(dir.path(), sid).unwrap();
        assert!(batch.published.is_empty());
    }

    #[test]
    fn published_baseline_retains_multiple_concurrent_sessions() {
        let dir = tempdir().unwrap();
        let s1 = SessionId::new();
        let s2 = SessionId::new();
        let k1 = session_file_key(&s1);
        let k2 = session_file_key(&s2);
        let p1 = dir.path().join(&k1);
        let p2 = dir.path().join(&k2);
        let save = |path: &Path, data: &str| {
            std::fs::write(path, data).unwrap();
            FileStamp::from_metadata(&std::fs::metadata(path).unwrap())
        };
        let make_root = || {
            SessionEntry::new(
                None,
                1,
                EntryPayload::SessionCreated {
                    model: "m".into(),
                    provider: None,
                    system_prompt: String::new(),
                    workspace_root: None,
                    thinking: None,
                    policy_mode: None,
                },
            )
        };
        let r1 = make_root();
        let r2 = make_root();
        let st1 = save(&p1, "a");
        let st2 = save(&p2, "b");

        let mut batch = IndexBatch::default();
        batch.record(dir.path(), s1, &r1, None, st1, false).unwrap();
        batch.record(dir.path(), s2, &r2, None, st2, false).unwrap();
        assert!(batch.published.contains_key(&k1));
        assert!(batch.published.contains_key(&k2));

        // Remove sidecars so only in-memory published baselines can satisfy the next appends.
        let _ = std::fs::remove_file(dir.path().join(INDEX_FILE_NAME));
        let _ = std::fs::remove_file(dir.path().join(delta::FILE_NAME));

        let n1 = SessionEntry::new(
            Some(r1.id),
            2,
            EntryPayload::SessionRenamed { title: "s1".into() },
        );
        let n2 = SessionEntry::new(
            Some(r2.id),
            3,
            EntryPayload::SessionRenamed { title: "s2".into() },
        );
        batch
            .record(dir.path(), s1, &n1, Some(st1), save(&p1, "aa"), false)
            .unwrap();
        batch
            .record(dir.path(), s2, &n2, Some(st2), save(&p2, "bb"), false)
            .unwrap();
        assert_eq!(batch.pending[&k1].meta.as_ref().unwrap().entry_count, 2);
        assert_eq!(batch.pending[&k2].meta.as_ref().unwrap().entry_count, 2);
    }

    #[test]
    fn index_cache_validates_snapshot_and_delta_independently() {
        let dir = tempdir().unwrap();
        let s1 = SessionId::new();
        let s2 = SessionId::new();
        let k1 = session_file_key(&s1);
        let k2 = session_file_key(&s2);
        let root1 = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "m1".into(),
                provider: None,
                system_prompt: String::new(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let root2 = SessionEntry::new(
            None,
            200,
            EntryPayload::SessionCreated {
                model: "m2".into(),
                provider: None,
                system_prompt: String::new(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let (m1, h1) = build_session_meta_with_head(s1, std::slice::from_ref(&root1)).unwrap();
        let (m2, h2) = build_session_meta_with_head(s2, std::slice::from_ref(&root2)).unwrap();
        let st1 = FileStamp {
            mtime_secs: 10,
            mtime_nanos: 1,
            size: 100,
        };
        let st2 = FileStamp {
            mtime_secs: 20,
            mtime_nanos: 2,
            size: 200,
        };

        let mut snap = SessionIndex::default();
        snap.entries
            .insert(k1.clone(), IndexedSession::new(st1, h1, m1));
        let mut bytes = serde_json::to_vec(&snap).unwrap();
        // Pad >= 256 KiB so delta overlay path is active.
        bytes.resize(usize::try_from(delta::MIN_SNAPSHOT_BYTES).unwrap(), b' ');
        std::fs::write(dir.path().join(INDEX_FILE_NAME), &bytes).unwrap();

        let mut cache = IndexCache::default();
        let LoadedIndex::Cached(view1) = load_cached_index(dir.path(), &mut cache) else {
            panic!("expected cached index");
        };
        assert_eq!(view1.total_keys(), 1);
        let snap_ptr = Arc::as_ptr(&view1.snapshot);

        // Publish a delta for s2 without touching index.json: snapshot Arc must be reused.
        let mut delta_updates = HashMap::new();
        delta_updates.insert(k2.clone(), IndexedSession::new(st2, h2, m2));
        delta::publish(dir.path(), delta_updates).unwrap();

        let LoadedIndex::Cached(view2) = load_cached_index(dir.path(), &mut cache) else {
            panic!("expected cached index with delta");
        };
        assert_eq!(
            Arc::as_ptr(&view2.snapshot),
            snap_ptr,
            "delta update must reuse cached snapshot without re-parsing index.json"
        );
        assert_eq!(view2.total_keys(), 2);
        assert!(view2.lookup_slot(&k1).is_some());
        assert!(view2.lookup_slot(&k2).is_some());

        // Corrupting index.json invalidates cache immediately.
        std::fs::write(dir.path().join(INDEX_FILE_NAME), b"{corrupt").unwrap();
        assert!(matches!(
            load_cached_index(dir.path(), &mut cache),
            LoadedIndex::Uncached(_, IndexLoadState::Corrupted)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn file_stamp_from_unix_stat_matches_std_metadata() {
        use rustix::fs::{AtFlags, Mode, OFlags, open, statat};

        let dir = tempdir().unwrap();
        let path = dir.path().join("sample.jsonl");
        std::fs::write(&path, b"hello\n").unwrap();
        let std_stamp = FileStamp::from_metadata(&std::fs::metadata(&path).unwrap());
        let dir_fd = open(
            dir.path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        let st = statat(&dir_fd, "sample.jsonl", AtFlags::empty()).unwrap();
        assert_eq!(FileStamp::from_unix_stat(&st), std_stamp);
    }

    #[test]
    fn record_falls_back_to_disk_baseline_when_pending_entry_is_stale() {
        let dir = tempdir().unwrap();
        let sid = SessionId::new();
        let key = session_file_key(&sid);
        let root = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "m1".to_owned(),
                provider: None,
                system_prompt: "sys".to_owned(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let e1 = SessionEntry::new(
            Some(root.id),
            200,
            EntryPayload::SessionRenamed {
                title: "from-pending".to_owned(),
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            300,
            EntryPayload::SessionRenamed {
                title: "from-other-process".to_owned(),
            },
        );
        let e3 = SessionEntry::new(
            Some(e2.id),
            400,
            EntryPayload::SessionRenamed {
                title: "from-current-process".to_owned(),
            },
        );

        let stamp0 = FileStamp {
            mtime_secs: 1,
            mtime_nanos: 0,
            size: 100,
        };
        let stamp1 = FileStamp {
            mtime_secs: 2,
            mtime_nanos: 0,
            size: 200,
        };
        let stamp2 = FileStamp {
            mtime_secs: 3,
            mtime_nanos: 0,
            size: 300,
        };
        let stamp3 = FileStamp {
            mtime_secs: 4,
            mtime_nanos: 0,
            size: 400,
        };

        let mut batch = IndexBatch::default();
        batch
            .record(dir.path(), sid, &root, None, stamp0, false)
            .unwrap();
        // 先在本地 pending 中缓存 stamp1，未刷盘。
        let (meta0, head0) =
            build_session_meta_with_head(sid, std::slice::from_ref(&root)).unwrap();
        let idx1 = apply_incremental_append(IndexedSession::new(stamp0, head0, meta0), &e1, stamp1)
            .unwrap();
        batch.pending.insert(key.clone(), idx1.clone());

        // 模拟另一进程将主日志与 index.json 推进到 stamp2。
        let idx2 = apply_incremental_append(idx1, &e2, stamp2).unwrap();
        let mut disk = SessionIndex::default();
        disk.entries.insert(key.clone(), idx2);
        write_index_atomic(dir.path(), &disk).unwrap();

        // 本进程紧接着在 stamp2 之后追加 e3，应命中磁盘基线 stamp2 而非直接放弃增量更新。
        batch
            .record(dir.path(), sid, &e3, Some(stamp2), stamp3, false)
            .unwrap();
        let pending = batch
            .pending
            .get(&key)
            .expect("should keep updated pending entry");
        assert_eq!(pending.stamp(), stamp3);
        assert_eq!(pending.head_entry_id, Some(e3.id));
        assert_eq!(
            pending.meta.as_ref().and_then(|m| m.title.as_deref()),
            Some("from-current-process")
        );
        assert_eq!(pending.meta.as_ref().map(|m| m.entry_count), Some(4));
    }
}
