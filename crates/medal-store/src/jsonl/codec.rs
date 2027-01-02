use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use medal_core::StoreError;
use medal_protocol::{
    EntryId, EntryPayload, PROTOCOL_SCHEMA_VERSION, PolicyMode, ReasoningEffort, SessionEntry,
    SessionId, SessionMeta,
};

use crate::extract_title_from_blocks;
use crate::index::{
    FileStamp, INDEX_FILE_NAME, IndexCache, IndexLoadState, IndexSlot, IndexView, LoadedIndex,
    SessionIndex, load_cached_index, lock_read_retry, session_file_key, sync_dir_best_effort,
    with_write_lock,
};

// 小日志在持锁期间只复制快照；大日志在读锁内逐行解析，避免整份原文与对象同时驻留。
const SNAPSHOT_LIMIT: u64 = 1024 * 1024;
const READ_BUFFER: usize = 128 * 1024;

pub(super) struct DiscoveredSessionFile {
    pub(super) session_id: SessionId,
    pub(super) key: String,
    pub(super) stamp: FileStamp,
}

pub(super) enum ScanOutcome {
    /// 全目录（或全部匹配前缀文件）均命中已缓存的 `IndexView`：零文件名 `String` 分配、零 UUID 解析。
    WarmHit {
        view: IndexView,
        slots: Vec<IndexSlot>,
    },
    /// 存在未命中、删除、损坏索引或非规范文件名，回退到完整的差量解析与重建路径。
    NeedsResolve {
        discovered: Vec<DiscoveredSessionFile>,
        index: LoadedIndex,
    },
}

pub(super) struct AppendOutcome {
    pub(super) prev_stamp: Option<FileStamp>,
    pub(super) new_stamp: FileStamp,
    pub(super) repaired: bool,
}

pub(super) fn load_entries_blocking(
    path: &Path,
    session_id: &SessionId,
    recover_truncated_tail: bool,
    #[cfg(test)] parse_count: &AtomicUsize,
) -> Result<(Vec<SessionEntry>, FileStamp), StoreError> {
    stream_entries_blocking(
        path,
        session_id,
        recover_truncated_tail,
        #[cfg(test)]
        parse_count,
        |file_len| {
            let cap = usize::try_from(file_len / 2048)
                .unwrap_or(4096)
                .clamp(16, 4096);
            Vec::with_capacity(cap)
        },
        Vec::push,
    )
}

