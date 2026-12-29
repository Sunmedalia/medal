//! 跨工具共享的路径解析、二进制嗅探、原子写盘、线性段感知 Glob 匹配与错误映射辅助模块。

use std::borrow::Cow;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use medal_core::{SandboxError, ToolError, glob_match};
use tokio::io::AsyncWriteExt as _;

const MAX_BRACE_EXPANSIONS: usize = 32;
const MAX_TEMP_ATTEMPTS: usize = 64;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 将 [`SandboxError`] 精准映射为工具层语义（越界 -> `SandboxViolation`，取消 -> `Cancelled`）。
pub(crate) fn map_sandbox_err(err: &SandboxError) -> ToolError {
    match err {
        SandboxError::PathOutsideWorkspace { .. } => ToolError::SandboxViolation {
            message: err.to_string(),
        },
        SandboxError::Cancelled => ToolError::Cancelled,
        SandboxError::PathResolutionFailed { .. }
        | SandboxError::ExecutionFailed { .. }
        | SandboxError::Unsupported { .. } => ToolError::ExecutionFailed {
            message: err.to_string(),
        },
    }
}

/// 嗅探前 8 KiB 是否包含 NUL 字节，用于拦截或跳过二进制文件。
pub(crate) fn is_likely_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8 * 1024).any(|&b| b == 0)
}

/// 将绝对路径规范化为相对 `base` 的正斜杠（`/`）表示；若位于 `base` 之外（如只读 `spill_dir`），保留绝对路径前缀。
pub(crate) fn normalize_rel_path(path: &Path, base: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(base) {
        rel.components()
            .filter_map(|c| match c {
                std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("/")
    } else {
        path.to_string_lossy().replace('\\', "/")
    }
}

/// 按字符数截断超长单行，防止压缩后的单行 JS/JSON 撑爆工具内联输出上限。
pub(crate) fn truncate_line_chars(line: &str, max_chars: usize) -> Cow<'_, str> {
    if line.len() <= max_chars {
        return Cow::Borrowed(line);
    }
    let total_chars = line.chars().count();
    if total_chars <= max_chars {
        return Cow::Borrowed(line);
    }
    let byte_end = line
        .char_indices()
        .nth(max_chars)
        .map_or(line.len(), |(idx, _)| idx);
    Cow::Owned(format!(
        "{}... [line truncated: {total_chars} chars]",
        &line[..byte_end]
    ))
}

/// 异步任务中途取消/失败时自动清理临时文件，防止工作区残留 `.medal-tmp-*`。
struct TempFileGuard(Option<PathBuf>);

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// 同目录临时文件原子写入：同文件系统 `rename` 避免半截文件损坏，并在 Unix 上保留原文件权限。
pub(crate) async fn atomic_write_file(
    path: &Path,
    content: &[u8],
    display_path: &str,
) -> Result<(), ToolError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let existing_perms = tokio::fs::metadata(path)
        .await
        .ok()
        .map(|m| m.permissions());

    let pid = std::process::id();
    let mut temp_path: Option<PathBuf> = None;
    let mut file = None;

    for _ in 0..MAX_TEMP_ATTEMPTS {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".medal-tmp-{pid}-{seq}"));
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
            .await
        {
            Ok(opened) => {
                temp_path = Some(candidate);
                file = Some(opened);
                break;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {}
            Err(err) => {
                return Err(ToolError::ExecutionFailed {
                    message: format!("failed to create temp file for '{display_path}': {err}"),
                });
            }
        }
    }

    let (Some(tmp_path), Some(mut tmp_file)) = (temp_path, file) else {
        return Err(ToolError::ExecutionFailed {
            message: format!("failed to allocate unique temp file for '{display_path}'"),
        });
    };
    let mut guard = TempFileGuard::new(tmp_path.clone());

    let write_res: Result<(), std::io::Error> = async {
        tmp_file.write_all(content).await?;
        tmp_file.sync_data().await?;
        Ok(())
    }
    .await;
    drop(tmp_file);

    if let Err(err) = write_res {
        return Err(ToolError::ExecutionFailed {
            message: format!("failed to write '{display_path}': {err}"),
        });
    }

    if let Some(perms) = existing_perms {
        let _ = tokio::fs::set_permissions(&tmp_path, perms).await;
    }

    if let Err(err) = tokio::fs::rename(&tmp_path, path).await {
        return Err(ToolError::ExecutionFailed {
            message: format!("failed to commit '{display_path}': {err}"),
        });
    }
    guard.disarm();

    Ok(())
}

