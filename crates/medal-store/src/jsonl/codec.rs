use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::Path;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};

use medal_core::StoreError;
use medal_protocol::{PROTOCOL_SCHEMA_VERSION, SessionEntry, SessionId};

use crate::index::{
    FileStamp, INDEX_FILE_NAME, IndexLoadState, SessionIndex, load_index_from_disk,
    lock_read_retry, session_file_key, sync_dir_best_effort, with_write_lock,
};

// 小日志在持锁期间只复制快照；大日志在读锁内逐行解析，避免整份原文与对象同时驻留。
const SNAPSHOT_LIMIT: u64 = 1024 * 1024;
const READ_BUFFER: usize = 64 * 1024;

pub(super) struct DiscoveredSessionFile {
    pub(super) session_id: SessionId,
    pub(super) key: String,
    pub(super) stamp: FileStamp,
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

    #[cfg(test)]
    parse_count.fetch_add(1, Ordering::Relaxed);
    let mut entries = Vec::new();
    let collect = |entry| entries.push(entry);
    if meta.len() <= SNAPSHOT_LIMIT {
        let mut raw = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
        (&*guard)
            .read_to_end(&mut raw)
            .map_err(|err| StoreError::Io {
                message: format!("failed to read '{}': {err}", path.display()),
            })?;
        drop(guard);
        parse_jsonl(session_id, raw.as_slice(), recover_truncated_tail, collect)?;
    } else {
        let reader = BufReader::with_capacity(READ_BUFFER, &*guard);
        parse_jsonl(session_id, reader, recover_truncated_tail, collect)?;
    }
    Ok((entries, stamp))
}

pub(super) fn scan_session_dir(
    root_dir: &Path,
    prefix: Option<&str>,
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

    let mut discovered = Vec::new();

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
        let Ok(session_id) = stem.parse::<SessionId>() else {
            continue;
        };
        if prefix.is_some_and(|p| !session_id.matches_prefix(p)) {
            continue;
        }
        // 保留原有跟随符号链接的行为，普通文件不必拼接完整路径。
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
        discovered.push(DiscoveredSessionFile {
            session_id,
            key: if stem.len() == 36 && !stem.bytes().any(|b| b.is_ascii_uppercase()) {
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
    // 单个小日志比完整大索引便宜，仍走带锁的日志校验，不凭文件名判断可用性。
    if prefix.is_some()
        && let [file] = discovered.as_slice()
        && file.stamp.size <= 64 * 1024
        && std::fs::metadata(root_dir.join(INDEX_FILE_NAME)).is_ok_and(|m| m.len() >= 1024 * 1024)
    {
        return Ok(Some((
            discovered,
            SessionIndex::default(),
            IndexLoadState::Missing,
        )));
    }
    let (index, load_state) = load_index_from_disk(root_dir);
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

/// 按字节逐行验证并返回可恢复前缀的字节数。尾部修复不保留已解析的历史。
fn parse_jsonl(
    session_id: &SessionId,
    mut reader: impl BufRead,
    recover_truncated_tail: bool,
    mut consume: impl FnMut(SessionEntry),
) -> Result<u64, StoreError> {
    let mut offset = 0u64;
    let mut buffer = Vec::new();
    let mut line_num = 0;
    loop {
        buffer.clear();
        let len = reader
            .read_until(b'\n', &mut buffer)
            .map_err(|err| StoreError::Io {
                message: format!("failed to read session '{session_id}': {err}"),
            })?;
        if len == 0 {
            break;
        }
        line_num += 1;
        let line = buffer.as_slice();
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
                            consume(*entry);
                            offset += valid_prefix_len as u64;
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
        offset += len as u64;
    }
    Ok(offset)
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
    let file_len = file.metadata().map_err(io_error)?.len();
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
    let valid_len = parse_jsonl(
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
    std::fs::create_dir_all(root_dir).map_err(|err| StoreError::Io {
        message: format!(
            "failed to create session directory '{}': {err}",
            root_dir.display()
        ),
    })?;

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
            let was_empty = prev_meta.len() == 0;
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