fn stream_entries_blocking<T>(
    path: &Path,
    session_id: &SessionId,
    recover_truncated_tail: bool,
    #[cfg(test)] parse_count: &AtomicUsize,
    init: impl FnOnce(u64) -> T,
    mut consume: impl FnMut(&mut T, SessionEntry),
) -> Result<(T, FileStamp), StoreError> {
    let file = match OpenOptions::new().read(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => {
            return Err(StoreError::SessionNotFound(*session_id));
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
    let mut state = init(meta.len());

    #[cfg(test)]
    parse_count.fetch_add(1, Ordering::Relaxed);
    if meta.len() <= SNAPSHOT_LIMIT {
        let mut raw = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
        (&*guard)
            .read_to_end(&mut raw)
            .map_err(|err| StoreError::Io {
                message: format!("failed to read '{}': {err}", path.display()),
            })?;
        drop(guard);
        parse_jsonl_slice(session_id, &raw, recover_truncated_tail, |entry| {
            consume(&mut state, entry);
        })?;
    } else {
        let reader = BufReader::with_capacity(READ_BUFFER, &*guard);
        parse_jsonl_bufread(session_id, reader, recover_truncated_tail, |entry| {
            consume(&mut state, entry);
        })?;
    }
    Ok((state, stamp))
}

#[derive(Clone, Copy)]
enum ThinkingUpdate {
    Unchanged,
    Cleared,
    Set(ReasoningEffort),
}

enum MetaNodeKind {
    SessionCreated {
        model: String,
        provider: Option<String>,
        workspace_root: Option<String>,
        thinking: ThinkingUpdate,
        policy_mode: Option<PolicyMode>,
    },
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
    BranchSwitched {
        target_entry_id: EntryId,
    },
    Other,
}

struct MetaNode {
    id: EntryId,
    parent_id: Option<EntryId>,
    timestamp_ms: i64,
    kind: MetaNodeKind,
}

impl MetaNode {
    fn from_entry(entry: SessionEntry) -> Self {
        let kind = match entry.payload {
            EntryPayload::SessionCreated {
                model,
                provider,
                workspace_root,
                thinking,
                policy_mode,
                ..
            } => MetaNodeKind::SessionCreated {
                model,
                provider,
                workspace_root,
                thinking: match thinking {
                    None => ThinkingUpdate::Unchanged,
                    Some(t) => match t.is_enabled().then_some(t.effort).flatten() {
                        Some(effort) => ThinkingUpdate::Set(effort),
                        None => ThinkingUpdate::Cleared,
                    },
                },
                policy_mode,
            },
            EntryPayload::ModelChanged {
                previous,
                current,
                provider,
            } => MetaNodeKind::ModelChanged {
                previous,
                current,
                provider,
            },
            EntryPayload::ModelAndPolicyChanged {
                previous,
                current,
                provider,
                current_mode,
                ..
            } => MetaNodeKind::ModelAndPolicyChanged {
                previous,
                current,
                provider,
                current_mode,
            },
            EntryPayload::PolicyModeChanged { current, .. } => {
                MetaNodeKind::PolicyModeChanged { current }
            }
            EntryPayload::ThinkingChanged { thinking } => MetaNodeKind::ThinkingChanged {
                effort: if thinking.is_enabled() {
                    thinking.effort
                } else {
                    None
                },
            },
            EntryPayload::SessionRenamed { title } => MetaNodeKind::SessionRenamed { title },
            EntryPayload::UserMessage { content } => MetaNodeKind::UserMessage {
                preview: extract_title_from_blocks(&content),
            },
            EntryPayload::BranchSwitched { target_entry_id } => {
                MetaNodeKind::BranchSwitched { target_entry_id }
            }
            _ => MetaNodeKind::Other,
        };
        Self {
            id: entry.id,
            parent_id: entry.parent_id,
            timestamp_ms: entry.timestamp_ms,
            kind,
        }
    }
}

fn meta_nodes_strictly_linear(nodes: &[MetaNode]) -> bool {
    let Some(first) = nodes.first() else {
        return true;
    };
    if first.parent_id.is_some() || matches!(first.kind, MetaNodeKind::BranchSwitched { .. }) {
        return false;
    }
    for pair in nodes.windows(2).rev() {
        let prev = &pair[0];
        let curr = &pair[1];
        if curr.parent_id != Some(prev.id)
            || curr.id <= prev.id
            || matches!(curr.kind, MetaNodeKind::BranchSwitched { .. })
        {
            return false;
        }
    }
    true
}

fn derive_meta_from_nodes<'a>(
    session_id: SessionId,
    all_count: usize,
    created_at_ms: i64,
    updated_at_ms: i64,
    active: impl IntoIterator<Item = &'a MetaNode>,
) -> SessionMeta {
    let mut model: Option<&'a str> = None;
    let mut provider: Option<&'a str> = None;
    let mut workspace_root: Option<&'a str> = None;
    let mut title: Option<&'a str> = None;
    let mut first_user_title: Option<&'a str> = None;
    let mut policy_mode: Option<PolicyMode> = None;
    let mut thinking_effort: Option<ReasoningEffort> = None;

    for node in active {
        match &node.kind {
            MetaNodeKind::SessionCreated {
                model: m,
                provider: p,
                workspace_root: ws,
                thinking: tu,
                policy_mode: pm,
            } => {
                model = Some(m.as_str());
                provider = p.as_deref();
                workspace_root = ws.as_deref();
                match tu {
                    ThinkingUpdate::Unchanged => {}
                    ThinkingUpdate::Cleared => thinking_effort = None,
                    ThinkingUpdate::Set(effort) => thinking_effort = Some(*effort),
                }
                if pm.is_some() {
                    policy_mode = *pm;
                }
            }
            MetaNodeKind::ModelChanged {
                previous,
                current,
                provider: p,
            } => {
                model = Some(current.as_str());
                if let Some(p) = p {
                    provider = Some(p.as_str());
                } else if current != previous {
                    provider = None;
                }
            }
            MetaNodeKind::ModelAndPolicyChanged {
                previous,
                current,
                provider: p,
                current_mode,
            } => {
                policy_mode = Some(*current_mode);
                model = Some(current.as_str());
                if let Some(p) = p {
                    provider = Some(p.as_str());
                } else if current != previous {
                    provider = None;
                }
            }
            MetaNodeKind::PolicyModeChanged { current } => {
                policy_mode = Some(*current);
            }
            MetaNodeKind::ThinkingChanged { effort } => {
                thinking_effort = *effort;
            }
            MetaNodeKind::SessionRenamed { title: t } => {
                title = Some(t.as_str());
            }
            MetaNodeKind::UserMessage { preview } if first_user_title.is_none() => {
                first_user_title = preview.as_deref();
            }
            MetaNodeKind::UserMessage { .. }
            | MetaNodeKind::BranchSwitched { .. }
            | MetaNodeKind::Other => {}
        }
    }

    SessionMeta {
        id: session_id,
        title: title.or(first_user_title).map(str::to_owned),
        model: model.map(str::to_owned).unwrap_or_default(),
        provider: provider.map(str::to_owned),
        workspace_root: workspace_root.map(str::to_owned),
        policy_mode,
        thinking_effort,
        created_at_ms,
        updated_at_ms,
        entry_count: all_count,
    }
}

fn build_meta_from_nodes(
    session_id: SessionId,
    nodes: &[MetaNode],
) -> Option<(SessionMeta, Option<EntryId>)> {
    let first = nodes.first()?;
    let last = nodes.last()?;
    if meta_nodes_strictly_linear(nodes) {
        let meta = derive_meta_from_nodes(
            session_id,
            nodes.len(),
            first.timestamp_ms,
            last.timestamp_ms,
            nodes.iter(),
        );
        return Some((meta, Some(last.id)));
    }

    let mut by_id: HashMap<EntryId, &MetaNode> = HashMap::with_capacity(nodes.len());
    let mut head: Option<EntryId> = None;
    for node in nodes {
        by_id.insert(node.id, node);
        match node.kind {
            MetaNodeKind::BranchSwitched { target_entry_id }
                if by_id.contains_key(&target_entry_id) =>
            {
                head = Some(target_entry_id);
            }
            _ => {
                head = Some(node.id);
            }
        }
    }

    let mut reversed = Vec::with_capacity(nodes.len().min(1024));
    if let Some(mut cursor) = head {
        while let Some(node) = by_id.remove(&cursor) {
            reversed.push(node);
            match node.parent_id {
                Some(parent) => cursor = parent,
                None => break,
            }
        }
    }
    reversed.reverse();
    let active_head = reversed.last().map(|n| n.id);
    let meta = if reversed.is_empty() {
        derive_meta_from_nodes(
            session_id,
            nodes.len(),
            first.timestamp_ms,
            last.timestamp_ms,
            nodes.iter(),
        )
    } else {
        derive_meta_from_nodes(
            session_id,
            nodes.len(),
            first.timestamp_ms,
            last.timestamp_ms,
            reversed,
        )
    };
    Some((meta, active_head))
}

pub(super) type LoadedSessionMeta = (Option<(SessionMeta, Option<EntryId>)>, FileStamp);

/// 面向索引冷重建的流式元数据加载：完整校验每行 `SessionEntry` 语义，但立刻丢弃大正文载荷，
/// 避免把整份历史 `Vec<SessionEntry>` 驻留内存。
pub(super) fn load_session_meta_blocking(
    path: &Path,
    session_id: &SessionId,
    recover_truncated_tail: bool,
    #[cfg(test)] parse_count: &AtomicUsize,
) -> Result<LoadedSessionMeta, StoreError> {
    let (nodes, stamp) = stream_entries_blocking(
        path,
        session_id,
        recover_truncated_tail,
        #[cfg(test)]
        parse_count,
        |_| Vec::new(),
        |nodes, entry| nodes.push(MetaNode::from_entry(entry)),
    )?;
    Ok((build_meta_from_nodes(*session_id, &nodes), stamp))
}

fn is_hyphenated_uuid_shape(stem: &str) -> bool {
    let b = stem.as_bytes();
    b.len() == 36 && b[8] == b'-' && b[13] == b'-' && b[18] == b'-' && b[23] == b'-'
}

#[cfg(unix)]
fn materialize_slots(view: &IndexView, slots: &[IndexSlot]) -> Vec<DiscoveredSessionFile> {
    let mut out = Vec::with_capacity(slots.len());
    for &slot in slots {
        if let Some((key, entry)) = view.get_slot_with_key(slot) {
            let sid = entry.meta.as_ref().map(|m| m.id).or_else(|| {
                key.strip_suffix(".jsonl")
                    .and_then(|s| s.parse::<SessionId>().ok())
            });
            if let Some(session_id) = sid {
                out.push(DiscoveredSessionFile {
                    session_id,
                    key: key.to_owned(),
                    stamp: entry.stamp(),
                });
            }
        }
    }
    out
}

#[cfg(unix)]
fn warm_slot_matches(
    view: &IndexView,
    name: &str,
    stem: &str,
    stamp: FileStamp,
) -> Option<IndexSlot> {
    let (slot, entry) = view.lookup_slot(name)?;
    if entry.stamp() != stamp {
        return None;
    }
    if entry.invalid {
        return stem.parse::<SessionId>().ok().map(|_| slot);
    }
    entry
        .meta
        .as_ref()
        .is_some_and(|m| m.id.matches_prefix(stem))
        .then_some(slot)
}

#[cfg(unix)]
#[allow(clippy::too_many_lines)]
pub(super) fn scan_session_dir(
    root_dir: &Path,
    prefix: Option<&str>,
    index_cache: &mut IndexCache,
) -> Result<Option<ScanOutcome>, StoreError> {
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, open, statat};
    use rustix::io::Errno;

    let dir_fd = match open(
        root_dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(err) => {
            return Err(StoreError::Io {
                message: format!(
                    "failed to scan session directory '{}': {err}",
                    root_dir.display()
                ),
            });
        }
    };

    // 全量扫描或缓存已预热时提前取出共享索引视图，目录遍历期间直接零分配命中槽位。
    let preloaded_view = if prefix.is_none()
        || std::fs::metadata(root_dir.join(INDEX_FILE_NAME))
            .is_ok_and(|m| index_cache.matches_snapshot_metadata(&m))
    {
        match load_cached_index(root_dir, index_cache) {
            LoadedIndex::Cached(view) => Some(view),
            LoadedIndex::Uncached(index, state) => {
                // 冷目录或损坏索引：直接回落到常规发现路径。
                return scan_session_dir_unix_cold(&dir_fd, root_dir, prefix, index, state);
            }
        }
    } else {
        None
    };

    let mut dir = Dir::read_from(&dir_fd).map_err(|err| StoreError::Io {
        message: format!(
            "failed to scan session directory '{}': {err}",
            root_dir.display()
        ),
    })?;

    let mut warm_slots = preloaded_view
        .as_ref()
        .map(|v| Vec::with_capacity(if prefix.is_some() { 8 } else { v.total_keys() }));
    let mut discovered = Vec::new();

    for entry_res in &mut dir {
        let dir_entry = entry_res.map_err(|err| StoreError::Io {
            message: format!("failed to read directory entry: {err}"),
        })?;
        let c_name = dir_entry.file_name();
        let Ok(name) = c_name.to_str() else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".jsonl") else {
            continue;
        };
        let hyphenated_shape = is_hyphenated_uuid_shape(stem);
        if let Some(p) = prefix
            && hyphenated_shape
            && (p.len() > stem.len()
                || !stem.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes()))
        {
            continue;
        }
        let ftype = dir_entry.file_type();
        if !matches!(
            ftype,
            FileType::RegularFile | FileType::Symlink | FileType::Unknown
        ) {
            continue;
        }

        let st = match statat(&dir_fd, c_name, AtFlags::empty()) {
            Ok(st) => st,
            Err(Errno::NOENT) => continue,
            Err(err) => {
                tracing::warn!(
                    path = %root_dir.join(name).display(),
                    error = %err,
                    "skipping unreadable session file metadata during list_sessions"
                );
                continue;
            }
        };
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            continue;
        }
        let stamp = FileStamp::from_unix_stat(&st);
        let canonical_key = hyphenated_shape && !stem.bytes().any(|b| b.is_ascii_uppercase());

        if let (Some(view), Some(slots)) = (&preloaded_view, &mut warm_slots)
            && canonical_key
            && let Some(slot) = warm_slot_matches(view, name, stem, stamp)
        {
            slots.push(slot);
            continue;
        }

        let Ok(session_id) = stem.parse::<SessionId>() else {
            continue;
        };
        if prefix.is_some_and(|p| !hyphenated_shape && !session_id.matches_prefix(p)) {
            continue;
        }
        if let (Some(view), Some(slots)) = (&preloaded_view, warm_slots.take()) {
            discovered = materialize_slots(view, &slots);
        }
        discovered.push(DiscoveredSessionFile {
            session_id,
            key: if canonical_key {
                name.to_owned()
            } else {
                session_file_key(&session_id)
            },
            stamp,
        });
    }

    match (preloaded_view, warm_slots) {
        (Some(view), Some(slots)) => {
            if prefix.is_some() && slots.is_empty() {
                return Ok(None);
            }
            if prefix.is_some() || slots.len() == view.total_keys() {
                return Ok(Some(ScanOutcome::WarmHit { view, slots }));
            }
            discovered = materialize_slots(&view, &slots);
            return Ok(Some(ScanOutcome::NeedsResolve {
                discovered,
                index: LoadedIndex::Cached(view),
            }));
        }
        (Some(view), None) => {
            if prefix.is_some() && discovered.is_empty() {
                return Ok(None);
            }
            return Ok(Some(ScanOutcome::NeedsResolve {
                discovered,
                index: LoadedIndex::Cached(view),
            }));
        }
        (None, _) => {}
    }

    if prefix.is_some() && discovered.is_empty() {
        return Ok(None);
    }
    // 冷 prefix 路径：大索引未预热在内存中时，单个小日志直接带锁解析比全量读大索引更快。
    if prefix.is_some()
        && let [file] = discovered.as_slice()
        && file.stamp.size <= 64 * 1024
        && let Ok(index_meta) = std::fs::metadata(root_dir.join(INDEX_FILE_NAME))
        && index_meta.len() >= 1024 * 1024
        && !index_cache.matches_snapshot_metadata(&index_meta)
    {
        return Ok(Some(ScanOutcome::NeedsResolve {
            discovered,
            index: LoadedIndex::Uncached(SessionIndex::default(), IndexLoadState::Missing),
        }));
    }
    let index = load_cached_index(root_dir, index_cache);
    Ok(Some(ScanOutcome::NeedsResolve { discovered, index }))
}

