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
        let case_insensitive = args.case_insensitive.unwrap_or(false);
        let fixed_strings = args.fixed_strings.unwrap_or(false);
        let raw_pattern = if fixed_strings {
            regex::escape(&args.pattern)
        } else {
            args.pattern.clone()
        };
        let regex = RegexBuilder::new(&raw_pattern)
            .case_insensitive(case_insensitive)
            .multi_line(multiline)
            .build()
            .map_err(|err| ToolError::InvalidInput {
                message: format!("invalid regex pattern '{}': {err}", args.pattern),
            })?;
        let prefilter = build_whole_file_prefilter(
            &raw_pattern,
            &regex,
            multiline,
            fixed_strings,
            case_insensitive,
        );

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

        let target_input = args.path.unwrap_or_else(|| ".".to_owned());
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
            prefilter,
        };
        let sandbox = Arc::clone(&ctx.sandbox);
        let raw_workspace_root = ctx.workspace_root;
        let cancel = ctx.cancel;

        let summary = tokio::task::spawn_blocking(move || {
            let safe_target = sandbox
                .validate_path(Path::new(&target_input), PathAccess::Read)
                .map_err(|err| map_sandbox_err(&err))?;
            let workspace_root =
                std::fs::canonicalize(&raw_workspace_root).unwrap_or(raw_workspace_root);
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

/// 非多行模式下的整文件快速预筛策略（保证零假阴性：命中后仍执行逐行精确匹配）。
#[derive(Clone)]
enum WholeFilePrefilter {
    /// 无需整文件预筛（多行模式或含 `\A`/`\z`/`(?` 内联标志）。
    None,
    /// 可直接在任意文件（含 LF / CRLF / 孤立 `\r`）上整缓冲运行预筛正则。
    Always(Regex),
    /// 仅当文件不包含 `\r` 字节时使用预筛正则（用于同时含 `$` 与 `.` 的模式，防止 `crlf(true)` 影响孤立 `\r` 上的 `.`）。
    WhenNoCr(Regex),
}

impl WholeFilePrefilter {
    fn might_match(&self, text: &str) -> bool {
        match self {
            Self::None => true,
            Self::Always(re) => re.is_match(text),
            Self::WhenNoCr(re) => text.as_bytes().contains(&b'\r') || re.is_match(text),
        }
    }
}

fn build_whole_file_prefilter(
    raw_pattern: &str,
    compiled: &Regex,
    multiline: bool,
    fixed_strings: bool,
    case_insensitive: bool,
) -> WholeFilePrefilter {
    if multiline {
        return WholeFilePrefilter::None;
    }
    if fixed_strings {
        return WholeFilePrefilter::Always(compiled.clone());
    }
    // 含 `\A`/`\z`（整串锚点）或 `(?`（可能修改 `m`/其他内联标志）时禁用整文件预筛，保证零假阴性。
    if raw_pattern.contains("\\A") || raw_pattern.contains("\\z") || raw_pattern.contains("(?") {
        return WholeFilePrefilter::None;
    }
    let has_caret = raw_pattern.contains('^');
    let has_dollar = raw_pattern.contains('$');
    if !has_caret && !has_dollar {
        return WholeFilePrefilter::Always(compiled.clone());
    }
    if !has_dollar {
        // 仅含 `^`（无 `$`）：`multi_line(true)` 在 LF / CRLF / 孤立 `\r` 下均严格覆盖逐行匹配。
        return RegexBuilder::new(raw_pattern)
            .case_insensitive(case_insensitive)
            .multi_line(true)
            .build()
            .map_or(WholeFilePrefilter::None, WholeFilePrefilter::Always);
    }
    if !raw_pattern.contains('.') {
        // 含 `$` 但不含 `.`：`multi_line(true) + crlf(true)` 在 LF / CRLF / 孤立 `\r` 下均严格覆盖逐行匹配。
        return RegexBuilder::new(raw_pattern)
            .case_insensitive(case_insensitive)
            .multi_line(true)
            .crlf(true)
            .build()
            .map_or(WholeFilePrefilter::None, WholeFilePrefilter::Always);
    }
    // 同时含 `$` 与 `.`：在无 `\r` 的常规 LF 文件上 `multi_line(true)` 严格覆盖；含 `\r` 文件回退逐行精确扫描。
    RegexBuilder::new(raw_pattern)
        .case_insensitive(case_insensitive)
        .multi_line(true)
        .build()
        .map_or(WholeFilePrefilter::None, WholeFilePrefilter::WhenNoCr)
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
    prefilter: WholeFilePrefilter,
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

    fn keep_path(&self, path: &Path, base: &Path) -> bool {
        if let Some(inc) = &self.include
            && !inc.is_match_path(path, base)
        {
            return false;
        }
        if let Some(exc) = &self.exclude
            && exc.is_match_path(path, base)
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

struct ThreadBatchCollector {
    local: Vec<FileSearchBatch>,
    shared: Arc<Mutex<Vec<FileSearchBatch>>>,
}

impl Drop for ThreadBatchCollector {
    fn drop(&mut self) {
        if self.local.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.shared.lock() {
            guard.append(&mut self.local);
        }
    }
}

enum FileReadStatus {
    Ready,
    Oversized,
    Skipped,
}

const DIRECT_READ_THRESHOLD: usize = 64 * 1024;
const SCRATCH_SHRINK_THRESHOLD: usize = 256 * 1024;

/// 线程局部复用读缓冲：<= 64 KiB 文件直接单次 `read` 写入固定页缓冲（零清零、零二次 EOF 系统调用）；
/// > 64 KiB 大文件先嗅探前 8 KiB，遇二进制 NUL 字节立即跳过。
struct ReusableFileBuf {
    small: Box<[u8]>,
    large: Vec<u8>,
    use_small: bool,
    small_len: usize,
}

impl ReusableFileBuf {
    fn new() -> Self {
        Self {
            small: vec![0u8; DIRECT_READ_THRESHOLD].into_boxed_slice(),
            large: Vec::new(),
            use_small: true,
            small_len: 0,
        }
    }

    fn as_bytes(&self) -> &[u8] {
        if self.use_small {
            &self.small[..self.small_len]
        } else {
            &self.large
        }
    }
}

fn read_searchable_file_into(path: &Path, buf: &mut ReusableFileBuf) -> FileReadStatus {
    if buf.large.capacity() > SCRATCH_SHRINK_THRESHOLD {
        buf.large = Vec::new();
    }
    buf.large.clear();
    buf.use_small = true;
    buf.small_len = 0;

    let Ok(mut file) = std::fs::File::open(path) else {
        return FileReadStatus::Skipped;
    };
    let Ok(meta) = file.metadata() else {
        return FileReadStatus::Skipped;
    };
    if !meta.is_file() {
        return FileReadStatus::Skipped;
    }
    let file_len = meta.len();
    if file_len > MAX_SEARCHABLE_FILE_BYTES {
        return FileReadStatus::Oversized;
    }

    if file_len > 0 && file_len <= DIRECT_READ_THRESHOLD as u64 {
        let target = usize::try_from(file_len).unwrap_or(0);
        let mut total = 0usize;
        while total < target {
            match file.read(&mut buf.small[total..target]) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return FileReadStatus::Skipped,
            }
        }
        buf.small_len = total;
        if is_likely_binary(&buf.small[..total]) {
            return FileReadStatus::Skipped;
        }
        return FileReadStatus::Ready;
    }

    let mut sniff_len = 0usize;
    let mut hit_eof = false;
    while sniff_len < BINARY_SNIFF_BYTES {
        match file.read(&mut buf.small[sniff_len..BINARY_SNIFF_BYTES]) {
            Ok(0) => {
                hit_eof = true;
                break;
            }
            Ok(n) => sniff_len += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return FileReadStatus::Skipped,
        }
    }
    if is_likely_binary(&buf.small[..sniff_len]) {
        return FileReadStatus::Skipped;
    }

    if hit_eof {
        buf.small_len = sniff_len;
        return FileReadStatus::Ready;
    }

    let cap = usize::try_from(file_len)
        .unwrap_or(sniff_len)
        .max(sniff_len)
        .min(usize::try_from(MAX_SEARCHABLE_FILE_BYTES).unwrap_or(sniff_len));
    buf.large.reserve(cap);
    buf.large.extend_from_slice(&buf.small[..sniff_len]);
    buf.use_small = false;

    let remaining_limit = MAX_SEARCHABLE_FILE_BYTES.saturating_sub(sniff_len as u64);
    let mut bounded = file.take(remaining_limit.saturating_add(1));
    if bounded.read_to_end(&mut buf.large).is_err() {
        return FileReadStatus::Skipped;
    }
    if (buf.large.len() as u64) > MAX_SEARCHABLE_FILE_BYTES {
        return FileReadStatus::Oversized;
    }

    FileReadStatus::Ready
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
    let mut read_buf = ReusableFileBuf::new();
    let Some(batch) = search_single_file(
        safe_target,
        workspace_root,
        Some(&rel),
        regex,
        opts,
        opts.limit,
        opts.per_file_limit,
        &mut skipped_oversized,
        &mut read_buf,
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
        let mut collector = ThreadBatchCollector {
            local: Vec::new(),
            shared: Arc::clone(&batches),
        };
        let mut read_buf = ReusableFileBuf::new();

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
            let path = entry.path();
            // `filter_entry` 已过滤全部 `depth > 0` 的受保护凭据路径；此处仅兜底 `depth == 0` 单文件根。
            if entry.depth() == 0 {
                let cred_rel = path
                    .strip_prefix(&workspace_root)
                    .or_else(|_| path.strip_prefix(&safe_target))
                    .unwrap_or(path);
                if is_protected_credential_path(cred_rel) {
                    return WalkState::Continue;
                }
            }
            // include/exclude 相对基准与 glob 对齐（相对搜索根 safe_target），零分配跳过不匹配文件
            if !opts.keep_path(path, &safe_target) {
                return WalkState::Continue;
            }

            let mut local_oversized = 0usize;
            let batch = search_single_file(
                path,
                &workspace_root,
                None,
                &regex,
                &opts,
                opts.limit,
                effective_per_file,
                &mut local_oversized,
                &mut read_buf,
            );
            if local_oversized > 0 {
                skipped_oversized.fetch_add(local_oversized, Ordering::Relaxed);
            }
            if let Some(batch) = batch {
                let added = batch.match_count;
                collector.local.push(batch);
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
            let mut trim_buf = ReusableFileBuf::new();
            if let Some(trimmed) = search_single_file(
                &batch.path,
                &batch.path,
                Some(&batch.rel),
                regex,
                opts,
                remaining,
                effective_per_file,
                &mut dummy_oversized,
                &mut trim_buf,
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

#[allow(clippy::too_many_arguments)]
fn search_single_file(
    file_path: &Path,
    workspace_root: &Path,
    precomputed_rel: Option<&str>,
    regex: &Regex,
    opts: &SearchOptions,
    remaining: usize,
    effective_per_file: Option<usize>,
    skipped_oversized: &mut usize,
    read_buf: &mut ReusableFileBuf,
) -> Option<FileSearchBatch> {
    if remaining == 0 {
        return None;
    }
    match read_searchable_file_into(file_path, read_buf) {
        FileReadStatus::Ready => {}
        FileReadStatus::Oversized => {
            *skipped_oversized += 1;
            return None;
        }
        FileReadStatus::Skipped => return None,
    }

    let raw_bytes = read_buf.as_bytes();
    let text_cow = match std::str::from_utf8(raw_bytes) {
        Ok(s) => std::borrow::Cow::Borrowed(s),
        Err(_) => String::from_utf8_lossy(raw_bytes),
    };
    let text = text_cow.as_ref();

    // 零假阴性整文件 SIMD 预筛：对 95%+ 未命中文件避免逐行切分与逐行调用正则引擎，也不分配相对路径。
    if !opts.multiline && !opts.prefilter.might_match(text) {
        return None;
    }

    let resolve_rel = || -> String {
        precomputed_rel.map_or_else(
            || normalize_rel_path(file_path, workspace_root),
            str::to_owned,
        )
    };

    match opts.mode {
        GrepOutputMode::FilesWithMatches => {
            let matched = if opts.multiline {
                regex.is_match(text)
            } else {
                text.lines().any(|line| regex.is_match(line))
            };
            matched.then(|| {
                let rel = resolve_rel();
                FileSearchBatch {
                    path: file_path.to_path_buf(),
                    lines: vec![rel.clone()],
                    rel,
                    match_count: 1,
                    hit_truncated: false,
                }
            })
        }
        GrepOutputMode::Count => {
            let count = if opts.multiline {
                regex.find_iter(text).count()
            } else {
                text.lines().filter(|line| regex.is_match(line)).count()
            };
            (count > 0).then(|| {
                let rel = resolve_rel();
                FileSearchBatch {
                    path: file_path.to_path_buf(),
                    lines: vec![format!("{rel}: {count}")],
                    rel,
                    match_count: 1,
                    hit_truncated: false,
                }
            })
        }
        GrepOutputMode::Content => {
            let (file_cap, capped_by_per_file) = match effective_per_file {
                Some(cap) if cap < remaining => (cap, true),
                _ => (remaining, false),
            };
            let rel = resolve_rel();
            let mut lines = Vec::new();
            let (matched_in_file, file_hit_truncated) = if opts.multiline {
                collect_multiline_content_matches(
                    &rel,
                    text,
                    regex,
                    opts,
                    file_cap,
                    capped_by_per_file,
                    &mut lines,
                )
            } else {
                collect_content_matches(
                    &rel,
                    text,
                    regex,
                    opts,
                    file_cap,
                    capped_by_per_file,
                    &mut lines,
                )
            };
            (matched_in_file > 0).then(|| FileSearchBatch {
                path: file_path.to_path_buf(),
                rel,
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
                        prefilter: WholeFilePrefilter::None,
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

    #[test]
    fn whole_file_prefilter_has_zero_false_negatives_across_eol_and_anchor_variants() {
        let corpora = [
            "alpha\nbeta\ngamma\n",
            "alpha\r\nbeta\r\ngamma\r\n",
            "first\nfoo\rbar\nbaz\r\n\nend",
            "UPPER\r\nlower\r\nMiXeD\n",
            "中文前缀\r\nfoo_bar_baz\n\n",
            "",
            "\n",
            "\r\n",
            "no_trailing_newline",
        ];
        let patterns = [
            ("alpha", false, false),
            ("^beta", false, false),
            ("beta$", false, false),
            ("^beta$", false, false),
            ("^$", false, false),
            ("foo.bar", false, false),
            ("^foo.bar$", false, false),
            ("foo.*baz", false, false),
            ("\\bfoo\\b", false, false),
            ("[^a]+$", false, false),
            ("(?i)mixed", false, false),
            ("(?-m)^beta", false, false),
            ("\\Abeta", false, false),
            ("beta\\z", false, false),
            ("mixed", false, true),
            ("^mixed$", false, true),
            ("foo\rbar", true, false),
            ("UPPER", true, true),
            ("中文", false, false),
            ("^中文前缀$", false, false),
        ];

        for &(pat, fixed, ci) in &patterns {
            let raw = if fixed {
                regex::escape(pat)
            } else {
                pat.to_owned()
            };
            let re = RegexBuilder::new(&raw)
                .case_insensitive(ci)
                .multi_line(false)
                .build()
                .unwrap();
            let prefilter = build_whole_file_prefilter(&raw, &re, false, fixed, ci);
            for corpus in corpora {
                let line_matched = corpus.lines().any(|line| re.is_match(line));
                if line_matched {
                    assert!(
                        prefilter.might_match(corpus),
                        "FALSE NEGATIVE for pat={pat:?} fixed={fixed} ci={ci} on corpus={corpus:?}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    #[ignore = "micro-benchmark for grep/glob/list_dir workspace walk"]
    #[allow(clippy::too_many_lines)]
    async fn bench_grep_glob_list_workspace() {
        use std::time::Instant;

        use medal_core::{
            CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProgressSender, SandboxError,
            ToolContext, TypedTool,
        };
        use medal_protocol::{SessionId, ToolCallId, TurnId};
        use tokio_util::sync::CancellationToken;

        struct BenchSandbox {
            root: PathBuf,
        }

        #[async_trait]
        impl ExecutionSandbox for BenchSandbox {
            fn validate_path(
                &self,
                path: &Path,
                _access: PathAccess,
            ) -> Result<PathBuf, SandboxError> {
                let candidate = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    self.root.join(path)
                };
                std::fs::canonicalize(&candidate).map_err(|err| {
                    SandboxError::PathResolutionFailed {
                        path: candidate,
                        message: err.to_string(),
                    }
                })
            }

            async fn exec(
                &self,
                _spec: CommandSpec,
                _cancel: CancellationToken,
            ) -> Result<CommandOutput, SandboxError> {
                Err(SandboxError::Unsupported {
                    message: "unused".to_owned(),
                })
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let mut body = String::with_capacity(12_000);
        for line_no in 0..200 {
            let _ = writeln!(
                body,
                "pub fn compute_item_{line_no}(input: usize) -> usize {{ input.wrapping_mul(31).wrapping_add({line_no}) }}"
            );
        }
        let body_with_hit = format!("{body}\npub fn unique_needle_target() -> u64 {{ 42 }}\n");

        for crate_idx in 0..20 {
            let crate_dir = root.join(format!("crates/pkg_{crate_idx:02}/src"));
            std::fs::create_dir_all(&crate_dir).unwrap();
            std::fs::write(
                root.join(format!("crates/pkg_{crate_idx:02}/Cargo.toml")),
                format!("[package]\nname = \"pkg_{crate_idx:02}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
            for file_idx in 0..100 {
                let p = crate_dir.join(format!("mod_{file_idx:03}.rs"));
                if crate_idx == 15 && file_idx == 77 {
                    std::fs::write(&p, &body_with_hit).unwrap();
                } else {
                    std::fs::write(&p, &body).unwrap();
                }
            }
        }
        std::fs::write(root.join(".env"), "SECRET=unique_needle_target\n").unwrap();

        let sandbox: Arc<dyn ExecutionSandbox> = Arc::new(BenchSandbox { root: root.clone() });
        let make_ctx = || ToolContext {
            session_id: SessionId::new(),
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("call_bench").unwrap(),
            workspace_root: root.clone(),
            sandbox: Arc::clone(&sandbox),
            cancel: CancellationToken::new(),
            progress: ProgressSender::noop(),
            user_question: None,
        };

        let output_text = |out: &ToolOutput| -> String {
            out.content
                .iter()
                .filter_map(|b| match b {
                    medal_protocol::ToolOutputBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n")
        };

        let median_ms = |mut samples: Vec<f64>| -> f64 {
            samples.sort_by(f64::total_cmp);
            samples[samples.len() / 2]
        };

        let grep = GrepTool;
        let glob = crate::glob_tool::GlobTool;
        let list_dir = crate::fs_list::ListDirTool;

        // Warmup
        let _ = grep
            .execute_typed(
                make_ctx(),
                GrepArgs {
                    pattern: "unique_needle_target".to_owned(),
                    path: None,
                    include: None,
                    exclude: None,
                    case_insensitive: None,
                    fixed_strings: None,
                    multiline: None,
                    no_ignore: None,
                    output_mode: Some(GrepOutputMode::Content),
                    context_lines: None,
                    before_context: None,
                    after_context: None,
                    max_matches: None,
                    max_matches_per_file: None,
                },
            )
            .await
            .unwrap();

        let mut grep_rare_content = Vec::new();
        let mut grep_rare_files = Vec::new();
        let mut grep_miss_regex = Vec::new();
        let mut grep_include_rs = Vec::new();
        let mut glob_rs = Vec::new();
        let mut glob_toml = Vec::new();
        let mut list_d3 = Vec::new();

        for _ in 0..7 {
            let t = Instant::now();
            let out = grep
                .execute_typed(
                    make_ctx(),
                    GrepArgs {
                        pattern: "unique_needle_target".to_owned(),
                        path: None,
                        include: None,
                        exclude: None,
                        case_insensitive: None,
                        fixed_strings: None,
                        multiline: None,
                        no_ignore: None,
                        output_mode: Some(GrepOutputMode::Content),
                        context_lines: None,
                        before_context: None,
                        after_context: None,
                        max_matches: None,
                        max_matches_per_file: None,
                    },
                )
                .await
                .unwrap();
            grep_rare_content.push(t.elapsed().as_secs_f64() * 1000.0);
            assert!(output_text(&out).contains("mod_077.rs"));

            let t = Instant::now();
            let out = grep
                .execute_typed(
                    make_ctx(),
                    GrepArgs {
                        pattern: "unique_needle_target".to_owned(),
                        path: None,
                        include: None,
                        exclude: None,
                        case_insensitive: None,
                        fixed_strings: None,
                        multiline: None,
                        no_ignore: None,
                        output_mode: Some(GrepOutputMode::FilesWithMatches),
                        context_lines: None,
                        before_context: None,
                        after_context: None,
                        max_matches: None,
                        max_matches_per_file: None,
                    },
                )
                .await
                .unwrap();
            grep_rare_files.push(t.elapsed().as_secs_f64() * 1000.0);
            assert!(output_text(&out).contains("mod_077.rs"));

            let t = Instant::now();
            let out = grep
                .execute_typed(
                    make_ctx(),
                    GrepArgs {
                        pattern: "^pub fn nonexistent_[0-9]+\\(".to_owned(),
                        path: None,
                        include: None,
                        exclude: None,
                        case_insensitive: None,
                        fixed_strings: None,
                        multiline: None,
                        no_ignore: None,
                        output_mode: Some(GrepOutputMode::Content),
                        context_lines: None,
                        before_context: None,
                        after_context: None,
                        max_matches: None,
                        max_matches_per_file: None,
                    },
                )
                .await
                .unwrap();
            grep_miss_regex.push(t.elapsed().as_secs_f64() * 1000.0);
            assert!(output_text(&out).contains("no matches"));

            let t = Instant::now();
            let out = grep
                .execute_typed(
                    make_ctx(),
                    GrepArgs {
                        pattern: "unique_needle_target".to_owned(),
                        path: None,
                        include: Some("*.rs".to_owned()),
                        exclude: None,
                        case_insensitive: None,
                        fixed_strings: None,
                        multiline: None,
                        no_ignore: None,
                        output_mode: Some(GrepOutputMode::Content),
                        context_lines: None,
                        before_context: None,
                        after_context: None,
                        max_matches: None,
                        max_matches_per_file: None,
                    },
                )
                .await
                .unwrap();
            grep_include_rs.push(t.elapsed().as_secs_f64() * 1000.0);
            assert!(output_text(&out).contains("mod_077.rs"));

            let t = Instant::now();
            let _ = glob
                .execute_typed(
                    make_ctx(),
                    crate::glob_tool::GlobArgs {
                        pattern: "**/*.rs".to_owned(),
                        base_dir: None,
                        max_results: Some(200),
                        no_ignore: None,
                    },
                )
                .await
                .unwrap();
            glob_rs.push(t.elapsed().as_secs_f64() * 1000.0);

            let t = Instant::now();
            let _ = glob
                .execute_typed(
                    make_ctx(),
                    crate::glob_tool::GlobArgs {
                        pattern: "**/*.toml".to_owned(),
                        base_dir: None,
                        max_results: Some(200),
                        no_ignore: None,
                    },
                )
                .await
                .unwrap();
            glob_toml.push(t.elapsed().as_secs_f64() * 1000.0);

            let t = Instant::now();
            let _ = list_dir
                .execute_typed(
                    make_ctx(),
                    crate::fs_list::ListDirArgs {
                        path: None,
                        max_depth: Some(3),
                        show_hidden: Some(false),
                        no_ignore: None,
                        max_entries: Some(200),
                    },
                )
                .await
                .unwrap();
            list_d3.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        println!(
            "BENCH_TOOLS_WALK grep_rare_content_ms={:.3} grep_rare_files_ms={:.3} grep_miss_regex_ms={:.3} grep_include_rs_ms={:.3} glob_rs_ms={:.3} glob_toml_ms={:.3} list_d3_ms={:.3}",
            median_ms(grep_rare_content),
            median_ms(grep_rare_files),
            median_ms(grep_miss_regex),
            median_ms(grep_include_rs),
            median_ms(glob_rs),
            median_ms(glob_toml),
            median_ms(list_d3),
        );
    }
}
