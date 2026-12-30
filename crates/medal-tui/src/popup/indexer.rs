//! 异步后台工作区文件索引器（`@file` 补全候选源）。

use std::path::PathBuf;

use ignore::WalkBuilder;
use tokio::sync::mpsc;

const MAX_INDEXED_FILES: usize = 4_000;

/// 工作区相对路径模糊搜索索引（由后台线程异步构建，永不阻塞渲染）。
#[derive(Debug, Clone, Default)]
pub struct FileIndex {
    /// 相对工作区的有序路径清单（目录后缀 `/`）。
    pub files: Vec<String>,
    /// 后台初次扫描是否已完成。
    pub ready: bool,
}

/// 在独立后台线程扫描工作区路径并发送给主 TUI 循环。
pub fn spawn_workspace_indexer(workspace_root: PathBuf, tx: mpsc::Sender<Vec<String>>) {
    std::thread::spawn(move || {
        let walker = WalkBuilder::new(&workspace_root)
            .max_depth(Some(6))
            .hidden(false)
            .filter_entry(|e| e.file_name() != ".git" && e.file_name() != "target")
            .build();

        let mut files = Vec::new();
        for entry in walker.flatten() {
            let path = entry.path();
            if path == workspace_root {
                continue;
            }
            let Ok(rel) = path.strip_prefix(&workspace_root) else {
                continue;
            };
            let mut label = rel.display().to_string();
            if path.is_dir() {
                label.push('/');
            }
            files.push(label);
            if files.len() >= MAX_INDEXED_FILES {
                break;
            }
        }
        files.sort();
        let _ = tx.blocking_send(files);
    });
}
