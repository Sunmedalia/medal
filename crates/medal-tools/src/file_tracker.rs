//! 会话内文件读取快照追踪器（[`FileReadTracker`]），用于在编辑/覆写前检测文件是否在磁盘上被外部篡改。

use medal_core::{ToolContext, snapshots::SnapshotStore};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use medal_core::ToolError;
use ring::digest;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ContentHash {
    /// 参与 SHA-256 哈希的前缀字节数（完整读取或写后记录时等于文件总长度）。
    bytes_hashed: usize,
    /// SHA-256 摘要字节。
    sha256: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSnapshot {
    len: u64,
    modified: Option<SystemTime>,
    content_hash: Option<ContentHash>,
}

impl FileSnapshot {
    fn from_metadata(meta: &std::fs::Metadata, content_hash: Option<ContentHash>) -> Self {
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            content_hash,
        }
    }
}

/// 计算给定字节切片的 SHA-256 摘要。
pub fn compute_sha256(bytes: &[u8]) -> [u8; 32] {
    let d = digest::digest(&digest::SHA256, bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(d.as_ref());
    out
}

/// 线程安全的文件快照追踪器，由 [`crate::CodingToolpack`] 在读写工具之间共享。
///
/// 默认模式下仅拦截“本会话已读/已写、但随后在磁盘上发生外部变更”的陈旧文件（结合长度、
/// `mtime` 与 SHA-256 内容哈希，即使同长度同 `mtime` 篡改也可检出）；
/// 若通过 [`Self::strict`] 开启严格模式，则会进一步要求编辑前必须先读取过该文件。
#[derive(Debug, Default)]
pub struct FileReadTracker {
    history: Option<Arc<dyn SnapshotStore>>,
    snapshots: RwLock<HashMap<PathBuf, FileSnapshot>>,
    require_read_before_edit: AtomicBool,
}

impl FileReadTracker {
    #[must_use]
    pub fn with_history(mut self, store: Arc<dyn SnapshotStore>) -> Self {
        self.history = Some(store);
        self
    }

    pub fn history(&self) -> Option<Arc<dyn SnapshotStore>> {
        self.history.clone()
    }

    /// Run in the same blocking task as the atomic write. A failed capture leaves the target intact.
    pub(crate) fn capture(
        &self,
        ctx: &ToolContext,
        path: &Path,
        before: Option<&[u8]>,
        after: &[u8],
    ) -> Result<(), ToolError> {
        if let Some(store) = &self.history {
            store
                .capture(ctx, path, before, after)
                .map_err(|err| ToolError::ExecutionFailed {
                    message: err.to_string(),
                })?;
        }
        Ok(())
    }

    /// 构造默认追踪器（开启陈旧变更检测，不强制首次编辑前必须调用 `read_file`）。
    pub fn new() -> Self {
        Self {
            history: None,
            snapshots: RwLock::new(HashMap::new()),
            require_read_before_edit: AtomicBool::new(false),
        }
    }

    /// 构造严格模式追踪器（同时要求修改已存在文件前必须先在本会话中读取过）。
    pub fn strict() -> Self {
        Self {
            history: None,
            snapshots: RwLock::new(HashMap::new()),
            require_read_before_edit: AtomicBool::new(true),
        }
    }

    /// 动态切换“编辑前必须先读”严格模式（支持运行时热重载而不丢失已记录的读取快照）。
    pub fn set_require_read_before_edit(&self, enabled: bool) {
        self.require_read_before_edit
            .store(enabled, Ordering::Relaxed);
    }

    /// 返回当前是否开启“编辑前必须先读”严格模式。
    pub fn require_read_before_edit(&self) -> bool {
        self.require_read_before_edit.load(Ordering::Relaxed)
    }

    /// 清空全部已记录的文件读取快照（供 `/rewind`、`/compact` 或会话切换时使旧快照失效）。
    pub fn clear(&self) {
        if let Ok(mut guard) = self.snapshots.write() {
            guard.clear();
        }
    }

    /// 返回当前已追踪的文件快照数量。
    pub fn len(&self) -> usize {
        self.snapshots.read().map_or(0, |guard| guard.len())
    }

    /// 返回当前是否未追踪任何文件快照。
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 记录指定规范化路径的最新文件元数据快照（不含内容哈希，保持向后兼容）。
    pub fn record(&self, path: &Path, meta: &std::fs::Metadata) {
        let snapshot = FileSnapshot::from_metadata(meta, None);
        if let Ok(mut guard) = self.snapshots.write() {
            guard.insert(path.to_path_buf(), snapshot);
        }
    }

    /// 记录指定规范化路径的文件元数据与完整内容 SHA-256 快照。
    pub fn record_with_content(&self, path: &Path, meta: &std::fs::Metadata, content: &[u8]) {
        let hash = ContentHash {
            bytes_hashed: content.len(),
            sha256: compute_sha256(content),
        };
        let snapshot = FileSnapshot::from_metadata(meta, Some(hash));
        if let Ok(mut guard) = self.snapshots.write() {
            guard.insert(path.to_path_buf(), snapshot);
        }
    }

    /// 记录指定规范化路径的文件元数据与流式计算得到的 SHA-256 前缀/全文摘要。
    pub fn record_with_hash(
        &self,
        path: &Path,
        meta: &std::fs::Metadata,
        sha256: [u8; 32],
        bytes_hashed: usize,
    ) {
        let hash = ContentHash {
            bytes_hashed,
            sha256,
        };
        let snapshot = FileSnapshot::from_metadata(meta, Some(hash));
        if let Ok(mut guard) = self.snapshots.write() {
            guard.insert(path.to_path_buf(), snapshot);
        }
    }

    /// 在修改已存在文件前基于元数据校验其未在磁盘上发生未感知的外部变更。
    pub fn check_editable(
        &self,
        path: &Path,
        display_path: &str,
        current_meta: &std::fs::Metadata,
    ) -> Result<(), ToolError> {
        let current = FileSnapshot::from_metadata(current_meta, None);
        let saved = self
            .snapshots
            .read()
            .ok()
            .and_then(|guard| guard.get(path).copied());

        match saved {
            Some(prev) if prev.len != current.len || prev.modified != current.modified => {
                Err(stale_error(display_path))
            }
            None if self.require_read_before_edit() => Err(unread_error(display_path)),
            _ => Ok(()),
        }
    }

    /// 在修改已存在文件前结合元数据与当前文件字节内容（SHA-256）校验其未发生外部变更。
    ///
    /// 即使外部修改保持了完全相同的文件长度与 `mtime`（例如低分辨率文件系统或手动回拨时间戳），
    /// 只要 SHA-256 摘要变化即会被拦截。
    pub fn check_editable_with_content(
        &self,
        path: &Path,
        display_path: &str,
        current_meta: &std::fs::Metadata,
        current_content: &[u8],
    ) -> Result<(), ToolError> {
        let current_len = current_meta.len();
        let current_modified = current_meta.modified().ok();
        let saved = self
            .snapshots
            .read()
            .ok()
            .and_then(|guard| guard.get(path).copied());

        match saved {
            Some(prev) => {
                if prev.len != current_len {
                    return Err(stale_error(display_path));
                }
                if let Some(prev_hash) = prev.content_hash {
                    if prev_hash.bytes_hashed > current_content.len() {
                        return Err(stale_error(display_path));
                    }
                    let current_digest = compute_sha256(&current_content[..prev_hash.bytes_hashed]);
                    if current_digest != prev_hash.sha256 {
                        return Err(stale_error(display_path));
                    }
                    // 若上次仅哈希了文件前缀，则未覆盖尾部的变更仍需依赖 mtime 兜底
                    if prev_hash.bytes_hashed < current_content.len()
                        && prev.modified != current_modified
                    {
                        return Err(stale_error(display_path));
                    }
                    Ok(())
                } else if prev.modified != current_modified {
                    Err(stale_error(display_path))
                } else {
                    Ok(())
                }
            }
            None if self.require_read_before_edit() => Err(unread_error(display_path)),
            None => Ok(()),
        }
    }
}

fn stale_error(display_path: &str) -> ToolError {
    ToolError::ExecutionFailed {
        message: format!(
            "file '{display_path}' changed on disk since it was last read; call read_file again before editing"
        ),
    }
}

fn unread_error(display_path: &str) -> ToolError {
    ToolError::ExecutionFailed {
        message: format!(
            "file '{display_path}' has not been read in this session; call read_file first before editing"
        ),
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn detects_external_modification_and_supports_strict_mode() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("demo.txt");
        std::fs::write(&file, "v1").unwrap();
        let meta1 = std::fs::metadata(&file).unwrap();

        let default_tracker = FileReadTracker::new();
        // 默认模式下未读过也可编辑
        assert!(
            default_tracker
                .check_editable(&file, "demo.txt", &meta1)
                .is_ok()
        );

        // 记录后未改动仍放行
        default_tracker.record(&file, &meta1);
        assert!(
            default_tracker
                .check_editable(&file, "demo.txt", &meta1)
                .is_ok()
        );

        // 外部改写后长度变化 -> 必须被拦截
        std::fs::write(&file, "v2-modified").unwrap();
        let meta2 = std::fs::metadata(&file).unwrap();
        assert!(
            default_tracker
                .check_editable(&file, "demo.txt", &meta2)
                .is_err()
        );

        // 严格模式下未读过直接拦截
        let strict = FileReadTracker::strict();
        assert!(strict.check_editable(&file, "demo.txt", &meta2).is_err());
        strict.record(&file, &meta2);
        assert!(strict.check_editable(&file, "demo.txt", &meta2).is_ok());
    }

    #[test]
    fn detects_same_len_same_mtime_content_change_and_supports_clear() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("hash.txt");
        std::fs::write(&file, b"aaaa").unwrap();
        let meta1 = std::fs::metadata(&file).unwrap();

        let tracker = FileReadTracker::strict();
        tracker.record_with_content(&file, &meta1, b"aaaa");
        assert_eq!(tracker.len(), 1);
        assert!(!tracker.is_empty());

        // 相同内容 -> 放行
        assert!(
            tracker
                .check_editable_with_content(&file, "hash.txt", &meta1, b"aaaa")
                .is_ok()
        );

        // 完全相同的 meta（同 len、同 mtime）但内容已变 -> SHA-256 检出并拦截
        let err = tracker
            .check_editable_with_content(&file, "hash.txt", &meta1, b"bbbb")
            .expect_err("same-len same-mtime modification must be rejected");
        assert!(err.to_string().contains("changed on disk"));

        // clear() 清空后，严格模式重新要求先读后改
        tracker.clear();
        assert!(tracker.is_empty());
        let err = tracker
            .check_editable_with_content(&file, "hash.txt", &meta1, b"aaaa")
            .expect_err("cleared strict tracker must reject unread file");
        assert!(err.to_string().contains("has not been read"));
    }

    #[test]
    fn toggling_require_read_before_edit_preserves_recorded_snapshots() {
        let dir = tempdir().unwrap();
        let read_file = dir.path().join("read.txt");
        let unread_file = dir.path().join("unread.txt");
        std::fs::write(&read_file, b"v1").unwrap();
        std::fs::write(&unread_file, b"u1").unwrap();
        let read_meta = std::fs::metadata(&read_file).unwrap();
        let unread_meta = std::fs::metadata(&unread_file).unwrap();

        let tracker = FileReadTracker::new();
        assert!(!tracker.require_read_before_edit());
        tracker.record_with_content(&read_file, &read_meta, b"v1");
        assert!(
            tracker
                .check_editable_with_content(&unread_file, "unread.txt", &unread_meta, b"u1")
                .is_ok()
        );

        // 动态开启严格模式后，未读文件被拦截，但此前已记录的快照仍然保留有效
        tracker.set_require_read_before_edit(true);
        assert!(tracker.require_read_before_edit());
        assert!(
            tracker
                .check_editable_with_content(&unread_file, "unread.txt", &unread_meta, b"u1")
                .is_err()
        );
        assert!(
            tracker
                .check_editable_with_content(&read_file, "read.txt", &read_meta, b"v1")
                .is_ok()
        );

        // 动态关闭严格模式后恢复放行未读文件
        tracker.set_require_read_before_edit(false);
        assert!(!tracker.require_read_before_edit());
        assert!(
            tracker
                .check_editable_with_content(&unread_file, "unread.txt", &unread_meta, b"u1")
                .is_ok()
        );
    }
}
