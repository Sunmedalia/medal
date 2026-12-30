//! `list_dir` 工具：基于并行目录遍历（`ignore::WalkBuilder::build_parallel`）以确定性树形结构列举工作区目录，免除 `shell_exec("ls")` 审批开销。

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ignore::WalkState;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::util::{build_safe_walker, is_protected_credential_path, map_sandbox_err};

const DEFAULT_MAX_DEPTH: usize = 2;
const MAX_ALLOWED_DEPTH: usize = 4;
const DEFAULT_MAX_ENTRIES: usize = 200;
const MAX_ALLOWED_ENTRIES: usize = 500;
const MAX_SCAN_ENTRIES: usize = 10_000;
const MAX_WALKER_THREADS: usize = 8;

/// Strongly-typed arguments for `list_dir`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListDirArgs {
    /// Directory path inside the workspace (default: ".").
    #[serde(default)]
    pub path: Option<String>,
    /// Maximum directory traversal depth (1 = direct children, default: 2, max: 4).
    #[serde(default)]
    pub max_depth: Option<usize>,
    /// Include hidden dotfiles (default: false; `.git` is always skipped).
    #[serde(default)]
    pub show_hidden: Option<bool>,
    /// Bypass `.gitignore` / `.ignore` rules while still skipping `.git` metadata (default: false).
    #[serde(default)]
    pub no_ignore: Option<bool>,
    /// Maximum number of entries returned (default: 200, max: 500).
    #[serde(default)]
    pub max_entries: Option<usize>,
}

/// 只读并发目录树浏览工具（`list_dir`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct ListDirTool;

#[async_trait]
impl TypedTool for ListDirTool {
    type Args = ListDirArgs;

    fn name(&self) -> &'static str {
        "list_dir"
    }

    fn description(&self) -> &'static str {
        "List files and subdirectories in a workspace directory as a concise tree (respects .gitignore unless no_ignore=true). Prefer this over shell_exec for inspecting directory layout."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::ReadOnlyParallel
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::FsRead
    }

    async fn execute_typed(
        &self,
        ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        let dir_input = args.path.as_deref().unwrap_or(".");
        let safe_dir = ctx
            .sandbox
            .validate_path(Path::new(dir_input), PathAccess::Read)
            .map_err(|err| map_sandbox_err(&err))?;

        let meta =
            tokio::fs::metadata(&safe_dir)
                .await
                .map_err(|err| ToolError::ExecutionFailed {
                    message: format!("failed to inspect directory '{dir_input}': {err}"),
                })?;
        if !meta.is_dir() {
            return Err(ToolError::ExecutionFailed {
                message: format!(
                    "'{dir_input}' is not a directory; use read_file to inspect file contents"
                ),
            });
        }

        let max_depth = args
            .max_depth
            .unwrap_or(DEFAULT_MAX_DEPTH)
            .clamp(1, MAX_ALLOWED_DEPTH);
        let show_hidden = args.show_hidden.unwrap_or(false);
        let no_ignore = args.no_ignore.unwrap_or(false);
        let max_entries = args
            .max_entries
            .unwrap_or(DEFAULT_MAX_ENTRIES)
            .clamp(1, MAX_ALLOWED_ENTRIES);
        let workspace_root = std::fs::canonicalize(&ctx.workspace_root)
            .unwrap_or_else(|_| ctx.workspace_root.clone());
        let display_root = dir_input.to_owned();
        let cancel = ctx.cancel;

        let rendered = tokio::task::spawn_blocking(move || {
            list_directory_tree(
                &safe_dir,
                &workspace_root,
                &display_root,
                max_depth,
                show_hidden,
                no_ignore,
                max_entries,
                &cancel,
            )
        })
        .await
        .map_err(|err| ToolError::Internal {
            message: format!("list_dir worker panicked: {err}"),
        })??;

        Ok(ToolOutput::text(rendered))
    }
}

#[derive(Debug, Default)]
struct TreeNode {
    is_dir: bool,
    size_bytes: Option<u64>,
    children: BTreeMap<String, Self>,
}

struct CollectedEntry {
    rel: PathBuf,
    is_dir: bool,
    size_bytes: Option<u64>,
}

struct ThreadEntryBuffer {
    local: Vec<CollectedEntry>,
    shared: Arc<Mutex<Vec<CollectedEntry>>>,
}

