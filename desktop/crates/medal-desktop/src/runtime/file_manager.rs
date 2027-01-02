//! Safe, workspace-scoped filesystem operations and bounded file preview loading for the
//! sidebar file manager.
//!
//! All filesystem I/O functions in this module are designed to run on a background thread pool
//! (`TokioRuntime::spawn_blocking` or GPUI's background executor) and enforce strict workspace
//! containment so path traversal or symlinks cannot read, mutate, or delete outside the active
//! workspace root.

use std::cmp::Ordering;
use std::fs::{self, OpenOptions};
use std::io::{self, Read as _};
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

/// Result of initializing a workspace root off the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceRootSnapshot {
    /// Canonicalized workspace root directory.
    pub canonical_root: PathBuf,
    /// Optional POSIX prefix of `canonical_root` relative to its enclosing Git repository root
    /// (for example `"desktop"` when opening `<repo>/desktop`), or `None` at the repo root /
    /// outside Git.
    pub git_workspace_prefix: Option<String>,
    /// Initial directory listing of `canonical_root`.
    pub listing: DirectoryListing,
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
/// `.`, empty segments, backslashes, Windows path prefixes, and control characters.
/// When `allow_trailing_slash` is `false` (creating a file), a trailing `'/'` is rejected so
/// directory-style input never silently creates a regular file.
pub fn validate_relative_create_path_with_mode(
    raw: &str,
    allow_trailing_slash: bool,
) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Path cannot be empty.".to_owned());
    }
    if !allow_trailing_slash && trimmed.ends_with('/') {
        return Err("File path cannot end with '/'.".to_owned());
    }
    let normalized = if allow_trailing_slash {
        trimmed.trim_end_matches('/')
    } else {
        trimmed
    };
    if normalized.is_empty() {
        return Err("Path cannot be empty.".to_owned());
    }
    if normalized.starts_with('/') || normalized.starts_with('\\') {
        return Err("Path must be relative to the selected folder.".to_owned());
    }
    if normalized.contains('\\') {
        return Err("Use '/' as the path separator.".to_owned());
    }
    if Path::new(normalized)
        .components()
        .any(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
    {
        return Err("Path must be relative to the selected folder.".to_owned());
    }

    let mut clean = PathBuf::new();
    for segment in normalized.split('/') {
        let valid = validate_entry_name(segment)?;
        clean.push(valid);
    }

    if clean.as_os_str().is_empty() {
        return Err("Path cannot be empty.".to_owned());
    }
    Ok(clean)
}

/// Validate a relative creation path allowing an optional trailing `'/'`.
pub fn validate_relative_create_path(raw: &str) -> Result<PathBuf, String> {
    validate_relative_create_path_with_mode(raw, true)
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

/// Compute `canonical_root`'s relative POSIX prefix inside its enclosing Git repository root,
/// if `canonical_root` is a subdirectory of a Git repo (e.g. `Some("desktop")`).
pub fn find_git_workspace_prefix(canonical_root: &Path) -> Option<String> {
    let mut cursor = canonical_root;
    loop {
        if fs::symlink_metadata(cursor.join(".git")).is_ok() {
            let rel = canonical_root.strip_prefix(cursor).ok()?;
            let prefix = normalize_posix_relative(rel);
            return (!prefix.is_empty()).then_some(prefix);
        }
        cursor = cursor.parent()?;
    }
}

/// Canonicalize `workspace_root`, compute its Git subdirectory prefix, and list its immediate
/// children on a background thread.
pub fn load_workspace_root_blocking(
    workspace_root: &Path,
    show_hidden: bool,
) -> Result<WorkspaceRootSnapshot, String> {
    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|err| format!("Workspace root is unavailable: {err}"))?;
    let listing = list_directory_blocking(&canonical_root, &canonical_root, show_hidden)?;
    let git_workspace_prefix = find_git_workspace_prefix(&canonical_root);
    Ok(WorkspaceRootSnapshot {
        canonical_root,
        git_workspace_prefix,
        listing,
    })
}

