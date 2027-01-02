//! `glob` 工具：基于并行目录遍历（`ignore::WalkBuilder::build_parallel`）与有界 Top-N 堆按路径 Glob 检索文件（按修改时间降序优先）。

use std::cmp::Ordering as CmpOrdering;
use std::collections::BinaryHeap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use async_trait::async_trait;
use ignore::WalkState;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::util::{
    CompiledGlob, build_safe_walker, is_protected_credential_path, map_sandbox_err,
    normalize_rel_path,
};

const DEFAULT_MAX_RESULTS: usize = 200;
const MAX_RESULTS_CAP: usize = 2_000;
const MAX_SCAN_ENTRIES: usize = 200_000;
const MAX_WALKER_THREADS: usize = 8;

/// Strongly-typed arguments for `glob`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GlobArgs {
    /// Glob pattern relative to `base_dir` (supports `**`, `*`, `?`, and `{a,b}` brace expansion, e.g. `"crates/**/*.{rs,toml}"`).
    pub pattern: String,
    /// Optional search directory inside the workspace (default: "."). Returned paths are always relative to workspace root.
    #[serde(default)]
    pub base_dir: Option<String>,
    /// Maximum number of matching files returned, sorted by most recently modified first (default: 200, max: 2000).
    #[serde(default)]
    pub max_results: Option<usize>,
    /// Bypass `.gitignore` / `.ignore` rules while still skipping `.git` metadata (default: false).
    #[serde(default)]
    pub no_ignore: Option<bool>,
}

/// 只读并发文件路径检索工具（`glob`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct GlobTool;

/// 在最大堆（[`BinaryHeap`]）中将“最旧/最靠后”的候选置于堆顶，以便 $O(\log N)$ 淘汰并始终保留最近修改的 Top-N 文件。
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorstFirstCandidate {
    mtime: Option<SystemTime>,
    path: String,
}

impl Ord for WorstFirstCandidate {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        // mtime 越小越“差”（排堆顶优先淘汰）；mtime 相同则路径字典序越大越“差”
        other
            .mtime
            .cmp(&self.mtime)
            .then_with(|| self.path.cmp(&other.path))
    }
}

impl PartialOrd for WorstFirstCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

fn push_bounded_top_n(
    heap: &mut BinaryHeap<WorstFirstCandidate>,
    candidate: WorstFirstCandidate,
    limit: usize,
) {
    if heap.len() < limit {
        heap.push(candidate);
    } else if let Some(worst) = heap.peek()
        && candidate < *worst
    {
        let _ = heap.pop();
        heap.push(candidate);
    }
}

/// 线程局部收集器：在并行遍历期间零锁维护本地 Top-N 堆，线程结束 Drop 时一次性归并到全局堆。
struct ThreadTopNCollector {
    local: BinaryHeap<WorstFirstCandidate>,
    shared: Arc<Mutex<BinaryHeap<WorstFirstCandidate>>>,
    limit: usize,
}

impl Drop for ThreadTopNCollector {
    fn drop(&mut self) {
        if self.local.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.shared.lock() {
            for item in self.local.drain() {
                push_bounded_top_n(&mut guard, item, self.limit);
            }
        }
    }
}

#[async_trait]
impl TypedTool for GlobTool {
    type Args = GlobArgs;

    fn name(&self) -> &'static str {
        "glob"
    }

    fn description(&self) -> &'static str {
        "Find workspace files in parallel matching a glob pattern (supports **, *, ?, {a,b}; respects .gitignore unless no_ignore=true), retaining and sorting by most recently modified first."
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

        let compiled = CompiledGlob::compile_path_pattern(&args.pattern)?;

        let base_input = args.base_dir.unwrap_or_else(|| ".".to_owned());
        let limit = args
            .max_results
            .unwrap_or(DEFAULT_MAX_RESULTS)
            .clamp(1, MAX_RESULTS_CAP);
        let no_ignore = args.no_ignore.unwrap_or(false);
        let sandbox = Arc::clone(&ctx.sandbox);
        let raw_workspace_root = ctx.workspace_root;
        let cancel = ctx.cancel;

        let (matches, total_found, hit_scan_cap) = tokio::task::spawn_blocking(move || {
            let safe_base = sandbox
                .validate_path(Path::new(&base_input), PathAccess::Read)
                .map_err(|err| map_sandbox_err(&err))?;
            let workspace_root =
                std::fs::canonicalize(&raw_workspace_root).unwrap_or(raw_workspace_root);
            walk_glob_parallel(
                &compiled,
                &safe_base,
                &workspace_root,
                limit,
                no_ignore,
                &cancel,
            )
        })
        .await
        .map_err(|err| ToolError::Internal {
            message: format!("glob worker panicked: {err}"),
        })??;

        Ok(ToolOutput::text(format_glob_output(
            &matches,
            total_found,
            limit,
            hit_scan_cap,
        )))
    }
}

fn format_glob_output(
    matches: &[String],
    total_found: usize,
    limit: usize,
    hit_scan_cap: bool,
) -> String {
    if matches.is_empty() {
        return if hit_scan_cap {
            format!(
                "no matching files found (scan capped at {MAX_SCAN_ENTRIES} entries; refine your pattern or base_dir)"
            )
        } else {
            "no matching files found".to_owned()
        };
    }

    let mut out = matches.join("\n");
    if total_found > limit {
        if hit_scan_cap {
            let _ = write!(
                out,
                "\n... (showing {limit} of {total_found}+ matches; scan capped at {MAX_SCAN_ENTRIES} entries; refine your pattern or base_dir)"
            );
        } else {
            let _ = write!(
                out,
                "\n... (showing {limit} of {total_found} matches; refine your pattern)"
            );
        }
    } else if hit_scan_cap {
        let _ = write!(
            out,
            "\n... (scan capped at {MAX_SCAN_ENTRIES} entries; additional matches may have been omitted; refine your pattern or base_dir)"
        );
    }
    out
}