/// 展开 Glob 中的单层花括号列表（如 `"**/*.{ts,tsx}"` -> `["**/*.ts", "**/*.tsx"]`），受上限保护防爆炸。
pub(crate) fn expand_braces(pattern: &str) -> Vec<String> {
    let mut current = vec![pattern.to_owned()];
    loop {
        let mut expanded_any = false;
        let mut next = Vec::with_capacity(current.len());

        for pat in current {
            if let Some((open, close)) = find_innermost_brace_group(&pat) {
                let prefix = &pat[..open];
                let inner = &pat[open + 1..close];
                let suffix = &pat[close + 1..];
                let parts: Vec<&str> = inner.split(',').collect();
                if parts.len() > 1 && next.len() + parts.len() <= MAX_BRACE_EXPANSIONS {
                    for part in parts {
                        next.push(format!("{prefix}{part}{suffix}"));
                    }
                    expanded_any = true;
                    continue;
                }
            }
            next.push(pat);
        }

        current = next;
        if !expanded_any {
            break;
        }
    }
    current
}

fn find_innermost_brace_group(pattern: &str) -> Option<(usize, usize)> {
    let mut opens = Vec::new();
    for (idx, ch) in pattern.char_indices() {
        match ch {
            '{' => opens.push(idx),
            '}' => {
                if let Some(start) = opens.pop()
                    && pattern[start + 1..idx].contains(',')
                {
                    return Some((start, idx));
                }
            }
            _ => {}
        }
    }
    None
}

/// 段感知路径 Glob 匹配器：支持 `**`（匹配任意层目录，含 0 层）、`*`、`?` 与 `{a,b}` 花括号展开。
///
/// 采用 $O(P \times T)$ 迭代动态规划，杜绝重复 `**` 引起的指数级回溯。
pub(crate) fn path_glob_match(pattern: &str, rel_path: &str) -> bool {
    let target_parts: Vec<&str> = rel_path
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();

    expand_braces(pattern).iter().any(|expanded| {
        let pattern_parts: Vec<&str> = expanded
            .split('/')
            .filter(|s| !s.is_empty() && *s != ".")
            .collect();
        match_segments_dp(&pattern_parts, &target_parts)
    })
}

fn match_segments_dp(pat: &[&str], path: &[&str]) -> bool {
    let t_len = path.len();
    let mut dp = vec![false; t_len + 1];
    dp[0] = true;

    for &seg in pat {
        let mut next = vec![false; t_len + 1];
        if seg == "**" {
            // `**` 可匹配 0 个段（继承 dp[j]）或向右吞并任意数量路径段（继承 next[j-1]）
            let mut seen_true = false;
            for j in 0..=t_len {
                if dp[j] {
                    seen_true = true;
                }
                next[j] = seen_true;
            }
        } else {
            for j in 1..=t_len {
                if dp[j - 1] && glob_match(seg, path[j - 1]) {
                    next[j] = true;
                }
            }
        }
        dp = next;
    }

    dp[t_len]
}

/// 匹配 `grep` 的 `include`/`exclude` 过滤条件：支持 `{a,b}` 展开；无 `/` 时匹配文件名，有 `/` 时走段感知路径匹配。
pub(crate) fn match_include_filter(filter: &str, rel_path: &str) -> bool {
    let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
    expand_braces(filter).iter().any(|expanded| {
        if expanded.contains('/') {
            path_glob_match(expanded, rel_path)
        } else {
            glob_match(expanded, file_name)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_supports_braces_and_avoids_exponential_backtracking() {
        assert!(path_glob_match("**/*.{rs,toml}", "crates/app/src/lib.rs"));
        assert!(path_glob_match("**/*.{rs,toml}", "Cargo.toml"));
        assert!(!path_glob_match("**/*.{rs,toml}", "README.md"));
        assert!(match_include_filter("*.{ts,tsx}", "src/components/App.tsx"));
        assert!(!match_include_filter(
            "*.{ts,tsx}",
            "src/components/App.css"
        ));
        // 前置不含逗号的字面量花括号不应阻断后续多选项花括号展开
        assert!(path_glob_match(
            "dir/{literal}/*.{rs,toml}",
            "dir/{literal}/a.toml"
        ));
        assert!(!path_glob_match(
            "dir/{literal}/*.{rs,toml}",
            "dir/{literal}/a.md"
        ));

        // 病理性重复 `**` 模式应在微秒内线性返回，不发生指数回溯
        let evil_pattern = "**/**/**/**/**/**/**/**/**/**/**/**/target.rs";
        let deep_path = "a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/other.rs";
        assert!(!path_glob_match(evil_pattern, deep_path));
    }

    #[test]
    fn truncates_long_multibyte_lines_safely() {
        let short = "hello";
        assert_eq!(truncate_line_chars(short, 10), "hello");

        let long = "中".repeat(50);
        let out = truncate_line_chars(&long, 10);
        assert!(out.starts_with(&"中".repeat(10)));
        assert!(out.contains("50 chars"));
    }
}
