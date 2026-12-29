//! `grep` 工具：遵循 `.gitignore` 在工作区文件中执行正则/字面量代码检索，支持上下文行、多输出模式与单文件配额。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use ignore::WalkBuilder;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use regex::{Regex, RegexBuilder};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::util::{
    is_likely_binary, map_sandbox_err, match_include_filter, normalize_rel_path,
    truncate_line_chars,
};

const DEFAULT_MAX_MATCHES: usize = 100;
const DEFAULT_MAX_MATCHES_PER_FILE_DIR: usize = 25;
const MAX_CONTEXT_LINES: usize = 10;
const MAX_SEARCHABLE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_LINE_CHARS: usize = 2000;

/// Output presentation mode for `grep`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GrepOutputMode {
    /// Emit matching lines (with optional context lines) in `path:line: text` format.
    #[default]
    Content,
    /// Emit only deduplicated relative paths of files containing at least one match.
    FilesWithMatches,
    /// Emit per-file match counts (`path: count`).
    Count,
}

/// Strongly-typed arguments for `grep`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GrepArgs {
    /// Regular expression pattern (or literal string when `fixed_strings` is true).
    pub pattern: String,
    /// Optional target directory or single file inside the workspace (default: ".").
    #[serde(default)]
    pub path: Option<String>,
    /// Optional include glob filter (supports `{a,b}` braces, e.g. `"*.{rs,toml}"` or `"crates/**/*.rs"`).
    #[serde(default)]
    pub include: Option<String>,
    /// Optional exclude glob filter (supports `{a,b}` braces, e.g. `"*.lock"` or `"tests/**"`).
    #[serde(default)]
    pub exclude: Option<String>,
    /// Case-insensitive matching (default: false).
    #[serde(default)]
    pub case_insensitive: Option<bool>,
    /// Treat `pattern` as a literal fixed string instead of a regular expression (default: false).
    #[serde(default)]
    pub fixed_strings: Option<bool>,
    /// Output format: `"content"` (default), `"files_with_matches"`, or `"count"`.
    #[serde(default)]
    pub output_mode: Option<GrepOutputMode>,
    /// Number of context lines to include both before and after each match (equivalent to `-C`, max 10).
    #[serde(default)]
    pub context_lines: Option<usize>,
    /// Number of context lines before each match (equivalent to `-B`, overrides `context_lines`, max 10).
    #[serde(default)]
    pub before_context: Option<usize>,
    /// Number of context lines after each match (equivalent to `-A`, overrides `context_lines`, max 10).
    #[serde(default)]
    pub after_context: Option<usize>,
    /// Maximum total matches (or files in `files_with_matches`/`count` mode) to return (default: 100).
    #[serde(default)]
    pub max_matches: Option<usize>,
    /// Maximum matches reported per file in `content` mode (defaults to 25 for directory searches to prevent one file starving others).
    #[serde(default)]
    pub max_matches_per_file: Option<usize>,
}

/// 只读并发正则/字面量代码搜索工具（`grep`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct GrepTool;

#[async_trait]
impl TypedTool for GrepTool {
    type Args = GrepArgs;

