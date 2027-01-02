//! Safe, workspace-scoped filesystem operations and bounded file preview loading for the
//! sidebar file manager.
//!
//! All filesystem I/O functions in this module are designed to run on a background thread pool
//! (`TokioRuntime::spawn_blocking` or GPUI's background executor) and enforce strict workspace
//! containment so path traversal or symlinks cannot read, mutate, or delete outside the active
//! workspace root.

use std::cmp::Ordering;
use std::fs::{self, OpenOptions};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use medal_tools::multimodal::detect_image_mime;

/// Maximum number of entries returned for a single directory listing to bound UI memory.
pub const MAX_DIR_ENTRIES: usize = 2_000;
/// Maximum byte slice read when previewing UTF-8 text or source files (`512 KiB`).
pub const MAX_PREVIEW_TEXT_BYTES: usize = 512 * 1024;
/// Maximum number of lines retained for syntax-highlighted text previews.
pub const MAX_PREVIEW_LINES: usize = 2_000;
/// Maximum image size loaded into memory for inline file preview (`10 MiB`).
pub const MAX_PREVIEW_IMAGE_BYTES: usize = 10 * 1024 * 1024;
/// Prefix byte window sniffed for binary NUL bytes and image magic headers.
const SNIFF_PREFIX_BYTES: usize = 1024;

/// A single immediate child entry in a workspace directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileTreeEntry {
    /// Entry basename (e.g. `"sidebar.rs"` or `"crates"`).
    pub name: String,
    /// Workspace-relative POSIX-style display path (e.g. `"src/ui/sidebar.rs"`).
    pub relative_path: String,
    /// Absolute path on disk.
    pub path: PathBuf,
    /// Whether this entry is a directory (`false` for symlinks to avoid traversal loops).
    pub is_dir: bool,
    /// Whether this entry is a symbolic link.
    pub is_symlink: bool,
    /// Whether this entry is hidden (dot-prefixed basename).
    pub is_hidden: bool,
    /// File byte size when known (`None` for directories).
    pub size_bytes: Option<u64>,
}

/// Decoded payload for a file opened in the right workbench File Preview tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilePreviewContent {
    /// UTF-8 text or source code content ready for syntax highlighting.
    Text {
        /// Bounded UTF-8 preview text.
        content: String,
        /// Language token inferred from file extension or filename (e.g. `"rs"`, `"toml"`).
        language: Option<String>,
        /// Number of lines in `content`.
        line_count: usize,
        /// Whether reading stopped at [`MAX_PREVIEW_TEXT_BYTES`].
        truncated_bytes: bool,
        /// Whether line retention stopped at [`MAX_PREVIEW_LINES`].
        truncated_lines: bool,
    },
    /// Supported raster image (`PNG`, `JPEG`, `GIF`, `WebP`) verified by file signature.
    Image {
        /// Detected MIME type (e.g. `"image/png"`).
        media_type: String,
        /// Raw encoded image bytes ready for GPUI `Image::from_bytes`.
        bytes: Arc<Vec<u8>>,
    },
    /// Non-text or oversized binary file that cannot be rendered as source lines.
    Binary {
        /// Human-readable explanation shown in the preview placeholder.
        reason: String,
    },
}

/// Complete file preview snapshot returned by [`load_file_preview_blocking`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePreviewData {
    /// Absolute path on disk.
    pub path: PathBuf,
    /// Workspace-relative POSIX-style display path.
    pub relative_path: String,
    /// Total file size in bytes on disk.
    pub size_bytes: u64,
    /// Classified preview content.
    pub content: FilePreviewContent,
}

/// Result of reading a single directory level via [`list_directory_blocking`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryListing {
    /// Sorted immediate children of the requested directory.
    pub entries: Vec<FileTreeEntry>,
    /// Whether the directory contained more entries than [`MAX_DIR_ENTRIES`].
    pub truncated: bool,
}

/// Validate a single file or folder name for inline rename operations.
///
/// Rejects empty names, `.`, `..`, path separators, NUL bytes, and ASCII control characters.
pub fn validate_entry_name(raw: &str) -> Result<&str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Name cannot be empty.".to_owned());
    }
    if trimmed == "." || trimmed == ".." {
        return Err("Name cannot be '.' or '..'.".to_owned());
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Err("Name cannot contain path separators.".to_owned());
    }
    if trimmed.bytes().any(|b| b == 0 || b < 0x20 || b == 0x7f) {
        return Err("Name contains invalid control characters.".to_owned());
    }
    Ok(trimmed)
}

