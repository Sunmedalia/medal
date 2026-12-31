//! `grep` 工具：基于并行目录遍历（`ignore::WalkBuilder::build_parallel`）与预编译 `globset` 在工作区文件中执行正则/字面量代码检索。

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use ignore::WalkState;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use regex::{Regex, RegexBuilder};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::util::{
    CompiledGlob, build_safe_walker, is_likely_binary, is_protected_credential_path,
    map_sandbox_err, normalize_rel_path, truncate_line_chars,
};

const DEFAULT_MAX_MATCHES: usize = 100;
const DEFAULT_MAX_MATCHES_PER_FILE_DIR: usize = 25;
const MAX_CONTEXT_LINES: usize = 10;
const MAX_SEARCHABLE_FILE_BYTES: u64 = 2 * 1024 * 1024;
const BINARY_SNIFF_BYTES: usize = 8 * 1024;
const MAX_LINE_CHARS: usize = 2000;
const MAX_WALKER_THREADS: usize = 8;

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
    /// Regular expression pattern (or literal string when `fixed_strings` is true). Must not be empty.
    pub pattern: String,
    /// Optional target directory or single file inside the workspace (default: ".").
    #[serde(default)]
    pub path: Option<String>,
    /// Optional include glob filter relative to `path` (supports `{a,b}` braces, e.g. `"*.{rs,toml}"` or `"src/**/*.rs"`).
    #[serde(default)]
    pub include: Option<String>,
    /// Optional exclude glob filter relative to `path` (supports `{a,b}` braces, e.g. `"*.lock"` or `"tests/**"`).
    #[serde(default)]
    pub exclude: Option<String>,
    /// Case-insensitive matching (default: false).
    #[serde(default)]
    pub case_insensitive: Option<bool>,
    /// Treat `pattern` as a literal fixed string instead of a regular expression (default: false).
    #[serde(default)]
    pub fixed_strings: Option<bool>,
    /// Enable multiline matching so patterns (e.g. `\\n`, `\\s+`, `(?s)`) can match across line boundaries (default: false).
    #[serde(default)]
    pub multiline: Option<bool>,
    /// Bypass `.gitignore` / `.ignore` rules while still skipping `.git` metadata (default: false).
    #[serde(default)]
    pub no_ignore: Option<bool>,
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
        "Search workspace text files in parallel using a regular expression or fixed string (respects .gitignore by default). Supports multiline matching, no_ignore, context lines (-C/-A/-B), precompiled include/exclude globs, and content/files_with_matches/count output modes."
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
        if args.pattern.is_empty() {
            return Err(ToolError::InvalidInput {
                message: "pattern must not be empty".to_owned(),
            });
        }

        let multiline = args.multiline.unwrap_or(false);
        let raw_pattern = if args.fixed_strings.unwrap_or(false) {
            regex::escape(&args.pattern)
        } else {
            args.pattern.clone()
        };
        let regex = RegexBuilder::new(&raw_pattern)
            .case_insensitive(args.case_insensitive.unwrap_or(false))
            .multi_line(multiline)
            .build()
            .map_err(|err| ToolError::InvalidInput {
                message: format!("invalid regex pattern '{}': {err}", args.pattern),
            })?;

        let include = args
            .include
            .as_deref()
            .map(|f| CompiledGlob::compile_filter(f, "include"))
            .transpose()?;
        let exclude = args
            .exclude
            .as_deref()
            .map(|f| CompiledGlob::compile_filter(f, "exclude"))
            .transpose()?;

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
            include,
            exclude,
            mode: args.output_mode.unwrap_or_default(),
            multiline,
            no_ignore: args.no_ignore.unwrap_or(false),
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

#[derive(Clone)]
struct SearchOptions {
    include: Option<CompiledGlob>,
    exclude: Option<CompiledGlob>,
    mode: GrepOutputMode,
    multiline: bool,
    no_ignore: bool,
    before_ctx: usize,
    after_ctx: usize,
    limit: usize,
    per_file_limit: Option<usize>,
}

impl SearchOptions {
    fn keep_rel(&self, match_rel: &str) -> bool {
        if let Some(inc) = &self.include
            && !inc.is_match(match_rel)
        {
            return false;
        }
        if let Some(exc) = &self.exclude
            && exc.is_match(match_rel)
        {
            return false;
        }
        true
    }
}