    fn name(&self) -> &'static str {
        "grep"
    }

    fn description(&self) -> &'static str {
        "Search workspace text files using a regular expression or fixed string (respects .gitignore). Supports context lines (-C/-A/-B), include/exclude globs, and content/files_with_matches/count output modes."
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
        let raw_pattern = if args.fixed_strings.unwrap_or(false) {
            regex::escape(&args.pattern)
        } else {
            args.pattern.clone()
        };
        let regex = RegexBuilder::new(&raw_pattern)
            .case_insensitive(args.case_insensitive.unwrap_or(false))
            .build()
            .map_err(|err| ToolError::InvalidInput {
                message: format!("invalid regex pattern '{}': {err}", args.pattern),
            })?;

        let target_input = args.path.as_deref().unwrap_or(".");
        let safe_target = ctx
            .sandbox
            .validate_path(Path::new(target_input), PathAccess::Read)
            .map_err(|err| map_sandbox_err(&err))?;

        let workspace_root = std::fs::canonicalize(&ctx.workspace_root)
            .unwrap_or_else(|_| ctx.workspace_root.clone());
        let base_ctx = args.context_lines.unwrap_or(0).min(MAX_CONTEXT_LINES);
        let limit = args.max_matches.unwrap_or(DEFAULT_MAX_MATCHES).max(1);
        let opts = SearchOptions {
            include: args.include,
            exclude: args.exclude,
            mode: args.output_mode.unwrap_or_default(),
            before_ctx: args
                .before_context
                .unwrap_or(base_ctx)
                .min(MAX_CONTEXT_LINES),
            after_ctx: args
                .after_context
                .unwrap_or(base_ctx)
                .min(MAX_CONTEXT_LINES),
            limit,
            per_file_limit: args.max_matches_per_file.map(|n| n.max(1)),
        };
        let cancel = ctx.cancel;

        let summary = tokio::task::spawn_blocking(move || {
            search_path(&safe_target, &workspace_root, &regex, &opts, &cancel)
        })
        .await
        .map_err(|err| ToolError::Internal {
            message: format!("grep worker panicked: {err}"),
        })??;

        if summary.lines.is_empty() {
            let mut msg = "no matches found".to_owned();
            if summary.skipped_oversized > 0 {
                let _ = write!(
                    msg,
                    " (skipped {} file(s) > 2 MiB)",
                    summary.skipped_oversized
                );
            }
            return Ok(ToolOutput::text(msg));
        }

        let mut out = summary.lines.join("\n");
        let mut notes = Vec::new();
        if summary.truncated {
            notes.push(format!("stopped at max_matches={limit}"));
        }
        if summary.skipped_oversized > 0 {
            notes.push(format!(
                "skipped {} file(s) > 2 MiB",
                summary.skipped_oversized
            ));
        }
        if !notes.is_empty() {
            let _ = write!(out, "\n... ({})", notes.join("; "));
        }

        Ok(ToolOutput::text(out))
    }
}

struct SearchOptions {
    include: Option<String>,
    exclude: Option<String>,
    mode: GrepOutputMode,
    before_ctx: usize,
    after_ctx: usize,
    limit: usize,
    per_file_limit: Option<usize>,
}

struct SearchSummary {
    lines: Vec<String>,
    truncated: bool,
    skipped_oversized: usize,
}

fn search_path(
    safe_target: &Path,
    workspace_root: &Path,
    regex: &Regex,
    opts: &SearchOptions,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<SearchSummary, ToolError> {
    if !safe_target.exists() {
        return Err(ToolError::ExecutionFailed {
            message: format!("search path '{}' does not exist", safe_target.display()),
        });
    }

    let is_single_file = safe_target.is_file();
    let files = collect_candidate_files(safe_target, workspace_root, opts, cancel)?;
    let effective_per_file = if is_single_file {
        opts.per_file_limit
    } else {
        Some(
            opts.per_file_limit
                .unwrap_or(DEFAULT_MAX_MATCHES_PER_FILE_DIR),
        )
    };

    let mut out_lines = Vec::new();
    let mut total_count = 0usize;
    let mut truncated = false;
    let mut skipped_oversized = 0usize;

    for (file_path, rel) in files {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        if let Ok(meta) = std::fs::metadata(&file_path)
            && meta.len() > MAX_SEARCHABLE_FILE_BYTES
        {
            skipped_oversized += 1;
            continue;
        }
        let Ok(bytes) = std::fs::read(&file_path) else {
            continue;
        };
        if is_likely_binary(&bytes) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);

        match opts.mode {
            GrepOutputMode::FilesWithMatches => {
                if text.lines().any(|line| regex.is_match(line)) {
                    out_lines.push(rel);
                    total_count += 1;
                    if total_count >= opts.limit {
                        truncated = true;
                        break;
                    }
                }
            }
            GrepOutputMode::Count => {
                let count = text.lines().filter(|line| regex.is_match(line)).count();
                if count > 0 {
                    out_lines.push(format!("{rel}: {count}"));
                    total_count += 1;
                    if total_count >= opts.limit {
                        truncated = true;
                        break;
                    }
                }
            }
            GrepOutputMode::Content => {
                let remaining = opts.limit.saturating_sub(total_count);
                let (file_cap, capped_by_per_file) = match effective_per_file {
                    Some(cap) if cap < remaining => (cap, true),
                    _ => (remaining, false),
                };
                let matched_in_file = collect_content_matches(
                    &rel,
                    &text,
                    regex,
                    opts,
                    file_cap,
                    capped_by_per_file,
                    &mut out_lines,
                );
                total_count += matched_in_file;
                if total_count >= opts.limit {
                    truncated = true;
                    break;
                }
            }
        }
    }

    Ok(SearchSummary {
        lines: out_lines,
        truncated,
        skipped_oversized,
    })
}