/// Validate a relative creation path (such as `"mod.rs"` or `"nested/mod.rs"`).
///
/// Allows creating nested subdirectories in one step while rejecting absolute paths, `..`,
/// `.`, empty segments, backslashes, and control characters.
pub fn validate_relative_create_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Path cannot be empty.".to_owned());
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Err("Path must be relative to the selected folder.".to_owned());
    }
    if trimmed.contains('\\') {
        return Err("Use '/' as the path separator.".to_owned());
    }

    let mut clean = PathBuf::new();
    for segment in trimmed.split('/') {
        let valid = validate_entry_name(segment)?;
        clean.push(valid);
    }

    if clean.as_os_str().is_empty() {
        return Err("Path cannot be empty.".to_owned());
    }
    Ok(clean)
}

/// Convert a relative filesystem path to normalized POSIX-style `'/'` display text.
pub fn normalize_posix_relative(path: &Path) -> String {
    let mut out = String::new();
    for component in path.components() {
        if let Component::Normal(part) = component {
            let text = part.to_string_lossy();
            if text.is_empty() {
                continue;
            }
            if !out.is_empty() {
                out.push('/');
            }
            out.push_str(&text);
        }
    }
    out
}

/// Infer a `syntect`-compatible language token from a file path's extension or basename.
pub fn infer_language_from_path(path: &Path) -> Option<String> {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if !lower.is_empty() {
            return Some(lower);
        }
    }
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)?;
    match name.as_str() {
        "makefile" | "gnumakefile" => Some("make".to_owned()),
        "cargo.lock" => Some("toml".to_owned()),
        "dockerfile" | ".gitignore" | ".ignore" | ".env" | ".env.local" | ".env.example"
        | ".zshrc" | ".bashrc" => Some("sh".to_owned()),
        _ => None,
    }
}

/// Verify that `target` resolves inside `workspace_root` without escaping via `..` or symlinks.
///
/// When `allow_root` is `false`, rejects `target == workspace_root`.
/// For non-existent paths (creation targets), canonicalizes the deepest existing ancestor and
/// joins the remaining relative segments lexically after rejecting any `..` components.
pub fn ensure_within_workspace(
    workspace_root: &Path,
    target: &Path,
    allow_root: bool,
) -> Result<PathBuf, String> {
    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|err| format!("Workspace root is unavailable: {err}"))?;

    let resolved = resolve_lexical_with_canonical_ancestor(target)?;
    if !resolved.starts_with(&canonical_root) {
        return Err("Target path escapes the active workspace.".to_owned());
    }
    if !allow_root && resolved == canonical_root {
        return Err("Operation cannot target the workspace root folder.".to_owned());
    }
    Ok(resolved)
}

fn resolve_lexical_with_canonical_ancestor(target: &Path) -> Result<PathBuf, String> {
    // If the target itself is a symlink, verify its parent directory canonically without
    // following the final symlink component so operations on symlinks stay anchored in place.
    if let Ok(meta) = fs::symlink_metadata(target) {
        if meta.file_type().is_symlink() {
            let parent = target
                .parent()
                .ok_or_else(|| "Invalid symlink path without parent directory.".to_owned())?;
            let name = target
                .file_name()
                .ok_or_else(|| "Invalid symlink path without filename.".to_owned())?;
            let canonical_parent = fs::canonicalize(parent)
                .map_err(|err| format!("Cannot resolve parent directory: {err}"))?;
            return Ok(canonical_parent.join(name));
        }
        return fs::canonicalize(target)
            .map_err(|err| format!("Cannot resolve path '{}': {err}", target.display()));
    }

    let mut pending: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = target;
    while !cursor.exists() {
        let Some(name) = cursor.file_name() else {
            return Err(format!("Invalid target path '{}'.", target.display()));
        };
        if name == ".." {
            return Err("Path cannot traverse above parent directories.".to_owned());
        }
        pending.push(name.to_os_string());
        let Some(parent) = cursor.parent() else {
            return Err(format!("Invalid target path '{}'.", target.display()));
        };
        cursor = parent;
    }

    let mut resolved = fs::canonicalize(cursor)
        .map_err(|err| format!("Cannot resolve ancestor directory: {err}"))?;
    for segment in pending.into_iter().rev() {
        if segment == "." {
            continue;
        }
        if segment == ".." {
            return Err("Path cannot traverse above parent directories.".to_owned());
        }
        resolved.push(segment);
    }
    Ok(resolved)
}

