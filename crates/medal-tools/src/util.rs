//! 跨工具共享的路径解析、二进制嗅探、预编译 Glob 匹配、行截断与错误映射辅助模块。

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::Path;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use medal_core::{SandboxError, ToolError};

/// `edit_file` / `multi_edit` / `write_file` 读取单文件的最大字节上限（16 MiB），防止巨型文件 OOM。
pub(crate) const MAX_EDIT_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// 直接追加到工具摘要，避免先构造独立的完整 diff 再复制一遍。
pub fn with_unified_diff(mut summary: String, path: &str, old: &str, new: &str) -> String {
    let diff = similar::TextDiff::from_lines(old, new);
    // 写入 String 不会产生 I/O 错误。
    let _ = write!(
        summary,
        "{}",
        diff.unified_diff().context_radius(3).header(path, path)
    );
    summary
}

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
    let prefix_len = bytes.len().min(8 * 1024);
    bytes[..prefix_len].contains(&0)
}

/// 从已打开的 [`std::fs::File`] 上校验其为普通文件、未超过 `max_bytes` 并在上限内读取完整字节。
///
/// 通过已打开 FD 调用 `metadata()`（`fstat`）消除 open 前后 TOCTOU，并拒绝目录/FIFO/socket/设备文件。
pub(crate) fn read_regular_file_bounded(
    file: std::fs::File,
    display_path: &str,
    max_bytes: u64,
    purpose: &str,
) -> Result<(std::fs::Metadata, Vec<u8>), ToolError> {
    let meta = file.metadata().map_err(|err| ToolError::ExecutionFailed {
        message: format!("failed to inspect '{display_path}' {purpose}: {err}"),
    })?;
    if meta.is_dir() {
        return Err(ToolError::ExecutionFailed {
            message: format!("cannot operate on '{display_path}': target is a directory"),
        });
    }
    if !meta.is_file() {
        return Err(ToolError::ExecutionFailed {
            message: format!(
                "cannot operate on '{display_path}': target is not a regular file (e.g. FIFO, socket, or device)"
            ),
        });
    }
    if meta.len() > max_bytes {
        return Err(ToolError::ExecutionFailed {
            message: format!(
                "file '{display_path}' is too large ({} bytes, limit {} bytes)",
                meta.len(),
                max_bytes
            ),
        });
    }

    let capacity = usize::try_from(meta.len()).unwrap_or(0).min(1024 * 1024);
    let mut buf = Vec::with_capacity(capacity);
    let mut bounded = file.take(max_bytes.saturating_add(1));
    bounded
        .read_to_end(&mut buf)
        .map_err(|err| ToolError::ExecutionFailed {
            message: format!("failed to read '{display_path}' {purpose}: {err}"),
        })?;
    if (buf.len() as u64) > max_bytes {
        return Err(ToolError::ExecutionFailed {
            message: format!(
                "file '{display_path}' exceeded size limit ({max_bytes} bytes) while reading"
            ),
        });
    }

    Ok((meta, buf))
}

/// 将绝对路径规范化为相对 `base` 的正斜杠（`/`）表示；若位于 `base` 之外（如只读 `spill_dir`），保留绝对路径前缀。
pub(crate) fn normalize_rel_path(path: &Path, base: &Path) -> String {
    if let Ok(rel) = path.strip_prefix(base) {
        if let Some(s) = rel.to_str()
            && !s.contains('\\')
            && !s.contains("//")
            && s != "."
            && !s.starts_with("./")
            && !s.ends_with("/.")
            && !s.contains("/./")
            && !s.contains("..")
            && !s.starts_with('/')
            && !s.ends_with('/')
        {
            return s.to_owned();
        }
        let mut out = String::with_capacity(rel.as_os_str().len());
        for comp in rel.components() {
            if let std::path::Component::Normal(s) = comp {
                if !out.is_empty() {
                    out.push('/');
                }
                out.push_str(&s.to_string_lossy());
            }
        }
        out
    } else {
        let raw = path.to_string_lossy();
        if raw.contains('\\') {
            raw.replace('\\', "/")
        } else {
            raw.into_owned()
        }
    }
}