fn collect_candidate_files(
    safe_target: &Path,
    workspace_root: &Path,
    opts: &SearchOptions,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Vec<(PathBuf, String)>, ToolError> {
    let mut files = Vec::new();
    let keep = |rel: &str| -> bool {
        if let Some(inc) = opts.include.as_deref()
            && !match_include_filter(inc, rel)
        {
            return false;
        }
        if let Some(exc) = opts.exclude.as_deref()
            && match_include_filter(exc, rel)
        {
            return false;
        }
        true
    };

    if safe_target.is_file() {
        let rel = normalize_rel_path(safe_target, workspace_root);
        if keep(&rel) {
            files.push((safe_target.to_path_buf(), rel));
        }
        return Ok(files);
    }

    let walker = WalkBuilder::new(safe_target)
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
        let path = entry.into_path();
        let rel = normalize_rel_path(&path, workspace_root);
        if keep(&rel) {
            files.push((path, rel));
        }
    }
    files.sort_by(|(_, a), (_, b)| a.cmp(b));
    Ok(files)
}

fn collect_content_matches(
    rel: &str,
    text: &str,
    regex: &Regex,
    opts: &SearchOptions,
    file_cap: usize,
    capped_by_per_file: bool,
    out: &mut Vec<String>,
) -> usize {
    if file_cap == 0 {
        return 0;
    }
    let lines: Vec<&str> = text.lines().collect();
    let mut match_indices = Vec::new();
    let mut file_hit_truncated = false;

    for (idx, line) in lines.iter().enumerate() {
        if regex.is_match(line) {
            if match_indices.len() >= file_cap {
                file_hit_truncated = true;
                break;
            }
            match_indices.push(idx);
        }
    }

    if match_indices.is_empty() {
        return 0;
    }

    if opts.before_ctx == 0 && opts.after_ctx == 0 {
        for &idx in &match_indices {
            let trimmed = truncate_line_chars(lines[idx], MAX_LINE_CHARS);
            out.push(format!("{rel}:{}: {trimmed}", idx + 1));
        }
    } else {
        // 合并重叠的上下文窗口，避免重复输出同一行
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for &idx in &match_indices {
            let start = idx.saturating_sub(opts.before_ctx);
            let end = (idx + opts.after_ctx).min(lines.len().saturating_sub(1));
            if let Some(last) = ranges.last_mut()
                && start <= last.1 + 1
            {
                last.1 = last.1.max(end);
            } else {
                ranges.push((start, end));
            }
        }

        let mut match_cursor = 0usize;
        for (range_idx, (start, end)) in ranges.into_iter().enumerate() {
            if range_idx > 0 {
                out.push("--".to_owned());
            }
            for (line_idx, &line_str) in lines.iter().enumerate().take(end + 1).skip(start) {
                while match_cursor < match_indices.len() && match_indices[match_cursor] < line_idx {
                    match_cursor += 1;
                }
                let is_match = match_indices.get(match_cursor) == Some(&line_idx);
                let sep = if is_match { ':' } else { '-' };
                let trimmed = truncate_line_chars(line_str, MAX_LINE_CHARS);
                out.push(format!("{rel}{sep}{}{sep} {trimmed}", line_idx + 1));
            }
        }
    }

    if file_hit_truncated && capped_by_per_file {
        out.push(format!(
            "... ({rel}: more matches omitted beyond per-file cap {file_cap})"
        ));
    }

    match_indices.len()
}
