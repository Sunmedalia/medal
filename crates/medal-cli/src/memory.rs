//! 项目与用户级指令记忆文件自动发现（`MEDAL.md`、`AGENTS.md`、`CLAUDE.md`）。
//!
//! # 设计要点
//! - 按确定性顺序（用户 `~/.medal/` -> Git 仓库根逐级向下至当前工作区）扫描指令文件；
//! - 规范化路径去重以兼容大小写不敏感文件系统与符号链接；
//! - 严格施加单文件 32 KiB 与总计 64 KiB 上限，按 UTF-8 字符边界安全截断，
//!   并将 `<project_instructions>` 稳定拼接到系统提示词尾部，保障多轮 Prompt Cache 命中。

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use medal_core::{HeuristicTokenEstimator, TokenEstimator};

/// 单份指令文件允许加载的最大字节上限（32 KiB）。
pub const MAX_MEMORY_FILE_BYTES: usize = 32 * 1024;
/// 单次会话允许加载的所有指令文件总字节上限（64 KiB）。
pub const MAX_TOTAL_MEMORY_BYTES: usize = 64 * 1024;

const USER_CANDIDATES: &[&str] = &["MEDAL.md", "AGENTS.md"];
const PROJECT_CANDIDATES: &[&str] = &["MEDAL.md", "AGENTS.md", "AGENTS.override.md", "CLAUDE.md"];

/// 指令记忆文件的作用域来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryScope {
    /// 来自 `~/.medal/` 的全局个人指令。
    User,
    /// 来自当前 Git 仓库层级或工作区的项目指令。
    Project,
}

impl MemoryScope {
    /// 返回人类可读标签。
    pub const fn label(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

/// 已发现并经大小护栏裁剪后的记忆文件条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryFile {
    /// 磁盘路径（已优先规范化）。
    pub path: PathBuf,
    /// 作用域（用户级或项目级）。
    pub scope: MemoryScope,
    /// 读取并裁剪后的 UTF-8 文本内容。
    pub content: String,
    /// 实际纳入系统提示词的内容字节数。
    pub bytes: usize,
    /// 启发式估算的 Token 数。
    pub estimated_tokens: u64,
    /// 是否因触及文件或总预算上限而被截断。
    pub truncated: bool,
}

/// 从 `medal_home` 与 `workspace_root` 按确定性层级顺序发现并加载指令文件。
pub fn discover_memory_files(medal_home: &Path, workspace_root: &Path) -> Vec<MemoryFile> {
    let mut candidates: Vec<(MemoryScope, PathBuf)> = Vec::new();

    if medal_home.is_absolute() || medal_home.exists() {
        for name in USER_CANDIDATES {
            candidates.push((MemoryScope::User, medal_home.join(name)));
        }
    }

    let dirs = project_search_dirs(workspace_root);
    for dir in dirs {
        for name in PROJECT_CANDIDATES {
            candidates.push((MemoryScope::Project, dir.join(name)));
        }
    }

    let estimator = HeuristicTokenEstimator;
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    let mut loaded = Vec::new();
    let mut total_bytes = 0usize;

    for (scope, candidate) in candidates {
        if total_bytes >= MAX_TOTAL_MEMORY_BYTES {
            break;
        }
        if !candidate.is_file() {
            continue;
        }
        let canonical = std::fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
        if !seen.insert(canonical.clone()) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&canonical) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }

        let remaining = MAX_TOTAL_MEMORY_BYTES.saturating_sub(total_bytes);
        let cap = MAX_MEMORY_FILE_BYTES.min(remaining);
        let (bounded, truncated) = truncate_utf8_bytes(trimmed, cap);
        if bounded.is_empty() {
            continue;
        }
        let bytes = bounded.len();
        total_bytes = total_bytes.saturating_add(bytes);
        let estimated_tokens = estimator.estimate_text(&bounded);
        loaded.push(MemoryFile {
            path: canonical,
            scope,
            content: bounded,
            bytes,
            estimated_tokens,
            truncated,
        });
    }

    loaded
}

/// 将基础提示词、可选追加指令与记忆文件确定性地组合为最终系统提示词。
pub fn compose_system_prompt(base: &str, append: Option<&str>, memories: &[MemoryFile]) -> String {
    let mut out = base.trim_end().to_owned();
    if let Some(extra) = append.map(str::trim).filter(|s| !s.is_empty()) {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(extra);
    }

    if !memories.is_empty() {
        for mem in memories {
            if !out.is_empty() {
                out.push_str("\n\n");
            }
            let _ = writeln!(
                out,
                "<project_instructions scope=\"{}\" path=\"{}\">",
                mem.scope.label(),
                mem.path.display()
            );
            out.push_str(&mem.content);
            if mem.truncated {
                out.push_str("\n... [truncated due to instruction size limit]");
            }
            out.push_str("\n</project_instructions>");
        }
    }

    out
}

fn project_search_dirs(workspace_root: &Path) -> Vec<PathBuf> {
    let ws = std::fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let Some(git_root) = find_git_root(&ws) else {
        return vec![ws];
    };

    let mut chain = Vec::new();
    let mut cursor: Option<&Path> = Some(ws.as_path());
    while let Some(dir) = cursor {
        chain.push(dir.to_path_buf());
        if dir == git_root {
            break;
        }
        cursor = dir.parent();
    }
    chain.reverse();
    chain
}

fn find_git_root(start: &Path) -> Option<PathBuf> {
    let mut cursor: Option<&Path> = Some(start);
    while let Some(dir) = cursor {
        if dir.join(".git").exists() {
            return Some(dir.to_path_buf());
        }
        cursor = dir.parent();
    }
    None
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].trim_end().to_owned(), true)
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn discovers_hierarchical_memory_deduplicates_and_truncates_cleanly() {
        let root = tempdir().unwrap();
        let home = root.path().join("home_medal");
        let repo = root.path().join("repo");
        let sub = repo.join("crates").join("app");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(&sub).unwrap();

        std::fs::write(home.join("MEDAL.md"), "user global rule").unwrap();
        std::fs::write(repo.join("AGENTS.md"), "repo root agents").unwrap();
        std::fs::write(sub.join("CLAUDE.md"), "sub crate claude").unwrap();
        // 超过单文件 32 KiB 限制的多字节内容应按 UTF-8 边界安全截断。
        let oversized = "中".repeat(20_000);
        std::fs::write(sub.join("MEDAL.md"), oversized).unwrap();

        let files = discover_memory_files(&home, &sub);
        assert_eq!(files.len(), 4);
        assert_eq!(files[0].scope, MemoryScope::User);
        assert_eq!(files[0].content, "user global rule");
        assert_eq!(files[1].content, "repo root agents");
        assert!(files[2].truncated);
        assert!(files[2].bytes <= MAX_MEMORY_FILE_BYTES);
        assert_eq!(files[3].content, "sub crate claude");

        let composed = compose_system_prompt("base", Some("extra rule"), &files);
        assert!(composed.starts_with("base\n\nextra rule\n\n<project_instructions"));
        assert!(composed.contains("user global rule"));
        assert!(composed.contains("repo root agents"));
        assert!(composed.contains("... [truncated due to instruction size limit]"));
    }
}