/// 判断相对路径是否命中受保护的凭据/密钥文件（用于递归目录遍历时默认跳过，避免无审批外泄）。
///
/// 覆盖 `.env`、`.env.*`（放行 `.env.example`/`.env.sample`/`.env.template`）、
/// `.ssh/*`、`.aws/*`、`.kube/config`、`.npmrc`、`.netrc`、`.pgpass`、`.git-credentials`、
/// `*.pem`、`*.key`、`id_rsa`、`id_ed25519`、`id_ecdsa`、`id_dsa`。
pub(crate) fn is_protected_credential_path(rel_path: &Path) -> bool {
    let mut prev_was_kube = false;
    let mut last_normal: Option<&std::ffi::OsStr> = None;

    for comp in rel_path.components() {
        let std::path::Component::Normal(seg) = comp else {
            continue;
        };
        let name = seg.to_string_lossy();
        if name.eq_ignore_ascii_case(".ssh") || name.eq_ignore_ascii_case(".aws") {
            return true;
        }
        if prev_was_kube && name.eq_ignore_ascii_case("config") {
            return true;
        }
        prev_was_kube = name.eq_ignore_ascii_case(".kube");
        last_normal = Some(seg);
    }

    let Some(last_os) = last_normal else {
        return false;
    };
    let file_name = last_os.to_string_lossy();
    let file_str = file_name.as_ref();

    if file_str.eq_ignore_ascii_case(".env") {
        return true;
    }
    if file_str.len() >= 5 && file_str.as_bytes()[..5].eq_ignore_ascii_case(b".env.") {
        return !(file_str.eq_ignore_ascii_case(".env.example")
            || file_str.eq_ignore_ascii_case(".env.sample")
            || file_str.eq_ignore_ascii_case(".env.template"));
    }
    if file_str.eq_ignore_ascii_case(".npmrc")
        || file_str.eq_ignore_ascii_case(".netrc")
        || file_str.eq_ignore_ascii_case(".pgpass")
        || file_str.eq_ignore_ascii_case(".git-credentials")
        || file_str.eq_ignore_ascii_case("id_rsa")
        || file_str.eq_ignore_ascii_case("id_ed25519")
        || file_str.eq_ignore_ascii_case("id_ecdsa")
        || file_str.eq_ignore_ascii_case("id_dsa")
        || file_str.eq_ignore_ascii_case(".pem")
        || file_str.eq_ignore_ascii_case(".key")
    {
        return true;
    }
    Path::new(file_str)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pem") || ext.eq_ignore_ascii_case("key"))
}

/// 构造统一的安全并行目录遍历器：默认跳过 `.git` 与受保护凭据文件，并按配置处理 `.gitignore` 与深度。
pub(crate) fn build_safe_walker(
    root: &Path,
    workspace_root: &Path,
    no_ignore: bool,
    hide_dotfiles: bool,
    max_depth: Option<usize>,
    threads: usize,
) -> ignore::WalkBuilder {
    let filter_ws_root = workspace_root.to_path_buf();
    let filter_root = root.to_path_buf();
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .max_depth(max_depth)
        .hidden(hide_dotfiles)
        .threads(threads)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.file_name() == ".git" {
                return false;
            }
            let rel = entry
                .path()
                .strip_prefix(&filter_ws_root)
                .or_else(|_| entry.path().strip_prefix(&filter_root))
                .unwrap_or_else(|_| entry.path());
            !is_protected_credential_path(rel)
        });
    if no_ignore {
        builder.git_ignore(false).ignore(false).parents(false);
    } else {
        builder
            .git_ignore(true)
            .git_global(false)
            .require_git(false);
    }
    builder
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

/// 基于 `globset` 预编译的路径/文件名 Glob 匹配器，支持 `**`、`*`、`?` 与 `{a,b}` 花括号展开。
#[derive(Debug, Clone)]
pub(crate) struct CompiledGlob {
    set: GlobSet,
    match_filename_only: bool,
}

impl CompiledGlob {
    /// 面向 `glob` 工具的相对路径匹配器（始终按搜索根目录相对路径匹配，`/` 作为严格段分隔符）。
    pub(crate) fn compile_path_pattern(pattern: &str) -> Result<Self, ToolError> {
        let normalized = pattern.trim_start_matches("./");
        let glob = GlobBuilder::new(normalized)
            .literal_separator(true)
            .build()
            .map_err(|err| ToolError::InvalidInput {
                message: format!("invalid glob pattern '{pattern}': {err}"),
            })?;
        let mut builder = GlobSetBuilder::new();
        builder.add(glob);
        let set = builder.build().map_err(|err| ToolError::InvalidInput {
            message: format!("invalid glob pattern '{pattern}': {err}"),
        })?;
        Ok(Self {
            set,
            match_filename_only: false,
        })
    }

