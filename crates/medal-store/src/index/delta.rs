//! 大索引只重写近期更新的摘要。同一会话占一个键，增量满后合并到完整快照。
//! 两种文件都可丢弃，最终命中仍需逐个校验主日志指纹。

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{
    FileIdentity, FileStamp, INDEX_FILE_NAME, INDEX_SCHEMA_VERSION, IndexedSession, SessionIndex,
    load_snapshot, write_atomic, write_index_atomic,
};

pub(super) const FILE_NAME: &str = "index.delta.json";
pub(super) const MAX_BYTES: usize = 64 * 1024;
pub(super) const MIN_SNAPSHOT_BYTES: u64 = 4 * MAX_BYTES as u64;

#[derive(Serialize, Deserialize)]
struct Delta {
    snapshot: FileStamp,
    index: SessionIndex,
}

pub(super) fn read_with_identity(
    root: &Path,
    snapshot: FileStamp,
) -> Option<(SessionIndex, FileIdentity)> {
    if snapshot.size < MIN_SNAPSHOT_BYTES {
        return None;
    }
    let file = File::open(root.join(FILE_NAME)).ok()?;
    let identity = FileIdentity::from_metadata(&file.metadata().ok()?);
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_BYTES {
        return None;
    }
    let delta: Delta = serde_json::from_slice(&bytes).ok()?;
    (delta.snapshot == snapshot && delta.index.version == INDEX_SCHEMA_VERSION)
        .then_some((delta.index, identity))
}

fn read(root: &Path, snapshot: FileStamp) -> Option<SessionIndex> {
    read_with_identity(root, snapshot).map(|(index, _)| index)
}

pub(super) fn overlay(root: &Path, snapshot: FileStamp, index: &mut SessionIndex) {
    if let Some(delta) = read(root, snapshot) {
        index.entries.extend(delta.entries);
    }
}

fn large_snapshot(root: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(root.join(INDEX_FILE_NAME)).ok()?;
    (meta.is_file() && meta.len() >= MIN_SNAPSHOT_BYTES).then(|| FileStamp::from_metadata(&meta))
}

/// 另一个实例继续同一会话时，优先查找体积受限的增量文件。
pub(super) fn lookup(root: &Path, key: &str) -> Option<IndexedSession> {
    read(root, large_snapshot(root)?)?.entries.remove(key)
}

/// 在独占索引锁内调用。返回刚发布的记录集，以便调用方移出热基线。
pub(super) fn publish(
    root: &Path,
    mut updates: HashMap<String, IndexedSession>,
) -> io::Result<SessionIndex> {
    if let Some(snapshot) = large_snapshot(root) {
        let mut index = read(root, snapshot).unwrap_or_default();
        if !merge(&mut index, updates) {
            return Ok(index);
        }
        let delta = Delta { snapshot, index };
        // 序列化到定长切片，超大标题也不会令增量文件或序列化缓冲无限增长。
        let mut buf = vec![0; MAX_BYTES];
        let mut rest = buf.as_mut_slice();
        match serde_json::to_writer(&mut rest, &delta) {
            Ok(()) => {
                let len = MAX_BYTES - rest.len();
                write_atomic(root, FILE_NAME, |file| file.write_all(&buf[..len]))?;
                return Ok(delta.index);
            }
            Err(err) if err.io_error_kind() == Some(io::ErrorKind::WriteZero) => {
                updates = delta.index.entries;
            }
            Err(err) => return Err(err.into()),
        }
    }

    let (mut index, _, _) = load_snapshot(root);
    if merge(&mut index, updates) {
        write_index_atomic(root, &index)?;
    }
    Ok(index)
}

fn merge(index: &mut SessionIndex, updates: HashMap<String, IndexedSession>) -> bool {
    let mut changed = false;
    for (key, updated) in updates {
        if index.entries.get(&key) != Some(&updated) {
            index.entries.insert(key, updated);
            changed = true;
        }
    }
    changed
}