struct SearchSummary {
    lines: Vec<String>,
    truncated: bool,
    skipped_oversized: usize,
}

struct FileSearchBatch {
    path: PathBuf,
    rel: String,
    match_count: usize,
    hit_truncated: bool,
    lines: Vec<String>,
}

enum FileReadOutcome {
    Text(String),
    Oversized,
    Skipped,
}

/// 流式嗅探前 8 KiB：若包含 NUL 字节或文件超 2 MiB 直接跳过，避免为二进制/大文件分配整文件内存。
fn read_searchable_file(path: &Path) -> FileReadOutcome {
    let Ok(mut file) = std::fs::File::open(path) else {
        return FileReadOutcome::Skipped;
    };
    let Ok(meta) = file.metadata() else {
        return FileReadOutcome::Skipped;
    };
    if !meta.is_file() {
        return FileReadOutcome::Skipped;
    }
    if meta.len() > MAX_SEARCHABLE_FILE_BYTES {
        return FileReadOutcome::Oversized;
    }

    let mut sniff = [0u8; BINARY_SNIFF_BYTES];
    let mut sniff_len = 0usize;
    while sniff_len < BINARY_SNIFF_BYTES {
        match file.read(&mut sniff[sniff_len..]) {
            Ok(0) => break,
            Ok(n) => sniff_len += n,
            Err(_) => return FileReadOutcome::Skipped,
        }
    }
    if is_likely_binary(&sniff[..sniff_len]) {
        return FileReadOutcome::Skipped;
    }

    let cap = usize::try_from(meta.len())
        .unwrap_or(sniff_len)
        .max(sniff_len)
        .min(usize::try_from(MAX_SEARCHABLE_FILE_BYTES).unwrap_or(sniff_len));
    let mut bytes = Vec::with_capacity(cap);
    bytes.extend_from_slice(&sniff[..sniff_len]);

    let remaining_limit = MAX_SEARCHABLE_FILE_BYTES.saturating_sub(sniff_len as u64);
    let mut bounded = file.take(remaining_limit.saturating_add(1));
    if bounded.read_to_end(&mut bytes).is_err() {
        return FileReadOutcome::Skipped;
    }
    if (bytes.len() as u64) > MAX_SEARCHABLE_FILE_BYTES {
        return FileReadOutcome::Oversized;
    }

    match String::from_utf8(bytes) {
        Ok(s) => FileReadOutcome::Text(s),
        Err(err) => FileReadOutcome::Text(String::from_utf8_lossy(err.as_bytes()).into_owned()),
    }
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

    if safe_target.is_file() {
        return search_single_file_target(safe_target, workspace_root, regex, opts, cancel);
    }

    let effective_per_file = Some(
        opts.per_file_limit
            .unwrap_or(DEFAULT_MAX_MATCHES_PER_FILE_DIR),
    );
    let (collected, hit_limit, skipped_oversized) = walk_and_search_parallel(
        safe_target,
        workspace_root,
        regex,
        opts,
        effective_per_file,
        cancel,
    )?;

    Ok(assemble_parallel_batches(
        collected,
        hit_limit,
        skipped_oversized,
        regex,
        opts,
        effective_per_file,
    ))
}