/// Read immediate children of `dir` inside `workspace_root`, sorted folders-first.
pub fn list_directory_blocking(
    workspace_root: &Path,
    dir: &Path,
    show_hidden: bool,
) -> Result<DirectoryListing, String> {
    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|err| format!("Workspace root is unavailable: {err}"))?;
    let canonical_dir = ensure_within_workspace(&canonical_root, dir, true)?;
    let dir_meta = fs::symlink_metadata(&canonical_dir)
        .map_err(|err| format!("Cannot inspect folder: {err}"))?;
    if !dir_meta.is_dir() {
        return Err("Target path is not a directory.".to_owned());
    }

    let read_dir =
        fs::read_dir(&canonical_dir).map_err(|err| format!("Cannot read folder: {err}"))?;

    let mut entries = Vec::new();
    let mut truncated = false;

    for entry_result in read_dir {
        let Ok(entry) = entry_result else {
            continue;
        };
        let os_name = entry.file_name();
        let name = os_name.to_string_lossy().into_owned();
        if name.is_empty() {
            continue;
        }
        let is_hidden = name.starts_with('.');
        if !show_hidden && is_hidden {
            continue;
        }

        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        let file_type = meta.file_type();
        let is_symlink = file_type.is_symlink();
        let is_dir = !is_symlink && file_type.is_dir();
        let size_bytes = (!is_dir).then_some(meta.len());

        let relative_path = path
            .strip_prefix(&canonical_root)
            .map_or_else(|_| name.clone(), normalize_posix_relative);

        entries.push(FileTreeEntry {
            name,
            relative_path,
            path,
            is_dir,
            is_symlink,
            is_hidden,
            size_bytes,
        });

        if entries.len() >= MAX_DIR_ENTRIES {
            truncated = true;
            break;
        }
    }

    entries.sort_by(compare_file_entries);

    Ok(DirectoryListing { entries, truncated })
}

fn compare_file_entries(a: &FileTreeEntry, b: &FileTreeEntry) -> Ordering {
    b.is_dir
        .cmp(&a.is_dir)
        .then_with(|| compare_ignore_ascii_case(&a.name, &b.name))
        .then_with(|| a.name.cmp(&b.name))
}

fn compare_ignore_ascii_case(a: &str, b: &str) -> Ordering {
    for (ca, cb) in a.chars().zip(b.chars()) {
        let ord = ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase());
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

/// Atomically create a new empty file at `parent_dir / rel_path` strictly inside `workspace_root`.
pub fn create_file_blocking(
    workspace_root: &Path,
    parent_dir: &Path,
    rel_path: &str,
) -> Result<PathBuf, String> {
    let canonical_parent = ensure_within_workspace(workspace_root, parent_dir, true)?;
    let validated_rel = validate_relative_create_path(rel_path)?;
    let target = canonical_parent.join(&validated_rel);
    let safe_target = ensure_within_workspace(workspace_root, &target, false)?;

    if safe_target.exists() || fs::symlink_metadata(&safe_target).is_ok() {
        return Err(format!("'{}' already exists.", validated_rel.display()));
    }

    if let Some(parent) = safe_target.parent()
        && !parent.exists()
    {
        let _ = ensure_within_workspace(workspace_root, parent, true)?;
        fs::create_dir_all(parent)
            .map_err(|err| format!("Failed to create parent directory: {err}"))?;
    }

    let _file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&safe_target)
        .map_err(|err| format!("Failed to create file '{}': {err}", validated_rel.display()))?;

    Ok(safe_target)
}

/// Create a new directory at `parent_dir / rel_path` strictly inside `workspace_root`.
pub fn create_directory_blocking(
    workspace_root: &Path,
    parent_dir: &Path,
    rel_path: &str,
) -> Result<PathBuf, String> {
    let canonical_parent = ensure_within_workspace(workspace_root, parent_dir, true)?;
    let validated_rel = validate_relative_create_path(rel_path)?;
    let target = canonical_parent.join(&validated_rel);
    let safe_target = ensure_within_workspace(workspace_root, &target, false)?;

    if safe_target.exists() || fs::symlink_metadata(&safe_target).is_ok() {
        return Err(format!("'{}' already exists.", validated_rel.display()));
    }

    fs::create_dir_all(&safe_target).map_err(|err| {
        format!(
            "Failed to create folder '{}': {err}",
            validated_rel.display()
        )
    })?;

    Ok(safe_target)
}