    /// 面向 `grep` 的 `include`/`exclude` 过滤器：无 `/` 时仅匹配文件名，含 `/` 时匹配相对搜索根的路径。
    pub(crate) fn compile_filter(filter: &str, label: &str) -> Result<Self, ToolError> {
        let trimmed = filter.trim();
        if trimmed.is_empty() {
            return Err(ToolError::InvalidInput {
                message: format!("{label} glob filter must not be empty"),
            });
        }
        let match_filename_only = !trimmed.contains('/');
        let normalized = trimmed.trim_start_matches("./");
        let glob = GlobBuilder::new(normalized)
            .literal_separator(true)
            .build()
            .map_err(|err| ToolError::InvalidInput {
                message: format!("invalid {label} glob '{filter}': {err}"),
            })?;
        let mut builder = GlobSetBuilder::new();
        builder.add(glob);
        let set = builder.build().map_err(|err| ToolError::InvalidInput {
            message: format!("invalid {label} glob '{filter}': {err}"),
        })?;
        Ok(Self {
            set,
            match_filename_only,
        })
    }

    /// 判断相对路径（正斜杠 `/` 分隔）是否命中该预编译 Glob。
    pub(crate) fn is_match(&self, rel_path: &str) -> bool {
        if self.match_filename_only {
            let file_name = rel_path.rsplit('/').next().unwrap_or(rel_path);
            self.set.is_match(file_name)
        } else {
            self.set.is_match(rel_path)
        }
    }

    /// 零分配判断目标路径相对 `base` 是否命中该预编译 Glob（在 Unix 上直接匹配 `&Path` / 文件名）。
    pub(crate) fn is_match_path(&self, path: &Path, base: &Path) -> bool {
        if self.match_filename_only {
            return path
                .file_name()
                .is_some_and(|file_name| self.set.is_match(file_name));
        }
        #[cfg(unix)]
        if let Ok(rel) = path.strip_prefix(base) {
            return self.set.is_match(rel);
        }
        let normalized = normalize_rel_path(path, base);
        self.set.is_match(&normalized)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiled_glob_supports_braces_doublestar_and_filename_filters() {
        let pat = CompiledGlob::compile_path_pattern("**/*.{rs,toml}").unwrap();
        assert!(pat.is_match("crates/app/src/lib.rs"));
        assert!(pat.is_match("Cargo.toml"));
        assert!(!pat.is_match("README.md"));

        let filter = CompiledGlob::compile_filter("*.{ts,tsx}", "include").unwrap();
        assert!(filter.is_match("src/components/App.tsx"));
        assert!(!filter.is_match("src/components/App.css"));

        let dir_filter = CompiledGlob::compile_filter("src/*.rs", "include").unwrap();
        assert!(dir_filter.is_match("src/lib.rs"));
        assert!(!dir_filter.is_match("src/nested/mod.rs"));

        assert!(CompiledGlob::compile_path_pattern("[unclosed").is_err());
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

    #[test]
    fn protected_credential_path_detection_blocks_secrets_and_allows_examples() {
        for blocked in [
            ".env",
            ".env.",
            "sub/.env",
            "sub/.env.",
            ".env.local",
            ".env.production",
            ".ENV",
            ".ssh/id_rsa",
            ".ssh/config",
            "home/.ssh/known_hosts",
            ".aws/credentials",
            ".aws/config",
            ".kube/config",
            "ops/.kube/config",
            ".npmrc",
            ".netrc",
            ".pgpass",
            ".git-credentials",
            "certs/server.pem",
            "tls/private.key",
            "keys/id_rsa",
            "keys/id_ed25519",
            "keys/id_ecdsa",
            "keys/id_dsa",
        ] {
            assert!(
                is_protected_credential_path(Path::new(blocked)),
                "expected '{blocked}' to be protected"
            );
        }

        for allowed in [
            ".env.example",
            ".env.sample",
            ".env.template",
            "sub/.env.example",
            "src/main.rs",
            "keys/id_rsa.pub",
            ".kube/notes.md",
            "Cargo.toml",
        ] {
            assert!(
                !is_protected_credential_path(Path::new(allowed)),
                "expected '{allowed}' to be allowed"
            );
        }

        assert_eq!(
            normalize_rel_path(Path::new("/ws/foo/"), Path::new("/ws")),
            "foo"
        );
        assert_eq!(
            normalize_rel_path(Path::new("/ws/foo/bar/"), Path::new("/ws")),
            "foo/bar"
        );
    }
}
