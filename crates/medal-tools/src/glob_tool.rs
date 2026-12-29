//! `glob` 工具：遵循 `.gitignore` 规则遍历工作区并按路径 Glob 模式检索文件（按修改时间优先排序）。

use std::fmt::Write as _;
use std::path::Path;
use std::time::SystemTime;

use async_trait::async_trait;
use ignore::WalkBuilder;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::util::{map_sandbox_err, normalize_rel_path, path_glob_match};

const DEFAULT_MAX_RESULTS: usize = 200;
const MAX_COLLECTED_CANDIDATES: usize = 10_000;

/// Strongly-typed arguments for `glob`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GlobArgs {
    /// Glob pattern relative to `base_dir` (supports `**`, `*`, `?`, and `{a,b}` brace expansion, e.g. `"crates/**/*.{rs,toml}"`).
    pub pattern: String,
    /// Optional search directory inside the workspace (default: "."). Returned paths are always relative to workspace root.
    #[serde(default)]
    pub base_dir: Option<String>,
    /// Maximum number of matching files returned, sorted by most recently modified first (default: 200).
    #[serde(default)]
    pub max_results: Option<usize>,
}

/// 只读并发文件路径检索工具（`glob`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct GlobTool;

#[async_trait]
impl TypedTool for GlobTool {
    type Args = GlobArgs;

    fn name(&self) -> &'static str {
        "glob"
    }

    fn description(&self) -> &'static str {
        "Find workspace files matching a glob pattern (supports **, *, ?, {a,b}; respects .gitignore), sorted by most recently modified first."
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
        if args.pattern.trim().is_empty() {
            return Err(ToolError::InvalidInput {
                message: "pattern must not be empty".to_owned(),
            });
        }

        let base_input = args.base_dir.as_deref().unwrap_or(".");
        let safe_base = ctx
            .sandbox
            .validate_path(Path::new(base_input), PathAccess::Read)
            .map_err(|err| map_sandbox_err(&err))?;

        let workspace_root = std::fs::canonicalize(&ctx.workspace_root)
            .unwrap_or_else(|_| ctx.workspace_root.clone());
        let limit = args.max_results.unwrap_or(DEFAULT_MAX_RESULTS).max(1);
        let pattern = args.pattern;
        let cancel = ctx.cancel;

        let (matches, total_found, hit_scan_cap) = tokio::task::spawn_blocking(move || {
            let mut candidates: Vec<(Option<SystemTime>, String)> = Vec::new();
            let mut total = 0usize;
            let mut scan_capped = false;

            let walker = WalkBuilder::new(&safe_base)
                .hidden(false)
                .git_ignore(true)
                .git_global(false)
                .require_git(false)
                .filter_entry(|entry| entry.file_name() != ".git")
                .build();

            for entry in walker.flatten() {
                if cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let match_rel = normalize_rel_path(entry.path(), &safe_base);
                if path_glob_match(&pattern, &match_rel) {
                    total += 1;
                    if candidates.len() < MAX_COLLECTED_CANDIDATES {
                        let mtime = entry.metadata().ok().and_then(|m| m.modified().ok());
                        let workspace_rel = normalize_rel_path(entry.path(), &workspace_root);
                        candidates.push((mtime, workspace_rel));
                    } else {
                        scan_capped = true;
                    }
                }
            }

            // 按 mtime 降序优先展示最近活跃源码，同时间按路径字典序稳定打破平局
            candidates.sort_by(|(t_a, p_a), (t_b, p_b)| t_b.cmp(t_a).then_with(|| p_a.cmp(p_b)));
            candidates.truncate(limit);
            let paths: Vec<String> = candidates.into_iter().map(|(_, p)| p).collect();
            Ok((paths, total, scan_capped))
        })
        .await
        .map_err(|err| ToolError::Internal {
            message: format!("glob worker panicked: {err}"),
        })??;

        if matches.is_empty() {
            return Ok(ToolOutput::text("no matching files found"));
        }

        let mut out = matches.join("\n");
        if total_found > limit {
            let suffix = if hit_scan_cap { "+" } else { "" };
            let _ = write!(
                out,
                "\n... (showing {limit} of {total_found}{suffix} matches; refine your pattern)"
            );
        }

        Ok(ToolOutput::text(out))
    }
}