/// Rename a file, folder, or symlink in place within its parent directory inside `workspace_root`.
pub fn rename_entry_blocking(
    workspace_root: &Path,
    source: &Path,
    new_name: &str,
) -> Result<PathBuf, String> {
    let valid_name = validate_entry_name(new_name)?;
    let safe_source = ensure_within_workspace(workspace_root, source, false)?;
    let parent = safe_source
        .parent()
        .ok_or_else(|| "Cannot rename entry without a parent directory.".to_owned())?;
    let destination = parent.join(valid_name);
    let safe_destination = ensure_within_workspace(workspace_root, &destination, false)?;

    let current_name = safe_source
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if current_name == valid_name {
        return Ok(safe_source);
    }

    let is_case_only_rename = current_name.eq_ignore_ascii_case(valid_name);
    if !is_case_only_rename && fs::symlink_metadata(&safe_destination).is_ok() {
        return Err(format!("'{valid_name}' already exists in this folder."));
    }

    fs::rename(&safe_source, &safe_destination)
        .map_err(|err| format!("Failed to rename to '{valid_name}': {err}"))?;

    Ok(safe_destination)
}

/// Permanently delete a file, symlink, or directory strictly inside `workspace_root`.
///
/// Symlinks are unlinked without following their target.
pub fn delete_entry_blocking(workspace_root: &Path, target: &Path) -> Result<(), String> {
    let safe_target = ensure_within_workspace(workspace_root, target, false)?;
    let meta = fs::symlink_metadata(&safe_target)
        .map_err(|err| format!("Cannot inspect entry for deletion: {err}"))?;
    let file_type = meta.file_type();

    if file_type.is_symlink() || file_type.is_file() {
        fs::remove_file(&safe_target).map_err(|err| format!("Failed to delete file: {err}"))?;
    } else if file_type.is_dir() {
        fs::remove_dir_all(&safe_target)
            .map_err(|err| format!("Failed to delete folder: {err}"))?;
    } else {
        return Err("Unsupported filesystem entry type.".to_owned());
    }
    Ok(())
}

/// Load a bounded preview of `target` inside `workspace_root` for the File Preview pane.
pub fn load_file_preview_blocking(
    workspace_root: &Path,
    target: &Path,
) -> Result<FilePreviewData, String> {
    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|err| format!("Workspace root is unavailable: {err}"))?;
    let safe_target = ensure_within_workspace(&canonical_root, target, false)?;

    let meta = fs::metadata(&safe_target).map_err(|err| format!("Cannot read file: {err}"))?;
    if meta.is_dir() {
        return Err("Directories cannot be previewed as files.".to_owned());
    }
    if !meta.is_file() {
        return Err("Only regular files can be previewed.".to_owned());
    }

    let size_bytes = meta.len();
    let relative_path = safe_target.strip_prefix(&canonical_root).map_or_else(
        |_| safe_target.display().to_string(),
        normalize_posix_relative,
    );

    let mut file =
        fs::File::open(&safe_target).map_err(|err| format!("Cannot open file: {err}"))?;
    let mut sniff = vec![0u8; SNIFF_PREFIX_BYTES.min(usize::try_from(size_bytes).unwrap_or(0))];
    let sniff_read = file
        .read(&mut sniff)
        .map_err(|err| format!("Failed reading file header: {err}"))?;
    sniff.truncate(sniff_read);

    if let Some(mime) = detect_image_mime(&sniff) {
        let size_usize = usize::try_from(size_bytes).unwrap_or(usize::MAX);
        if size_usize > MAX_PREVIEW_IMAGE_BYTES {
            let max_mib = MAX_PREVIEW_IMAGE_BYTES / (1024 * 1024);
            return Ok(FilePreviewData {
                path: safe_target,
                relative_path,
                size_bytes,
                content: FilePreviewContent::Binary {
                    reason: format!("Image exceeds the {max_mib} MiB inline preview limit."),
                },
            });
        }
        let mut bytes = Vec::with_capacity(size_usize);
        bytes.extend_from_slice(&sniff);
        file.read_to_end(&mut bytes)
            .map_err(|err| format!("Failed reading image bytes: {err}"))?;
        return Ok(FilePreviewData {
            path: safe_target,
            relative_path,
            size_bytes,
            content: FilePreviewContent::Image {
                media_type: mime.to_owned(),
                bytes: Arc::new(bytes),
            },
        });
    }

    if sniff.contains(&0) {
        return Ok(FilePreviewData {
            path: safe_target,
            relative_path,
            size_bytes,
            content: FilePreviewContent::Binary {
                reason: "Binary file cannot be previewed as text.".to_owned(),
            },
        });
    }

    let remaining_budget = MAX_PREVIEW_TEXT_BYTES.saturating_sub(sniff.len());
    let mut raw = sniff;
    if remaining_budget > 0 {
        let mut limited = file.take(u64::try_from(remaining_budget).unwrap_or(u64::MAX));
        limited
            .read_to_end(&mut raw)
            .map_err(|err| format!("Failed reading file content: {err}"))?;
    }

    if raw.contains(&0) {
        return Ok(FilePreviewData {
            path: safe_target,
            relative_path,
            size_bytes,
            content: FilePreviewContent::Binary {
                reason: "Binary file cannot be previewed as text.".to_owned(),
            },
        });
    }

    let truncated_bytes = u64::try_from(raw.len()).unwrap_or(u64::MAX) < size_bytes;
    let decoded = decode_utf8_preview(&raw, truncated_bytes);
    let (content, line_count, truncated_lines) = cap_preview_lines(&decoded, MAX_PREVIEW_LINES);
    let language = infer_language_from_path(&safe_target);

    Ok(FilePreviewData {
        path: safe_target,
        relative_path,
        size_bytes,
        content: FilePreviewContent::Text {
            content,
            language,
            line_count,
            truncated_bytes,
            truncated_lines,
        },
    })
}

