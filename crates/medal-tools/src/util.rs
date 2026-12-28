//! 跨工具共享的路径解析、二进制嗅探、段感知 Glob 匹配与错误映射辅助模块。

use std::path::Path;

use medal_core::{SandboxError, ToolError, glob_match};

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

/// 将绝对路径规范化为相对 `base` 的正斜杠（`/`）表示，确保跨平台与字典序输出稳定。
pub(crate) fn normalize_rel_path(path: &Path, base: &Path) -> String {
    let rel = path.strip_prefix(base).unwrap_or(path);
    rel.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// 段感知路径 Glob 匹配器：支持 `**`（匹配任意层目录，含 0 层）、`*` 与 `?`。
pub(crate) fn path_glob_match(pattern: &str, rel_path: &str) -> bool {
    let pattern_parts: Vec<&str> = pattern
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    let target_parts: Vec<&str> = rel_path
        .split('/')
        .filter(|s| !s.is_empty() && *s != ".")
        .collect();
    match_segments(&pattern_parts, &target_parts)
}

fn match_segments(pat: &[&str], path: &[&str]) -> bool {
    match (pat.first(), path.first()) {
        (None, None) => true,
        (Some(&"**"), _) => {
            // `**` 可以匹配 0 个段（跳过 `**`）或消耗当前路径段
            match_segments(&pat[1..], path) || (!path.is_empty() && match_segments(pat, &path[1..]))
        }
        (Some(&p), Some(&t)) => glob_match(p, t) && match_segments(&pat[1..], &path[1..]),
        (Some(_), None) | (None, Some(_)) => false,
    }
}

/// 匹配 `grep` 的 `include` 过滤条件：无 `/` 时直接匹配文件名（如 `"*.rs"`），有 `/` 时走段感知路径匹配。
pub(crate) fn match_include_filter(filter: &str, rel_path: &str) -> bool {
    if filter.contains('/') {
        path_glob_match(filter, rel_path)
    } else {
        let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
        glob_match(filter, file_name)
    }
}
