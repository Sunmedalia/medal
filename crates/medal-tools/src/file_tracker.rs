//! 会话内文件读取快照追踪器（[`FileReadTracker`]），用于在编辑/覆写前检测文件是否在磁盘上被外部篡改。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;
use std::time::SystemTime;

use medal_core::ToolError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileSnapshot {
    len: u64,
    modified: Option<SystemTime>,
}

impl FileSnapshot {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

/// 线程安全的文件快照追踪器，由 [`crate::CodingToolpack`] 在读写工具之间共享。
///
/// 默认模式下仅拦截“本会话已读/已写、但随后在磁盘上发生外部变更”的陈旧文件；
/// 若通过 [`Self::strict`] 开启严格模式，则会进一步要求编辑前必须先读取过该文件。
#[derive(Debug, Default)]
pub struct FileReadTracker {
    snapshots: RwLock<HashMap<PathBuf, FileSnapshot>>,
    require_read_before_edit: bool,
}

impl FileReadTracker {
    /// 构造默认追踪器（开启陈旧变更检测，不强制首次编辑前必须调用 `read_file`）。
    pub fn new() -> Self {
        Self {
            snapshots: RwLock::new(HashMap::new()),
            require_read_before_edit: false,
        }
    }

    /// 构造严格模式追踪器（同时要求修改已存在文件前必须先在本会话中读取过）。
    pub fn strict() -> Self {
        Self {
            snapshots: RwLock::new(HashMap::new()),
            require_read_before_edit: true,
        }
    }

    /// 记录指定规范化路径的最新文件元数据快照。
    pub fn record(&self, path: &Path, meta: &std::fs::Metadata) {
        let snapshot = FileSnapshot::from_metadata(meta);
        if let Ok(mut guard) = self.snapshots.write() {
            guard.insert(path.to_path_buf(), snapshot);
        }
    }

    /// 在修改已存在文件前校验其未在磁盘上发生未感知的外部变更。
    pub fn check_editable(
        &self,
        path: &Path,
        display_path: &str,
        current_meta: &std::fs::Metadata,
    ) -> Result<(), ToolError> {
        let current = FileSnapshot::from_metadata(current_meta);
        let saved = self
            .snapshots
            .read()
            .ok()
            .and_then(|guard| guard.get(path).copied());

        match saved {
            Some(prev) if prev != current => Err(ToolError::ExecutionFailed {
                message: format!(
                    "file '{display_path}' changed on disk since it was last read; call read_file again before editing"
                ),
            }),
            None if self.require_read_before_edit => Err(ToolError::ExecutionFailed {
                message: format!(
                    "file '{display_path}' has not been read in this session; call read_file first before editing"
                ),
            }),
            _ => Ok(()),
        }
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
}