#[cfg(unix)]
fn scan_session_dir_unix_cold(
    dir_fd: &rustix::fd::OwnedFd,
    root_dir: &Path,
    prefix: Option<&str>,
    index: SessionIndex,
    state: IndexLoadState,
) -> Result<Option<ScanOutcome>, StoreError> {
    use rustix::fs::{AtFlags, Dir, FileType, statat};
    use rustix::io::Errno;

    let mut dir = Dir::read_from(dir_fd).map_err(|err| StoreError::Io {
        message: format!(
            "failed to scan session directory '{}': {err}",
            root_dir.display()
        ),
    })?;
    let mut discovered = Vec::new();
    for entry_res in &mut dir {
        let dir_entry = entry_res.map_err(|err| StoreError::Io {
            message: format!("failed to read directory entry: {err}"),
        })?;
        let c_name = dir_entry.file_name();
        let Ok(name) = c_name.to_str() else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".jsonl") else {
            continue;
        };
        let hyphenated_shape = is_hyphenated_uuid_shape(stem);
        if let Some(p) = prefix
            && hyphenated_shape
            && (p.len() > stem.len()
                || !stem.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes()))
        {
            continue;
        }
        let Ok(session_id) = stem.parse::<SessionId>() else {
            continue;
        };
        if prefix.is_some_and(|p| !hyphenated_shape && !session_id.matches_prefix(p)) {
            continue;
        }
        let ftype = dir_entry.file_type();
        if !matches!(
            ftype,
            FileType::RegularFile | FileType::Symlink | FileType::Unknown
        ) {
            continue;
        }
        let st = match statat(dir_fd, c_name, AtFlags::empty()) {
            Ok(st) => st,
            Err(Errno::NOENT) => continue,
            Err(err) => {
                tracing::warn!(
                    path = %root_dir.join(name).display(),
                    error = %err,
                    "skipping unreadable session file metadata during list_sessions"
                );
                continue;
            }
        };
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            continue;
        }
        let canonical_key = hyphenated_shape && !stem.bytes().any(|b| b.is_ascii_uppercase());
        discovered.push(DiscoveredSessionFile {
            session_id,
            key: if canonical_key {
                name.to_owned()
            } else {
                session_file_key(&session_id)
            },
            stamp: FileStamp::from_unix_stat(&st),
        });
    }
    if prefix.is_some() && discovered.is_empty() {
        return Ok(None);
    }
    Ok(Some(ScanOutcome::NeedsResolve {
        discovered,
        index: LoadedIndex::Uncached(index, state),
    }))
}