fn walk_glob_parallel(
    compiled: &CompiledGlob,
    safe_base: &Path,
    workspace_root: &Path,
    limit: usize,
    no_ignore: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(Vec<String>, usize, bool), ToolError> {
    let shared_heap: Arc<Mutex<BinaryHeap<WorstFirstCandidate>>> =
        Arc::new(Mutex::new(BinaryHeap::with_capacity(limit + 1)));
    let total_matches = Arc::new(AtomicUsize::new(0));
    let scanned_entries = Arc::new(AtomicUsize::new(0));
    let scan_capped = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));

    let threads =
        std::thread::available_parallelism().map_or(4, |n| n.get().min(MAX_WALKER_THREADS));
    let walker = build_safe_walker(safe_base, workspace_root, no_ignore, false, None, threads)
        .build_parallel();
    walker.run(|| {
        let compiled = compiled.clone();
        let safe_base = safe_base.to_path_buf();
        let workspace_root = workspace_root.to_path_buf();
        let cancel = cancel.clone();
        let total_matches = Arc::clone(&total_matches);
        let scanned_entries = Arc::clone(&scanned_entries);
        let scan_capped = Arc::clone(&scan_capped);
        let cancelled = Arc::clone(&cancelled);
        let mut collector = ThreadTopNCollector {
            local: BinaryHeap::with_capacity(limit.min(256) + 1),
            shared: Arc::clone(&shared_heap),
            limit,
        };

        Box::new(move |entry_res| {
            if cancel.is_cancelled() {
                cancelled.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            if scanned_entries.fetch_add(1, Ordering::Relaxed) >= MAX_SCAN_ENTRIES {
                scan_capped.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return WalkState::Continue;
            }
            let entry_path = entry.path();
            if entry.depth() == 0 {
                let cred_rel = entry_path
                    .strip_prefix(&workspace_root)
                    .or_else(|_| entry_path.strip_prefix(&safe_base))
                    .unwrap_or(entry_path);
                if is_protected_credential_path(cred_rel) {
                    return WalkState::Continue;
                }
            }
            if compiled.is_match_path(entry_path, &safe_base) {
                total_matches.fetch_add(1, Ordering::Relaxed);
                let mtime = entry.metadata().ok().and_then(|m| m.modified().ok());
                if collector.local.len() >= collector.limit
                    && let Some(worst) = collector.local.peek()
                    && mtime < worst.mtime
                {
                    return WalkState::Continue;
                }
                let workspace_rel = normalize_rel_path(entry_path, &workspace_root);
                push_bounded_top_n(
                    &mut collector.local,
                    WorstFirstCandidate {
                        mtime,
                        path: workspace_rel,
                    },
                    collector.limit,
                );
            }
            WalkState::Continue
        })
    });

    if cancelled.load(Ordering::Relaxed) {
        return Err(ToolError::Cancelled);
    }

    let mut candidates: Vec<WorstFirstCandidate> = shared_heap
        .lock()
        .map_or_else(|_| Vec::new(), |mut guard| guard.drain().collect());
    // 按 mtime 降序优先展示最近活跃源码，同时间按路径字典序稳定打破平局
    candidates.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.path.cmp(&b.path)));
    candidates.truncate(limit);
    let paths: Vec<String> = candidates.into_iter().map(|c| c.path).collect();
    Ok((
        paths,
        total_matches.load(Ordering::Relaxed),
        scan_capped.load(Ordering::Relaxed),
    ))
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use super::*;

    #[test]
    fn bounded_top_n_retains_newest_even_beyond_ten_thousand_matches() {
        let mut heap = BinaryHeap::new();
        let limit = 5;
        let base_time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        // 先灌入 12,000 个较旧文件，再在末尾加入 3 个最新文件
        for i in 0..12_000u64 {
            push_bounded_top_n(
                &mut heap,
                WorstFirstCandidate {
                    mtime: Some(base_time + Duration::from_secs(i)),
                    path: format!("old_{i:05}.rs"),
                },
                limit,
            );
        }
        for i in 1..=3u64 {
            push_bounded_top_n(
                &mut heap,
                WorstFirstCandidate {
                    mtime: Some(base_time + Duration::from_secs(100_000 + i)),
                    path: format!("recent_{i}.rs"),
                },
                limit,
            );
        }

        assert_eq!(heap.len(), limit);
        let mut sorted: Vec<_> = heap.into_iter().collect();
        sorted.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.path.cmp(&b.path)));
        let paths: Vec<&str> = sorted.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![
                "recent_3.rs",
                "recent_2.rs",
                "recent_1.rs",
                "old_11999.rs",
                "old_11998.rs"
            ]
        );
    }

    #[test]
    fn glob_output_always_reports_scan_cap_even_when_empty_or_under_limit() {
        let empty_capped = format_glob_output(&[], 0, 200, true);
        assert!(empty_capped.contains("no matching files found"));
        assert!(empty_capped.contains("scan capped"));

        let empty_uncapped = format_glob_output(&[], 0, 200, false);
        assert_eq!(empty_uncapped, "no matching files found");

        let under_limit_capped = format_glob_output(&["src/lib.rs".to_owned()], 1, 200, true);
        assert!(under_limit_capped.contains("src/lib.rs"));
        assert!(under_limit_capped.contains("scan capped"));

        let over_limit_capped = format_glob_output(&["src/lib.rs".to_owned()], 5, 1, true);
        assert!(over_limit_capped.contains("showing 1 of 5+ matches"));
        assert!(over_limit_capped.contains("scan capped"));
    }
}