/// Verify that `target` resolves inside `workspace_root` without escaping via `..` or symlinks.
///
/// For existing symlinks, keeps the final symlink anchored inside its canonical parent directory
/// so rename and delete operations act on the symlink itself rather than its target. For reading
/// file contents (which follows symlinks), use [`ensure_canonical_within_workspace`] instead.
///
/// When `allow_root` is `false`, rejects `target == workspace_root`.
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

/// Verify that `target`, after following any symlinks via [`fs::canonicalize`], resolves strictly
/// inside `workspace_root`.
///
/// Rejects dangling symlinks as well as symlinks pointing outside the active workspace.
pub fn ensure_canonical_within_workspace(
    workspace_root: &Path,
    target: &Path,
    allow_root: bool,
) -> Result<PathBuf, String> {
    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|err| format!("Workspace root is unavailable: {err}"))?;
    let canonical_target = fs::canonicalize(target)
        .map_err(|err| format!("Cannot resolve path '{}': {err}", target.display()))?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err("Target path escapes the active workspace.".to_owned());
    }
    if !allow_root && canonical_target == canonical_root {
        return Err("Operation cannot target the workspace root folder.".to_owned());
    }
    Ok(canonical_target)
}

fn resolve_lexical_with_canonical_ancestor(target: &Path) -> Result<PathBuf, String> {
    // If the target itself exists as a symlink, verify its parent directory canonically without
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

    // Walk ancestors using `symlink_metadata` (NOT `Path::exists`) so dangling symlinks stop the
    // walk immediately and fail canonicalization instead of being silently treated as missing dirs.
    let mut pending: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = target;
    while fs::symlink_metadata(cursor).is_err() {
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
    let canonical_dir = ensure_canonical_within_workspace(&canonical_root, dir, true)?;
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
    let canonical_parent = ensure_canonical_within_workspace(workspace_root, parent_dir, true)?;
    let validated_rel = validate_relative_create_path_with_mode(rel_path, false)?;
    let target = canonical_parent.join(&validated_rel);
    let safe_target = ensure_within_workspace(workspace_root, &target, false)?;

    if fs::symlink_metadata(&safe_target).is_ok() {
        return Err(format!("'{}' already exists.", validated_rel.display()));
    }

    if let Some(parent) = safe_target.parent()
        && fs::symlink_metadata(parent).is_err()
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
    let canonical_parent = ensure_canonical_within_workspace(workspace_root, parent_dir, true)?;
    let validated_rel = validate_relative_create_path_with_mode(rel_path, true)?;
    let target = canonical_parent.join(&validated_rel);
    let safe_target = ensure_within_workspace(workspace_root, &target, false)?;

    if fs::symlink_metadata(&safe_target).is_ok() {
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
///
/// Refuses to overwrite any distinct existing entry on both case-sensitive (Linux) and
/// case-insensitive (macOS APFS) filesystems while permitting true case-only renames of the same
/// inode.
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

    if let Ok(dest_meta) = fs::symlink_metadata(&safe_destination) {
        let same_entry = fs::symlink_metadata(&safe_source)
            .ok()
            .is_some_and(|src_meta| {
                is_same_filesystem_entry(&src_meta, &dest_meta, parent, valid_name)
            });
        if !same_entry {
            return Err(format!("'{valid_name}' already exists in this folder."));
        }
    }

    fs::rename(&safe_source, &safe_destination)
        .map_err(|err| format!("Failed to rename to '{valid_name}': {err}"))?;

    Ok(safe_destination)
}

fn is_same_filesystem_entry(
    src_meta: &fs::Metadata,
    dest_meta: &fs::Metadata,
    parent: &Path,
    dest_name: &str,
) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let _ = (parent, dest_name);
        src_meta.dev() == dest_meta.dev() && src_meta.ino() == dest_meta.ino()
    }
    #[cfg(not(unix))]
    {
        let _ = (src_meta, dest_meta);
        // On non-Unix platforms, treat as same entry only when no exact-case entry exists.
        fs::read_dir(parent).ok().is_some_and(|entries| {
            !entries
                .filter_map(Result::ok)
                .any(|e| e.file_name() == std::ffi::OsStr::new(dest_name))
        })
    }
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
///
/// Strictly follows symlinks during canonicalization and rejects any target escaping
/// `workspace_root` (including external or dangling symlinks).
pub fn load_file_preview_blocking(
    workspace_root: &Path,
    target: &Path,
) -> Result<FilePreviewData, String> {
    let canonical_root = fs::canonicalize(workspace_root)
        .map_err(|err| format!("Workspace root is unavailable: {err}"))?;
    let safe_anchored = ensure_within_workspace(&canonical_root, target, false)?;
    let canonical_target =
        ensure_canonical_within_workspace(&canonical_root, &safe_anchored, false)?;

    let meta = fs::metadata(&canonical_target).map_err(|err| format!("Cannot read file: {err}"))?;
    if meta.is_dir() {
        return Err("Directories cannot be previewed as files.".to_owned());
    }
    if !meta.is_file() {
        return Err("Only regular files can be previewed.".to_owned());
    }

    let size_bytes = meta.len();
    let relative_path = safe_anchored.strip_prefix(&canonical_root).map_or_else(
        |_| canonical_target.display().to_string(),
        normalize_posix_relative,
    );

    let mut file =
        fs::File::open(&canonical_target).map_err(|err| format!("Cannot open file: {err}"))?;
    let sniff = read_up_to(&mut file, SNIFF_PREFIX_BYTES)
        .map_err(|err| format!("Failed reading file header: {err}"))?;

    if let Some(mime) = detect_image_mime(&sniff) {
        return read_image_preview(file, &sniff, mime, safe_anchored, relative_path, size_bytes);
    }

    if sniff.contains(&0) {
        return Ok(FilePreviewData {
            path: safe_anchored,
            relative_path,
            size_bytes,
            content: FilePreviewContent::Binary {
                reason: "Binary file cannot be previewed as text.".to_owned(),
            },
        });
    }

    // Read 1 extra byte beyond MAX_PREVIEW_TEXT_BYTES so truncation detection is exact even if
    // the file changed size since `metadata()`.
    let remaining_budget = MAX_PREVIEW_TEXT_BYTES
        .saturating_sub(sniff.len())
        .saturating_add(1);
    let mut raw = sniff;
    if remaining_budget > 0 {
        let mut limited = file.take(u64::try_from(remaining_budget).unwrap_or(u64::MAX));
        limited
            .read_to_end(&mut raw)
            .map_err(|err| format!("Failed reading file content: {err}"))?;
    }

    if raw.contains(&0) {
        return Ok(FilePreviewData {
            path: safe_anchored,
            relative_path,
            size_bytes,
            content: FilePreviewContent::Binary {
                reason: "Binary file cannot be previewed as text.".to_owned(),
            },
        });
    }

    let truncated_bytes = raw.len() > MAX_PREVIEW_TEXT_BYTES;
    if truncated_bytes {
        raw.truncate(MAX_PREVIEW_TEXT_BYTES);
    }
    let effective_size = if truncated_bytes {
        size_bytes.max(u64::try_from(raw.len()).unwrap_or(u64::MAX))
    } else {
        u64::try_from(raw.len()).unwrap_or(size_bytes)
    };
    let decoded = decode_utf8_preview(&raw, truncated_bytes);
    let (content, line_count, truncated_lines) = cap_preview_lines(&decoded, MAX_PREVIEW_LINES);
    let language = infer_language_from_path(&safe_anchored);

    Ok(FilePreviewData {
        path: safe_anchored,
        relative_path,
        size_bytes: effective_size,
        content: FilePreviewContent::Text {
            content,
            language,
            line_count,
            truncated_bytes,
            truncated_lines,
        },
    })
}

fn read_image_preview(
    file: fs::File,
    sniff: &[u8],
    mime: &str,
    path: PathBuf,
    relative_path: String,
    size_bytes: u64,
) -> Result<FilePreviewData, String> {
    let remaining_cap = MAX_PREVIEW_IMAGE_BYTES
        .saturating_sub(sniff.len())
        .saturating_add(1);
    let mut bytes = Vec::with_capacity(
        usize::try_from(size_bytes)
            .unwrap_or(MAX_PREVIEW_IMAGE_BYTES)
            .min(MAX_PREVIEW_IMAGE_BYTES),
    );
    bytes.extend_from_slice(sniff);
    let mut limited = file.take(u64::try_from(remaining_cap).unwrap_or(u64::MAX));
    limited
        .read_to_end(&mut bytes)
        .map_err(|err| format!("Failed reading image bytes: {err}"))?;
    if bytes.len() > MAX_PREVIEW_IMAGE_BYTES {
        let max_mib = MAX_PREVIEW_IMAGE_BYTES / (1024 * 1024);
        return Ok(FilePreviewData {
            path,
            relative_path,
            size_bytes: size_bytes.max(u64::try_from(bytes.len()).unwrap_or(u64::MAX)),
            content: FilePreviewContent::Binary {
                reason: format!("Image exceeds the {max_mib} MiB inline preview limit."),
            },
        });
    }
    let actual_len = u64::try_from(bytes.len()).unwrap_or(size_bytes);
    Ok(FilePreviewData {
        path,
        relative_path,
        size_bytes: actual_len,
        content: FilePreviewContent::Image {
            media_type: mime.to_owned(),
            bytes: Arc::new(bytes),
        },
    })
}

fn read_up_to<R: io::Read>(reader: &mut R, limit: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(limit.min(4096));
    let mut buf = [0u8; 1024];
    while out.len() < limit {
        let want = buf.len().min(limit - out.len());
        match reader.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(out)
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

/// Reveal `path` inside `workspace_root` in the operating system's native file manager
/// (Finder on macOS, default file manager on Linux), waiting for exit to reap the child process.
///
/// Must be called on a background thread.
pub fn reveal_in_file_manager_blocking(workspace_root: &Path, path: &Path) -> Result<(), String> {
    let safe_path = ensure_within_workspace(workspace_root, path, true)?;
    reveal_in_file_manager(&safe_path)
}

/// Reveal `path` in the operating system's native file manager (Finder on macOS, default file
/// manager on Linux), reaping the spawned helper process cleanly.
pub fn reveal_in_file_manager(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .status()
            .map_err(|err| format!("Failed to reveal in Finder: {err}"))?;
        if !status.success() {
            return Err(format!("Finder exited with status {status}."));
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let target = if fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        let status = std::process::Command::new("xdg-open")
            .arg(target)
            .status()
            .map_err(|err| format!("Failed to open file manager: {err}"))?;
        if !status.success() {
            return Err(format!("File manager exited with status {status}."));
        }
        Ok(())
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
        assert!(validate_relative_create_path_with_mode("notes/", false).is_err());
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
        assert!(create_file_blocking(&root, &root, "trailing_slash/").is_err());

        let created_dir =
            create_directory_blocking(&root, &root, "docs/guides").expect("create nested dir");
        assert!(created_dir.is_dir());
        assert!(create_directory_blocking(&root, &root, "docs/guides").is_err());

        // Rename file in place.
        let renamed = rename_entry_blocking(&root, &created_file, "readme.md").expect("rename");
        assert!(!created_file.exists());
        assert!(renamed.is_file());

        // Case-only rename on the same file succeeds without clobbering anything else.
        let cased = rename_entry_blocking(&root, &renamed, "README.md").expect("case-only rename");
        assert!(cased.is_file());

        // Reject escaping workspace or deleting root.
        assert!(ensure_within_workspace(&root, &outside_file, false).is_err());
        assert!(delete_entry_blocking(&root, &outside_file).is_err());
        assert!(delete_entry_blocking(&root, &root).is_err());
        assert!(outside_file.is_file());

        // Delete file and directory cleanly.
        delete_entry_blocking(&root, &cased).expect("delete file");
        assert!(!cased.exists());
        delete_entry_blocking(&root, &root.join("docs")).expect("delete dir");
        assert!(!root.join("docs").exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_and_dangling_symlink_traversal_are_blocked() {
        use std::os::unix::fs::symlink;

        let outer = tempdir().expect("outer tempdir");
        let root = outer.path().join("workspace");
        let outside_secret = outer.path().join("secret.txt");
        let outside_missing_dir = outer.path().join("missing_outside_dir");
        fs::create_dir(&root).expect("create workspace");
        fs::write(&outside_secret, "TOP_SECRET_TOKEN").expect("write secret");

        // 1. Live symlink pointing outside workspace must NEVER be readable via preview.
        let leak_link = root.join("leak.txt");
        symlink(&outside_secret, &leak_link).expect("create leak symlink");
        assert!(
            load_file_preview_blocking(&root, &leak_link).is_err(),
            "preview must reject external file symlink"
        );

        // 2. Dangling symlink pointing outside workspace must block preview AND nested creation.
        let dangling_dir_link = root.join("escape_dir");
        symlink(&outside_missing_dir, &dangling_dir_link).expect("create dangling symlink");
        assert!(
            ensure_within_workspace(&root, &dangling_dir_link.join("pwn.txt"), false).is_err(),
            "dangling symlink ancestor must not pass workspace containment"
        );
        assert!(
            create_file_blocking(&root, &root, "escape_dir/pwn.txt").is_err(),
            "create_file_blocking must reject dangling symlink traversal"
        );
        assert!(
            create_directory_blocking(&root, &root, "escape_dir/sub").is_err(),
            "create_directory_blocking must reject dangling symlink traversal"
        );
        assert!(!outside_missing_dir.exists());

        // 3. Deleting an external symlink unlinks ONLY the symlink and preserves the outside file.
        delete_entry_blocking(&root, &leak_link).expect("unlink symlink");
        assert!(fs::symlink_metadata(&leak_link).is_err());
        assert!(outside_secret.is_file());

        // 4. Internal symlink pointing inside workspace IS previewable cleanly.
        let inside_file = root.join("real.txt");
        let inside_link = root.join("alias.txt");
        fs::write(&inside_file, "safe inside content").expect("write inside");
        symlink(&inside_file, &inside_link).expect("create inside symlink");
        let preview =
            load_file_preview_blocking(&root, &inside_link).expect("internal symlink allowed");
        assert_eq!(preview.relative_path, "alias.txt");
        assert!(matches!(
            preview.content,
            FilePreviewContent::Text { ref content, .. } if content == "safe inside content"
        ));
    }

    #[test]
    fn git_workspace_prefix_detects_subdirectory_workspaces() {
        let outer = tempdir().expect("outer tempdir");
        let repo = outer.path().join("repo");
        let nested = repo.join("desktop/crates");
        fs::create_dir_all(repo.join(".git")).expect("create .git");
        fs::create_dir_all(&nested).expect("create nested");

        let canonical_repo = fs::canonicalize(&repo).expect("canonical repo");
        let canonical_nested = fs::canonicalize(&nested).expect("canonical nested");
        assert_eq!(find_git_workspace_prefix(&canonical_repo), None);
        assert_eq!(
            find_git_workspace_prefix(&canonical_nested).as_deref(),
            Some("desktop/crates")
        );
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

    #[test]
    fn rename_rejects_distinct_existing_target_and_reveal_enforces_workspace_boundary() {
        let outer = tempdir().expect("outer tempdir");
        let root = outer.path().join("ws");
        let outside = outer.path().join("outside.txt");
        fs::create_dir_all(&root).expect("create ws");
        fs::write(&outside, "secret").expect("write outside");

        let file_a = root.join("a.txt");
        let file_b = root.join("b.txt");
        fs::write(&file_a, "alpha").expect("write a");
        fs::write(&file_b, "beta").expect("write b");

        // Renaming over a distinct existing file must fail and preserve both files untouched.
        let err = rename_entry_blocking(&root, &file_a, "b.txt")
            .expect_err("must reject overwriting distinct existing file");
        assert!(err.contains("already exists"), "unexpected error: {err}");
        assert_eq!(fs::read_to_string(&file_a).expect("read a"), "alpha");
        assert_eq!(fs::read_to_string(&file_b).expect("read b"), "beta");

        // Revealing a path outside workspace_root must be rejected before spawning any OS tool.
        assert!(
            reveal_in_file_manager_blocking(&root, &outside).is_err(),
            "reveal must reject paths escaping workspace root"
        );
    }
}