#[cfg(not(unix))]
#[allow(clippy::too_many_lines)]
pub(super) fn scan_session_dir(
    root_dir: &Path,
    prefix: Option<&str>,
    index_cache: &mut IndexCache,
) -> Result<Option<ScanOutcome>, StoreError> {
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

    let mut discovered = Vec::new();
    let mut has_non_canonical_key = false;

    for entry_res in entries {
        let dir_entry = entry_res.map_err(|err| StoreError::Io {
            message: format!("failed to read directory entry: {err}"),
        })?;
        let Ok(name) = dir_entry.file_name().into_string() else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".jsonl") else {
            continue;
        };
        let hyphenated_shape = is_hyphenated_uuid_shape(stem);
        if let Some(p) = prefix
            && hyphenated_shape
            && (p.len() > stem.len()
                || !stem.as_bytes()[..p.len()].eq_ignore_ascii_case(p.as_bytes()))
        {
            continue;
        }
        let Ok(session_id) = stem.parse::<SessionId>() else {
            continue;
        };
        if prefix.is_some_and(|p| !hyphenated_shape && !session_id.matches_prefix(p)) {
            continue;
        }
        let meta = match dir_entry.metadata().and_then(|meta| {
            if meta.is_symlink() {
                std::fs::metadata(dir_entry.path())
            } else {
                Ok(meta)
            }
        }) {
            Ok(meta) => meta,
            Err(err) if err.kind() == ErrorKind::NotFound => continue,
            Err(err) => {
                tracing::warn!(
                    path = %dir_entry.path().display(),
                    error = %err,
                    "skipping unreadable session file metadata during list_sessions"
                );
                continue;
            }
        };
        if !meta.is_file() {
            continue;
        }
        let canonical_key = hyphenated_shape && !stem.bytes().any(|b| b.is_ascii_uppercase());
        if !canonical_key {
            has_non_canonical_key = true;
        }
        discovered.push(DiscoveredSessionFile {
            session_id,
            key: if canonical_key {
                name
            } else {
                session_file_key(&session_id)
            },
            stamp: FileStamp::from_metadata(&meta),
        });
    }

    if prefix.is_some() && discovered.is_empty() {
        return Ok(None);
    }
    if prefix.is_some()
        && let [file] = discovered.as_slice()
        && file.stamp.size <= 64 * 1024
        && let Ok(index_meta) = std::fs::metadata(root_dir.join(INDEX_FILE_NAME))
        && index_meta.len() >= 1024 * 1024
        && !index_cache.matches_snapshot_metadata(&index_meta)
    {
        return Ok(Some(ScanOutcome::NeedsResolve {
            discovered,
            index: LoadedIndex::Uncached(SessionIndex::default(), IndexLoadState::Missing),
        }));
    }
    let index = load_cached_index(root_dir, index_cache);
    match index {
        LoadedIndex::Cached(view) => {
            if prefix.is_some() || (!has_non_canonical_key && discovered.len() == view.total_keys())
            {
                let mut slots = Vec::with_capacity(discovered.len());
                let mut all_hit = true;
                for file in &discovered {
                    let Some((slot, entry)) = view.lookup_slot(&file.key) else {
                        all_hit = false;
                        break;
                    };
                    if entry.stamp() != file.stamp
                        || (!entry.invalid
                            && entry.meta.as_ref().is_none_or(|m| m.id != file.session_id))
                    {
                        all_hit = false;
                        break;
                    }
                    slots.push(slot);
                }
                if all_hit {
                    return Ok(Some(ScanOutcome::WarmHit { view, slots }));
                }
            }
            Ok(Some(ScanOutcome::NeedsResolve {
                discovered,
                index: LoadedIndex::Cached(view),
            }))
        }
        other @ LoadedIndex::Uncached(..) => Ok(Some(ScanOutcome::NeedsResolve {
            discovered,
            index: other,
        })),
    }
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

