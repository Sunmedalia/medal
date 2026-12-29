//! `list_dir` 工具：遵循 `.gitignore` 规则以确定性树形结构列举工作区目录，免除 `shell_exec("ls")` 审批开销。

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use async_trait::async_trait;
use ignore::WalkBuilder;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::util::map_sandbox_err;

const DEFAULT_MAX_DEPTH: usize = 2;
const MAX_ALLOWED_DEPTH: usize = 4;
const DEFAULT_MAX_ENTRIES: usize = 200;
const MAX_ALLOWED_ENTRIES: usize = 500;
const MAX_SCAN_ENTRIES: usize = 10_000;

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
        "List files and subdirectories in a workspace directory as a concise tree (respects .gitignore). Prefer this over shell_exec for inspecting directory layout."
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
        let max_entries = args
            .max_entries
            .unwrap_or(DEFAULT_MAX_ENTRIES)
            .clamp(1, MAX_ALLOWED_ENTRIES);
        let display_root = dir_input.to_owned();
        let cancel = ctx.cancel;

        let rendered = tokio::task::spawn_blocking(move || {
            list_directory_tree(
                &safe_dir,
                &display_root,
                max_depth,
                show_hidden,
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

fn list_directory_tree(
    safe_dir: &Path,
    display_root: &str,
    max_depth: usize,
    show_hidden: bool,
    max_entries: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String, ToolError> {
    let mut root = TreeNode {
        is_dir: true,
        size_bytes: None,
        children: BTreeMap::new(),
    };
    let mut scanned = 0usize;
    let mut hit_scan_cap = false;

    let walker = WalkBuilder::new(safe_dir)
        .max_depth(Some(max_depth))
        .hidden(!show_hidden)
        .git_ignore(true)
        .git_global(false)
        .require_git(false)
        .filter_entry(|entry| entry.depth() == 0 || entry.file_name() != ".git")
        .build();

    for entry in walker.flatten() {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        if entry.depth() == 0 {
            continue;
        }
        if scanned >= MAX_SCAN_ENTRIES {
            hit_scan_cap = true;
            break;
        }
        let Ok(rel) = entry.path().strip_prefix(safe_dir) else {
            continue;
        };
        let is_dir = entry.file_type().is_some_and(|ft| ft.is_dir());
        let size_bytes = if is_dir {
            None
        } else {
            entry.metadata().ok().map(|m| m.len())
        };
        insert_tree_path(&mut root, rel, is_dir, size_bytes);
        scanned += 1;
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

    if omitted > 0 || hit_scan_cap {
        let extra = if hit_scan_cap { "+" } else { "" };
        let _ = write!(
            out,
            "... ({omitted}{extra} more entries omitted; pass a narrower path or lower max_depth)"
        );
    }

    Ok(out.trim_end().to_owned())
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