fn search_single_file_target(
    safe_target: &Path,
    workspace_root: &Path,
    regex: &Regex,
    opts: &SearchOptions,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<SearchSummary, ToolError> {
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let rel = normalize_rel_path(safe_target, workspace_root);
    if !opts.keep_rel(&rel) {
        return Ok(SearchSummary {
            lines: Vec::new(),
            truncated: false,
            skipped_oversized: 0,
        });
    }
    let mut skipped_oversized = 0usize;
    let Some(batch) = search_single_file(
        safe_target,
        &rel,
        regex,
        opts,
        opts.limit,
        opts.per_file_limit,
        &mut skipped_oversized,
    ) else {
        return Ok(SearchSummary {
            lines: Vec::new(),
            truncated: false,
            skipped_oversized,
        });
    };
    Ok(SearchSummary {
        lines: batch.lines,
        truncated: batch.hit_truncated,
        skipped_oversized,
    })
}

fn walk_and_search_parallel(
    safe_target: &Path,
    workspace_root: &Path,
    regex: &Regex,
    opts: &SearchOptions,
    effective_per_file: Option<usize>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(Vec<FileSearchBatch>, bool, usize), ToolError> {
    let found_count = Arc::new(AtomicUsize::new(0));
    let hit_limit = Arc::new(AtomicBool::new(false));
    let cancelled = Arc::new(AtomicBool::new(false));
    let skipped_oversized = Arc::new(AtomicUsize::new(0));
    let batches: Arc<Mutex<Vec<FileSearchBatch>>> = Arc::new(Mutex::new(Vec::new()));

    let threads =
        std::thread::available_parallelism().map_or(4, |n| n.get().min(MAX_WALKER_THREADS));
    let walker = build_safe_walker(
        safe_target,
        workspace_root,
        opts.no_ignore,
        false,
        None,
        threads,
    )
    .build_parallel();
    walker.run(|| {
        let safe_target = safe_target.to_path_buf();
        let workspace_root = workspace_root.to_path_buf();
        let regex = regex.clone();
        let opts = opts.clone();
        let cancel = cancel.clone();
        let found_count = Arc::clone(&found_count);
        let hit_limit = Arc::clone(&hit_limit);
        let cancelled = Arc::clone(&cancelled);
        let skipped_oversized = Arc::clone(&skipped_oversized);
        let batches = Arc::clone(&batches);

        Box::new(move |entry_res| {
            if cancel.is_cancelled() {
                cancelled.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            if found_count.load(Ordering::Relaxed) >= opts.limit {
                hit_limit.store(true, Ordering::Relaxed);
                return WalkState::Quit;
            }
            let Ok(entry) = entry_res else {
                return WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return WalkState::Continue;
            }
            let path = entry.into_path();
            let cred_rel = path
                .strip_prefix(&workspace_root)
                .or_else(|_| path.strip_prefix(&safe_target))
                .unwrap_or(path.as_path());
            if is_protected_credential_path(cred_rel) {
                return WalkState::Continue;
            }
            // include/exclude 相对基准与 glob 对齐（相对搜索根 safe_target），输出路径相对 workspace_root
            let match_rel = normalize_rel_path(&path, &safe_target);
            if !opts.keep_rel(&match_rel) {
                return WalkState::Continue;
            }
            let workspace_rel = normalize_rel_path(&path, &workspace_root);

            let mut local_oversized = 0usize;
            let batch = search_single_file(
                &path,
                &workspace_rel,
                &regex,
                &opts,
                opts.limit,
                effective_per_file,
                &mut local_oversized,
            );
            if local_oversized > 0 {
                skipped_oversized.fetch_add(local_oversized, Ordering::Relaxed);
            }
            if let Some(batch) = batch {
                let added = batch.match_count;
                if let Ok(mut guard) = batches.lock() {
                    guard.push(batch);
                }
                let prev = found_count.fetch_add(added, Ordering::Relaxed);
                if prev.saturating_add(added) >= opts.limit {
                    hit_limit.store(true, Ordering::Relaxed);
                    return WalkState::Quit;
                }
            }
            WalkState::Continue
        })
    });

    if cancelled.load(Ordering::Relaxed) {
        return Err(ToolError::Cancelled);
    }

    let collected = batches
        .lock()
        .map_or_else(|_| Vec::new(), |mut guard| std::mem::take(&mut *guard));
    Ok((
        collected,
        hit_limit.load(Ordering::Relaxed),
        skipped_oversized.load(Ordering::Relaxed),
    ))
}

fn assemble_parallel_batches(
    mut collected: Vec<FileSearchBatch>,
    mut truncated: bool,
    skipped_oversized: usize,
    regex: &Regex,
    opts: &SearchOptions,
    effective_per_file: Option<usize>,
) -> SearchSummary {
    // 按相对路径稳定排序，保证并行检索结果与单线程一致且可复现
    collected.sort_by(|a, b| a.rel.cmp(&b.rel));

    let mut out_lines = Vec::new();
    let mut total_count = 0usize;

    for batch in collected {
        if total_count >= opts.limit {
            truncated = true;
            break;
        }
        let remaining = opts.limit.saturating_sub(total_count);
        if batch.match_count <= remaining {
            total_count += batch.match_count;
            out_lines.extend(batch.lines);
        } else {
            // 仅在并行边界超出的单个文件上按剩余配额精准重裁，确保精确命中 max_matches
            let mut dummy_oversized = 0usize;
            if let Some(trimmed) = search_single_file(
                &batch.path,
                &batch.rel,
                regex,
                opts,
                remaining,
                effective_per_file,
                &mut dummy_oversized,
            ) {
                out_lines.extend(trimmed.lines);
            }
            truncated = true;
            break;
        }
    }

    SearchSummary {
        lines: out_lines,
        truncated,
        skipped_oversized,
    }
}

fn search_single_file(
    file_path: &Path,
    rel: &str,
    regex: &Regex,
    opts: &SearchOptions,
    remaining: usize,
    effective_per_file: Option<usize>,
    skipped_oversized: &mut usize,
) -> Option<FileSearchBatch> {
    if remaining == 0 {
        return None;
    }
    let text = match read_searchable_file(file_path) {
        FileReadOutcome::Text(t) => t,
        FileReadOutcome::Oversized => {
            *skipped_oversized += 1;
            return None;
        }
        FileReadOutcome::Skipped => return None,
    };

    match opts.mode {
        GrepOutputMode::FilesWithMatches => {
            let matched = if opts.multiline {
                regex.is_match(&text)
            } else {
                text.lines().any(|line| regex.is_match(line))
            };
            matched.then(|| FileSearchBatch {
                path: file_path.to_path_buf(),
                rel: rel.to_owned(),
                match_count: 1,
                hit_truncated: false,
                lines: vec![rel.to_owned()],
            })
        }
        GrepOutputMode::Count => {
            let count = if opts.multiline {
                regex.find_iter(&text).count()
            } else {
                text.lines().filter(|line| regex.is_match(line)).count()
            };
            (count > 0).then(|| FileSearchBatch {
                path: file_path.to_path_buf(),
                rel: rel.to_owned(),
                match_count: 1,
                hit_truncated: false,
                lines: vec![format!("{rel}: {count}")],
            })
        }
        GrepOutputMode::Content => {
            let (file_cap, capped_by_per_file) = match effective_per_file {
                Some(cap) if cap < remaining => (cap, true),
                _ => (remaining, false),
            };
            let mut lines = Vec::new();
            let (matched_in_file, file_hit_truncated) = if opts.multiline {
                collect_multiline_content_matches(
                    rel,
                    &text,
                    regex,
                    opts,
                    file_cap,
                    capped_by_per_file,
                    &mut lines,
                )
            } else {
                collect_content_matches(
                    rel,
                    &text,
                    regex,
                    opts,
                    file_cap,
                    capped_by_per_file,
                    &mut lines,
                )
            };
            (matched_in_file > 0).then(|| FileSearchBatch {
                path: file_path.to_path_buf(),
                rel: rel.to_owned(),
                match_count: matched_in_file,
                hit_truncated: !capped_by_per_file && file_hit_truncated,
                lines,
            })
        }
    }
}

fn collect_content_matches(
    rel: &str,
    text: &str,
    regex: &Regex,
    opts: &SearchOptions,
    file_cap: usize,
    capped_by_per_file: bool,
    out: &mut Vec<String>,
) -> (usize, bool) {
    if file_cap == 0 {
        return (0, false);
    }
    // 只缓存尚未输出的前文。第 cap + 1 次命中用于判定截断，仍需补齐上一次命中的后文。
    let mut before = std::collections::VecDeque::with_capacity(opts.before_ctx);
    let mut count = 0;
    let mut truncated = false;
    let mut after = 0;
    let mut last_emitted = None;
    for (idx, line) in text.lines().enumerate() {
        if !truncated && regex.is_match(line) {
            if count < file_cap {
                if last_emitted.is_some_and(|last: usize| last + 1 < idx - before.len())
                    && (opts.before_ctx != 0 || opts.after_ctx != 0)
                {
                    out.push("--".to_owned());
                }
                for (n, context) in before.drain(..) {
                    let text = truncate_line_chars(context, MAX_LINE_CHARS);
                    out.push(format!("{rel}-{}- {text}", n + 1));
                }
                let text = truncate_line_chars(line, MAX_LINE_CHARS);
                out.push(format!("{rel}:{}: {text}", idx + 1));
                last_emitted = Some(idx);
                count += 1;
                after = opts.after_ctx;
                continue;
            }
            truncated = true;
        }
        if after > 0 {
            let text = truncate_line_chars(line, MAX_LINE_CHARS);
            out.push(format!("{rel}-{}- {text}", idx + 1));
            last_emitted = Some(idx);
            after -= 1;
        } else if opts.before_ctx > 0 && count < file_cap {
            if before.len() == opts.before_ctx {
                before.pop_front();
            }
            before.push_back((idx, line));
        }
        if truncated && after == 0 {
            break;
        }
    }
    if capped_by_per_file && truncated {
        out.push(format!(
            "... ({rel}: more matches omitted beyond per-file cap {file_cap})"
        ));
    }
    (count, truncated)
}

fn collect_multiline_content_matches(
    rel: &str,
    text: &str,
    regex: &Regex,
    opts: &SearchOptions,
    file_cap: usize,
    capped_by_per_file: bool,
    out: &mut Vec<String>,
) -> (usize, bool) {
    if file_cap == 0 || text.is_empty() {
        return (0, false);
    }
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return (0, false);
    }
    let mut line_starts = Vec::with_capacity(lines.len());
    line_starts.push(0usize);
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' && idx + 1 < text.len() {
            line_starts.push(idx + 1);
        }
    }

    let mut match_indices = Vec::new();
    let mut match_count = 0usize;
    let mut file_hit_truncated = false;

    for m in regex.find_iter(text) {
        if match_count >= file_cap {
            file_hit_truncated = true;
            break;
        }
        match_count += 1;
        let start_line = line_starts
            .partition_point(|&off| off <= m.start())
            .saturating_sub(1);
        let end_byte = if m.end() > m.start() {
            m.end() - 1
        } else {
            m.start()
        };
        let end_line = line_starts
            .partition_point(|&off| off <= end_byte)
            .saturating_sub(1)
            .min(lines.len().saturating_sub(1));
        for line_idx in start_line..=end_line {
            if match_indices.last().copied() != Some(line_idx) {
                match_indices.push(line_idx);
            }
        }
    }

    if match_indices.is_empty() {
        return (0, false);
    }
    // find_iter 按字节顺序返回不重叠的匹配，跨匹配的同一行已在 push 前去重。

    emit_matched_lines(
        rel,
        &lines,
        &match_indices,
        opts,
        file_cap,
        capped_by_per_file && file_hit_truncated,
        out,
    );
    (match_count, file_hit_truncated)
}