fn parse_jsonl_line(
    session_id: &SessionId,
    line: &[u8],
    line_num: usize,
    recover_truncated_tail: bool,
    offset: &mut u64,
    consume: &mut impl FnMut(SessionEntry),
) -> Result<bool, StoreError> {
    let is_blank = line.first().is_none_or(u8::is_ascii_whitespace)
        && line.iter().all(u8::is_ascii_whitespace);
    if !is_blank {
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
                consume(entry);
            }
            Err(err) if recover_truncated_tail && !line.ends_with(b"\n") => {
                if err.is_eof() {
                    tracing::warn!(
                        %session_id,
                        line = line_num,
                        error = %err,
                        "ignoring truncated trailing JSONL record during session recovery"
                    );
                    return Ok(false);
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
                        consume(*entry);
                        *offset += valid_prefix_len as u64;
                        return Ok(false);
                    }
                    NulTailKind::Discardable => {
                        tracing::warn!(
                            %session_id,
                            line = line_num,
                            error = %err,
                            "ignoring NUL-corrupted trailing JSONL record during session recovery"
                        );
                        return Ok(false);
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
    *offset += line.len() as u64;
    Ok(true)
}

/// 32 字节展开的 SWAR 换行查找（零 `unsafe`、无额外依赖），加速数十 MiB JSONL 行切分。
#[inline]
fn find_newline(bytes: &[u8]) -> Option<usize> {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGHS: u64 = 0x8080_8080_8080_8080;
    const NL_MASK: u64 = 0x0a0a_0a0a_0a0a_0a0a;

    #[inline]
    fn word_nl_mask(chunk: [u8; 8]) -> u64 {
        let word = u64::from_le_bytes(chunk);
        let x = word ^ NL_MASK;
        x.wrapping_sub(ONES) & !x & HIGHS
    }

    let mut offset = 0usize;
    let (chunks32, rem32) = bytes.as_chunks::<32>();
    for block in chunks32 {
        let m0 = word_nl_mask([
            block[0], block[1], block[2], block[3], block[4], block[5], block[6], block[7],
        ]);
        let m1 = word_nl_mask([
            block[8], block[9], block[10], block[11], block[12], block[13], block[14], block[15],
        ]);
        let m2 = word_nl_mask([
            block[16], block[17], block[18], block[19], block[20], block[21], block[22], block[23],
        ]);
        let m3 = word_nl_mask([
            block[24], block[25], block[26], block[27], block[28], block[29], block[30], block[31],
        ]);
        if (m0 | m1 | m2 | m3) != 0 {
            if m0 != 0 {
                return Some(offset + ((m0.trailing_zeros() as usize) >> 3));
            }
            if m1 != 0 {
                return Some(offset + 8 + ((m1.trailing_zeros() as usize) >> 3));
            }
            if m2 != 0 {
                return Some(offset + 16 + ((m2.trailing_zeros() as usize) >> 3));
            }
            return Some(offset + 24 + ((m3.trailing_zeros() as usize) >> 3));
        }
        offset += 32;
    }
    let (chunks8, rem8) = rem32.as_chunks::<8>();
    for &chunk in chunks8 {
        let m = word_nl_mask(chunk);
        if m != 0 {
            return Some(offset + ((m.trailing_zeros() as usize) >> 3));
        }
        offset += 8;
    }
    rem8.iter()
        .position(|&b| b == b'\n')
        .map(|pos| offset + pos)
}

/// 零拷贝逐行解析内存中的 JSONL 快照，返回可恢复前缀的字节数。
fn parse_jsonl_slice(
    session_id: &SessionId,
    raw: &[u8],
    recover_truncated_tail: bool,
    mut consume: impl FnMut(SessionEntry),
) -> Result<u64, StoreError> {
    let mut offset = 0u64;
    let mut line_num = 0usize;
    let mut rest = raw;
    while !rest.is_empty() {
        let line = if let Some(pos) = find_newline(rest) {
            let (head, tail) = rest.split_at(pos + 1);
            rest = tail;
            head
        } else {
            let head = rest;
            rest = &[];
            head
        };
        line_num += 1;
        if !parse_jsonl_line(
            session_id,
            line,
            line_num,
            recover_truncated_tail,
            &mut offset,
            &mut consume,
        )? {
            break;
        }
    }
    Ok(offset)
}

/// 流式解析 `BufRead`：完整位于 `fill_buf()` 内的行零拷贝直接解析，仅跨缓冲边界的行拼接到 `overflow`。
fn parse_jsonl_bufread(
    session_id: &SessionId,
    mut reader: impl BufRead,
    recover_truncated_tail: bool,
    mut consume: impl FnMut(SessionEntry),
) -> Result<u64, StoreError> {
    let mut offset = 0u64;
    let mut line_num = 0usize;
    let mut overflow = Vec::new();
    loop {
        let buf = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(StoreError::Io {
                    message: format!("failed to read session '{session_id}': {err}"),
                });
            }
        };
        if buf.is_empty() {
            if !overflow.is_empty() {
                line_num += 1;
                let _ = parse_jsonl_line(
                    session_id,
                    &overflow,
                    line_num,
                    recover_truncated_tail,
                    &mut offset,
                    &mut consume,
                )?;
            }
            break;
        }
        if overflow.is_empty() {
            let mut pos = 0usize;
            let mut stopped = false;
            while let Some(rel_nl) = find_newline(&buf[pos..]) {
                let end = pos + rel_nl + 1;
                line_num += 1;
                if !parse_jsonl_line(
                    session_id,
                    &buf[pos..end],
                    line_num,
                    recover_truncated_tail,
                    &mut offset,
                    &mut consume,
                )? {
                    stopped = true;
                    break;
                }
                pos = end;
            }
            if stopped {
                reader.consume(pos);
                break;
            }
            if pos < buf.len() {
                overflow.extend_from_slice(&buf[pos..]);
            }
            let consumed = buf.len();
            reader.consume(consumed);
        } else if let Some(rel_nl) = find_newline(buf) {
            let take = rel_nl + 1;
            overflow.extend_from_slice(&buf[..take]);
            reader.consume(take);
            line_num += 1;
            let cont = parse_jsonl_line(
                session_id,
                &overflow,
                line_num,
                recover_truncated_tail,
                &mut offset,
                &mut consume,
            )?;
            overflow.clear();
            if !cont {
                break;
            }
        } else {
            overflow.extend_from_slice(buf);
            let consumed = buf.len();
            reader.consume(consumed);
        }
    }
    Ok(offset)
}