fn decode_utf8_preview(bytes: &[u8], truncated_bytes: bool) -> String {
    match std::str::from_utf8(bytes) {
        Ok(valid) => valid.to_owned(),
        Err(err) => {
            // If we stopped at MAX_PREVIEW_TEXT_BYTES in the middle of a multi-byte UTF-8 sequence,
            // drop only the incomplete trailing bytes so valid UTF-8 files preview cleanly.
            if truncated_bytes
                && err.error_len().is_none()
                && let Ok(valid_prefix) = std::str::from_utf8(&bytes[..err.valid_up_to()])
            {
                return valid_prefix.to_owned();
            }
            String::from_utf8_lossy(bytes).into_owned()
        }
    }
}

fn cap_preview_lines(text: &str, max_lines: usize) -> (String, usize, bool) {
    if text.is_empty() {
        return (String::new(), 0, false);
    }
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;

    for (idx, line) in text.lines().enumerate() {
        if idx >= max_lines {
            truncated = true;
            break;
        }
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(line);
        count += 1;
    }

    (out, count, truncated)
}

/// Reveal `path` in the operating system's native file manager (Finder on macOS, default file
/// manager on Linux).
pub fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("Failed to reveal in Finder: {err}"))
    }
    #[cfg(target_os = "linux")]
    {
        let target = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        std::process::Command::new("xdg-open")
            .arg(target)
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("Failed to open file manager: {err}"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = path;
        Err("Revealing files in the OS file manager is not supported on this platform.".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn validates_entry_names_and_relative_paths() {
        assert_eq!(validate_entry_name("sidebar.rs").unwrap(), "sidebar.rs");
        assert_eq!(validate_entry_name("  README.md  ").unwrap(), "README.md");
        assert!(validate_entry_name("").is_err());
        assert!(validate_entry_name("   ").is_err());
        assert!(validate_entry_name(".").is_err());
        assert!(validate_entry_name("..").is_err());
        assert!(validate_entry_name("a/b").is_err());
        assert!(validate_entry_name(r"a\b").is_err());
        assert!(validate_entry_name("bad\0name").is_err());

        assert_eq!(
            validate_relative_create_path("src/ui/file.rs").unwrap(),
            PathBuf::from("src/ui/file.rs")
        );
        assert_eq!(
            validate_relative_create_path("nested/dir/").unwrap(),
            PathBuf::from("nested/dir")
        );
        assert!(validate_relative_create_path("/etc/passwd").is_err());
        assert!(validate_relative_create_path("../escape.txt").is_err());
        assert!(validate_relative_create_path("src/../escape.txt").is_err());
        assert!(validate_relative_create_path("src//empty.rs").is_err());
    }

    #[test]
    fn directory_listing_sorts_folders_first_and_respects_hidden_toggle() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        fs::create_dir(root.join("zeta_dir")).expect("zeta_dir");
        fs::create_dir(root.join("Alpha_dir")).expect("Alpha_dir");
        fs::create_dir(root.join(".hidden_dir")).expect(".hidden_dir");
        fs::write(root.join("b.txt"), "hello").expect("b.txt");
        fs::write(root.join("A.rs"), "fn main() {}").expect("A.rs");
        fs::write(root.join(".env"), "SECRET=1").expect(".env");

        let without_hidden = list_directory_blocking(root, root, false).expect("list visible");
        let names: Vec<&str> = without_hidden
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(names, vec!["Alpha_dir", "zeta_dir", "A.rs", "b.txt"]);
        assert!(without_hidden.entries[0].is_dir);
        assert!(!without_hidden.entries[2].is_dir);

        let with_hidden = list_directory_blocking(root, root, true).expect("list with hidden");
        let all_names: Vec<&str> = with_hidden
            .entries
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            all_names,
            vec![
                ".hidden_dir",
                "Alpha_dir",
                "zeta_dir",
                ".env",
                "A.rs",
                "b.txt"
            ]
        );
        assert!(with_hidden.entries[0].is_hidden);
        assert!(with_hidden.entries[3].is_hidden);
    }

    #[test]
    fn crud_operations_enforce_workspace_containment_and_atomic_creation() {
        let outer = tempdir().expect("outer tempdir");
        let root = outer.path().join("workspace");
        let outside_file = outer.path().join("outside.txt");
        fs::create_dir(&root).expect("create workspace");
        fs::write(&outside_file, "do not touch").expect("write outside");

        // Create nested file and folder cleanly.
        let created_file =
            create_file_blocking(&root, &root, "src/notes.md").expect("create nested file");
        assert!(created_file.is_file());
        assert!(create_file_blocking(&root, &root, "src/notes.md").is_err());

        let created_dir =
            create_directory_blocking(&root, &root, "docs/guides").expect("create nested dir");
        assert!(created_dir.is_dir());
        assert!(create_directory_blocking(&root, &root, "docs/guides").is_err());

        // Rename file in place.
        let renamed = rename_entry_blocking(&root, &created_file, "readme.md").expect("rename");
        assert!(!created_file.exists());
        assert!(renamed.is_file());

        // Reject escaping workspace or deleting root.
        assert!(ensure_within_workspace(&root, &outside_file, false).is_err());
        assert!(delete_entry_blocking(&root, &outside_file).is_err());
        assert!(delete_entry_blocking(&root, &root).is_err());
        assert!(outside_file.is_file());

        // Delete file and directory cleanly.
        delete_entry_blocking(&root, &renamed).expect("delete file");
        assert!(!renamed.exists());
        delete_entry_blocking(&root, &root.join("docs")).expect("delete dir");
        assert!(!root.join("docs").exists());
    }

    #[test]
    fn file_preview_loads_text_image_and_binary_safely() {
        let dir = tempdir().expect("tempdir");
        let root = dir.path();

        // Source text file.
        let rs_path = root.join("lib.rs");
        fs::write(&rs_path, "pub fn answer() -> u32 {\n    42\n}\n").expect("write rs");
        let rs_preview = load_file_preview_blocking(root, &rs_path).expect("load rs");
        assert_eq!(rs_preview.relative_path, "lib.rs");
        match rs_preview.content {
            FilePreviewContent::Text {
                content,
                language,
                line_count,
                truncated_bytes,
                truncated_lines,
            } => {
                assert!(content.contains("answer"));
                assert_eq!(language.as_deref(), Some("rs"));
                assert_eq!(line_count, 3);
                assert!(!truncated_bytes);
                assert!(!truncated_lines);
            }
            other => panic!("expected text preview, got {other:?}"),
        }

        // Binary file with NUL bytes.
        let bin_path = root.join("blob.bin");
        fs::write(&bin_path, [0x7f, b'E', b'L', b'F', 0x00, 0x01]).expect("write bin");
        let bin_preview = load_file_preview_blocking(root, &bin_path).expect("load bin");
        assert!(matches!(
            bin_preview.content,
            FilePreviewContent::Binary { .. }
        ));

        // Valid PNG magic header.
        let png_path = root.join("pixel.png");
        let png_bytes = [
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D,
        ];
        fs::write(&png_path, png_bytes).expect("write png");
        let png_preview = load_file_preview_blocking(root, &png_path).expect("load png");
        assert!(matches!(
            png_preview.content,
            FilePreviewContent::Image { ref media_type, .. } if media_type == "image/png"
        ));
    }
}