impl Drop for ThreadEntryBuffer {
    fn drop(&mut self) {
        if self.local.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.shared.lock() {
            guard.append(&mut self.local);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn list_directory_tree(
    safe_dir: &Path,
    workspace_root: &Path,
    display_root: &str,
    max_depth: usize,
    show_hidden: bool,
    no_ignore: bool,
    max_entries: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String, ToolError> {
    let (entries, was_capped) = collect_entries_parallel(
        safe_dir,
        workspace_root,
        max_depth,
        show_hidden,
        no_ignore,
        cancel,
    )?;

    let mut root = TreeNode {
        is_dir: true,
        size_bytes: None,
        children: BTreeMap::new(),
    };
    for item in entries {
        insert_tree_path(&mut root, &item.rel, item.is_dir, item.size_bytes);
    }

    let header_root = match display_root.trim_end_matches('/') {
        "" if display_root.is_empty() => ".",
        "" => "/",
        other => other,
    };
    let header_prefix = if header_root == "/" {
        "/".to_owned()
    } else {
        format!("{header_root}/")
    };

    if root.children.is_empty() {
        return Ok(format!("{header_prefix} (empty directory)"));
    }

    let mut out = format!("{header_prefix}\n");
    let mut emitted = 0usize;
    let mut omitted = 0usize;
    render_children(&root, 0, max_entries, &mut emitted, &mut omitted, &mut out);

    if omitted > 0 || was_capped {
        let extra = if was_capped { "+" } else { "" };
        let _ = write!(
            out,
            "... ({omitted}{extra} more entries omitted; pass a narrower path or lower max_depth)"
        );
    }

    Ok(out.trim_end().to_owned())
}

fn collect_entries_parallel(
    safe_dir: &Path,
    workspace_root: &Path,
    max_depth: usize,
    show_hidden: bool,
    no_ignore: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(Vec<CollectedEntry>, bool), ToolError> {
    let scanned = Arc::new(AtomicUsize::new(0));
    let hit_scan_cap = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    let shared_entries: Arc<Mutex<Vec<CollectedEntry>>> = Arc::new(Mutex::new(Vec::new()));

    let threads =
        std::thread::available_parallelism().map_or(4, |n| n.get().min(MAX_WALKER_THREADS));
    let walker = build_safe_walker(
        safe_dir,
        workspace_root,
        no_ignore,
        !show_hidden,
        Some(max_depth),
        threads,
    )
    .build_parallel();
    walker.run(|| {
        let safe_dir = safe_dir.to_path_buf();
        let workspace_root = workspace_root.to_path_buf();
        let cancel = cancel.clone();
        let scanned = Arc::clone(&scanned);
        let hit_scan_cap = Arc::clone(&hit_scan_cap);
        let cancelled = Arc::clone(&cancelled);
        let mut buffer = ThreadEntryBuffer {
            local: Vec::new(),
            shared: Arc::clone(&shared_entries),
        };

        Box::new(move |entry_res| {
            if cancel.is_cancelled() {
                cancelled.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            if entry.depth() == 0 {
                return WalkState::Continue;
            }
            let cred_rel = entry
                .path()
                .strip_prefix(&workspace_root)
                .or_else(|_| entry.path().strip_prefix(&safe_dir))
                .unwrap_or_else(|_| entry.path());
            if is_protected_credential_path(cred_rel) {
                return WalkState::Continue;
            }
            if scanned.fetch_add(1, Ordering::Relaxed) >= MAX_SCAN_ENTRIES {
                hit_scan_cap.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            let Ok(rel) = entry.path().strip_prefix(&safe_dir) else {
                return WalkState::Continue;
            };
            let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
            let size_bytes = if is_dir {
                None
            } else {
                entry.metadata().ok().map(|m| m.len())
            };
            buffer.local.push(CollectedEntry {
                rel: rel.to_path_buf(),
                is_dir,
                size_bytes,
            });
            WalkState::Continue
        })
    });

    if cancelled.load(Ordering::Relaxed) {
        return Err(ToolError::Cancelled);
    }

    let entries = shared_entries
        .lock()
        .map_or_else(|_| Vec::new(), |mut guard| std::mem::take(&mut *guard));
    Ok((entries, hit_scan_cap.load(Ordering::Relaxed)))
}

fn insert_tree_path(root: &mut TreeNode, rel: &Path, is_dir: bool, size_bytes: Option<u64>) {
    let parts: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        return;
    }

    let mut cursor = root;
    let last_idx = parts.len() - 1;
    for (idx, part) in parts.into_iter().enumerate() {
        let child = cursor.children.entry(part).or_insert_with(|| TreeNode {
            is_dir: idx < last_idx || is_dir,
            size_bytes: None,
            children: BTreeMap::new(),
        });
        if idx == last_idx {
            child.is_dir = is_dir;
            child.size_bytes = size_bytes;
        }
        cursor = child;
    }
}

fn render_children(
    node: &TreeNode,
    depth: usize,
    max_entries: usize,
    emitted: &mut usize,
    omitted: &mut usize,
    out: &mut String,
) {
    // 目录排在前面，同类内按字典序稳定排序
    let mut ordered: Vec<(&String, &TreeNode)> = node.children.iter().collect();
    ordered.sort_by(|(name_a, node_a), (name_b, node_b)| {
        node_b
            .is_dir
            .cmp(&node_a.is_dir)
            .then_with(|| name_a.cmp(name_b))
    });

    for (name, child) in ordered {
        if *emitted >= max_entries {
            *omitted += count_subtree(child);
            continue;
        }
        *emitted += 1;
        for _ in 0..depth {
            out.push_str("  ");
        }
        if child.is_dir {
            let _ = writeln!(out, "{name}/");
            render_children(child, depth + 1, max_entries, emitted, omitted, out);
        } else if let Some(size) = child.size_bytes {
            let _ = writeln!(out, "{name} ({})", format_compact_bytes(size));
        } else {
            let _ = writeln!(out, "{name}");
        }
    }
}

fn count_subtree(node: &TreeNode) -> usize {
    1 + node.children.values().map(count_subtree).sum::<usize>()
}

fn format_compact_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes < KIB {
        format!("{bytes} B")
    } else if bytes < MIB {
        let whole = bytes / KIB;
        let tenth = ((bytes % KIB) * 10) / KIB;
        format!("{whole}.{tenth} KB")
    } else {
        let whole = bytes / MIB;
        let tenth = ((bytes % MIB) * 10) / MIB;
        format!("{whole}.{tenth} MB")
    }
}