/// 在同一会话独占 OS 写锁下修复尾部。正常路径只检查最后一个字节，纯读取永不修改日志。
fn prepare_append_sync(
    file: &mut std::fs::File,
    file_len: u64,
    session_id: &SessionId,
    recover_truncated_tail: bool,
    #[cfg(test)] parse_count: &AtomicUsize,
) -> Result<bool, StoreError> {
    let io_error = |err: std::io::Error| StoreError::Io {
        message: format!("failed to prepare session '{session_id}' for append: {err}"),
    };
    if file_len == 0 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-1)).map_err(io_error)?;
    let mut last_byte = [0u8; 1];
    file.read_exact(&mut last_byte).map_err(io_error)?;
    if last_byte[0] == b'\n' {
        return Ok(false);
    }

    file.rewind().map_err(io_error)?;
    #[cfg(test)]
    parse_count.fetch_add(1, Ordering::Relaxed);
    let valid_len = parse_jsonl_bufread(
        session_id,
        BufReader::with_capacity(READ_BUFFER, &mut *file),
        recover_truncated_tail,
        drop,
    )?;
    if valid_len < file_len {
        file.set_len(valid_len).map_err(io_error)?;
    }
    if valid_len > 0 {
        file.seek(SeekFrom::End(-1)).map_err(io_error)?;
        file.read_exact(&mut last_byte).map_err(io_error)?;
    }
    if valid_len > 0 && last_byte[0] != b'\n' {
        // 最后一条 JSON 完整写入（含裁去尾部 NUL 后恢复的记录）仅缺换行符时补齐 `\n`。
        file.write_all(b"\n").map_err(io_error)?;
    }
    Ok(true)
}