fn emit_matched_lines(
    rel: &str,
    lines: &[&str],
    match_indices: &[usize],
    opts: &SearchOptions,
    file_cap: usize,
    emit_per_file_note: bool,
    out: &mut Vec<String>,
) {
    if match_indices.is_empty() {
        return;
    }

    if opts.before_ctx == 0 && opts.after_ctx == 0 {
        for &idx in match_indices {
            let trimmed = truncate_line_chars(lines[idx], MAX_LINE_CHARS);
            out.push(format!("{rel}:{}: {trimmed}", idx + 1));
        }
    } else {
        // 合并重叠的上下文窗口，避免重复输出同一行
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for &idx in match_indices {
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

    if emit_per_file_note {
        out.push(format!(
            "... ({rel}: more matches omitted beyond per-file cap {file_cap})"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_windows_match_indexed_output() {
        let regex = Regex::new("中").unwrap();
        let text = "a\r\n中\n中\n\n1\n2\n中\n3\n4\n5\n6\n中\n尾";
        let lines: Vec<_> = text.lines().collect();
        let hits = [1, 2, 6, 11];
        for before_ctx in 0..=4 {
            for after_ctx in 0..=4 {
                for cap in 1..=5 {
                    let opts = SearchOptions {
                        include: None,
                        exclude: None,
                        mode: GrepOutputMode::Content,
                        multiline: false,
                        no_ignore: false,
                        before_ctx,
                        after_ctx,
                        limit: 10,
                        per_file_limit: Some(cap),
                    };
                    let mut expected = Vec::new();
                    let mut actual = Vec::new();
                    let count = cap.min(hits.len());
                    emit_matched_lines(
                        "p",
                        &lines,
                        &hits[..count],
                        &opts,
                        cap,
                        cap < hits.len(),
                        &mut expected,
                    );
                    let result =
                        collect_content_matches("p", text, &regex, &opts, cap, true, &mut actual);
                    assert_eq!(result, (count, cap < hits.len()));
                    assert_eq!(
                        actual, expected,
                        "before={before_ctx}, after={after_ctx}, cap={cap}"
                    );
                }
            }
        }
    }
}