pub(super) fn append_entry_blocking(
    root_dir: &Path,
    path: &Path,
    session_id: &SessionId,
    payload_bytes: &[u8],
    require_existing: bool,
    recover_truncated_tail: bool,
    #[cfg(test)] parse_count: &AtomicUsize,
) -> Result<AppendOutcome, StoreError> {
    let (file, created_new) = if require_existing {
        match OpenOptions::new().read(true).append(true).open(path) {
            Ok(file) => (file, false),
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Err(StoreError::SessionNotFound(*session_id));
            }
            Err(err) => {
                return Err(StoreError::Io {
                    message: format!("failed to open '{}': {err}", path.display()),
                });
            }
        }
    } else {
        std::fs::create_dir_all(root_dir).map_err(|err| StoreError::Io {
            message: format!(
                "failed to create session directory '{}': {err}",
                root_dir.display()
            ),
        })?;
        match OpenOptions::new()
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
            let prev_len = prev_meta.len();
            let was_empty = prev_len == 0;
            if require_existing && was_empty {
                return Err(StoreError::SessionNotFound(*session_id));
            }
            let prev_stamp = if was_empty {
                None
            } else {
                Some(FileStamp::from_metadata(&prev_meta))
            };

            let repaired = prepare_append_sync(
                locked_file,
                prev_len,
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

#[cfg(test)]
mod tests {
    use medal_protocol::{ContentBlock, ThinkingConfig};

    use super::*;

    #[test]
    fn streaming_meta_loader_matches_build_session_meta_on_branched_and_linear_logs() {
        let dir = tempfile::tempdir().unwrap();
        let sid = SessionId::new();
        let path = dir.path().join(session_file_key(&sid));

        let root = SessionEntry::new(
            None,
            100,
            EntryPayload::SessionCreated {
                model: "m1".into(),
                provider: Some("anthropic".into()),
                system_prompt: "huge system prompt\n".repeat(500),
                workspace_root: Some("/repo".into()),
                thinking: Some(ThinkingConfig::adaptive(ReasoningEffort::Medium)),
                policy_mode: Some(PolicyMode::Standard),
            },
        );
        let abandoned_title = SessionEntry::new(
            Some(root.id),
            200,
            EntryPayload::SessionRenamed {
                title: "abandoned".into(),
            },
        );
        let abandoned_model = SessionEntry::new(
            Some(abandoned_title.id),
            210,
            EntryPayload::ModelChanged {
                previous: "m1".into(),
                current: "m2".into(),
                provider: None,
            },
        );
        let switched = SessionEntry::new(
            Some(abandoned_model.id),
            300,
            EntryPayload::BranchSwitched {
                target_entry_id: root.id,
            },
        );
        let active_user = SessionEntry::new(
            Some(root.id),
            400,
            EntryPayload::UserMessage {
                content: vec![ContentBlock::text("  active\tbranch  prompt ")],
            },
        );
        let combined = SessionEntry::new(
            Some(active_user.id),
            500,
            EntryPayload::ModelAndPolicyChanged {
                previous: "m1".into(),
                current: "m3".into(),
                provider: Some("openai".into()),
                previous_mode: PolicyMode::Standard,
                current_mode: PolicyMode::AutoEdit,
            },
        );
        let thinking = SessionEntry::new(
            Some(combined.id),
            600,
            EntryPayload::ThinkingChanged {
                thinking: ThinkingConfig::adaptive(ReasoningEffort::XHigh),
            },
        );

        let linear = vec![
            root.clone(),
            active_user.clone(),
            combined.clone(),
            thinking.clone(),
        ];
        let branched = vec![
            root,
            abandoned_title,
            abandoned_model,
            switched,
            active_user,
            combined,
            thinking,
        ];

        for entries in [linear, branched] {
            let mut raw = Vec::new();
            for entry in &entries {
                serde_json::to_writer(&mut raw, entry).unwrap();
                raw.push(b'\n');
            }
            std::fs::write(&path, &raw).unwrap();
            let parse_count = AtomicUsize::new(0);
            let (loaded, _) = load_session_meta_blocking(&path, &sid, true, &parse_count).unwrap();
            let expected = crate::build_session_meta_with_head(sid, &entries);
            assert_eq!(loaded, expected);
            assert_eq!(parse_count.load(Ordering::Relaxed), 1);
        }
    }

    #[test]
    fn find_newline_matches_byte_scan_across_offsets_and_lengths() {
        for len in [0usize, 1, 7, 8, 9, 31, 32, 33, 63, 64, 65, 100] {
            let mut buf = vec![b'a'; len];
            assert_eq!(find_newline(&buf), None);
            for pos in 0..len {
                buf[pos] = b'\n';
                assert_eq!(find_newline(&buf), Some(pos), "len={len} pos={pos}");
                buf[pos] = b'a';
            }
        }
    }

    #[test]
    fn parse_jsonl_bufread_retries_eintr_across_chunk_boundaries() {
        struct FlakyBufRead {
            data: Vec<u8>,
            pos: usize,
            chunk_size: usize,
            calls: usize,
        }

        impl Read for FlakyBufRead {
            fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
                let buf = self.fill_buf()?;
                let n = buf.len().min(dst.len());
                dst[..n].copy_from_slice(&buf[..n]);
                self.consume(n);
                Ok(n)
            }
        }

        impl BufRead for FlakyBufRead {
            fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
                self.calls += 1;
                if self.calls % 2 == 1 {
                    return Err(std::io::Error::new(
                        ErrorKind::Interrupted,
                        "simulated EINTR",
                    ));
                }
                let end = (self.pos + self.chunk_size).min(self.data.len());
                Ok(&self.data[self.pos..end])
            }

            fn consume(&mut self, amt: usize) {
                self.pos = (self.pos + amt).min(self.data.len());
            }
        }

        let sid = SessionId::new();
        let e1 = SessionEntry::new(
            None,
            10,
            EntryPayload::SessionCreated {
                model: "m".into(),
                provider: None,
                system_prompt: "sys".into(),
                workspace_root: None,
                thinking: None,
                policy_mode: None,
            },
        );
        let e2 = SessionEntry::new(
            Some(e1.id),
            20,
            EntryPayload::SessionRenamed {
                title: "after eintr".into(),
            },
        );
        let mut raw = serde_json::to_vec(&e1).unwrap();
        raw.push(b'\n');
        serde_json::to_writer(&mut raw, &e2).unwrap();
        raw.push(b'\n');

        let reader = FlakyBufRead {
            data: raw.clone(),
            pos: 0,
            chunk_size: 17,
            calls: 0,
        };
        let mut parsed = Vec::new();
        let offset = parse_jsonl_bufread(&sid, reader, true, |e| parsed.push(e)).unwrap();
        assert_eq!(offset, raw.len() as u64);
        assert_eq!(parsed, vec![e1, e2]);
    }

    #[test]
    fn streaming_meta_session_created_disabled_thinking_clears_prior_effort() {
        let dir = tempfile::tempdir().unwrap();
        let sid = SessionId::new();
        let path = dir.path().join(session_file_key(&sid));

        let first = SessionEntry::new(
            None,
            100,
            EntryPayload::ThinkingChanged {
                thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            },
        );
        let second = SessionEntry::new(
            Some(first.id),
            200,
            EntryPayload::SessionCreated {
                model: "m".into(),
                provider: None,
                system_prompt: "sys".into(),
                workspace_root: None,
                thinking: Some(ThinkingConfig::disabled()),
                policy_mode: None,
            },
        );
        let entries = vec![first, second];
        let mut raw = Vec::new();
        for entry in &entries {
            serde_json::to_writer(&mut raw, entry).unwrap();
            raw.push(b'\n');
        }
        std::fs::write(&path, &raw).unwrap();

        let parse_count = AtomicUsize::new(0);
        let (loaded, _) = load_session_meta_blocking(&path, &sid, true, &parse_count).unwrap();
        let expected = crate::build_session_meta_with_head(sid, &entries);
        assert_eq!(loaded, expected);
        assert_eq!(loaded.unwrap().0.thinking_effort, None);
    }
}
