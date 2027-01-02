//! `read_file` 工具：有界流式按行读取工作区内文本文件，防止巨型文件 OOM 并记录读取快照。

use std::fmt::Write as _;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use ring::digest;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::file_tracker::FileReadTracker;
use crate::util::{is_likely_binary, map_sandbox_err, truncate_line_chars};

const DEFAULT_MAX_LINES: usize = 250;
const MAX_EXPLICIT_LINES: usize = 2000;
const MAX_READ_BYTES: usize = 16 * 1024 * 1024;
/// 小于等于该阈值的文件顺带扫至 EOF，既返回精确总行数又记录全文 SHA-256；
/// 大于该阈值的文件在收集完目标行区间后立即停止扫描，避免读前 50 行也要扫完数 MB。
const FAST_FULL_SCAN_BYTES: u64 = 256 * 1024;
/// 单次 `read_file` 响应正文预算（28 KiB），留出裕量避免常规读取频繁触发 32 KiB 溢写 spill。
const DEFAULT_RESPONSE_BYTE_BUDGET: usize = 28 * 1024;
const MAX_LINE_CHARS: usize = 2000;
// 单行最大缓冲字节数：保证足以容纳至少 MAX_LINE_CHARS 个 4 字节 UTF-8 字符，同时杜绝无换行巨型单行 OOM。
const MAX_LINE_BUFFER_BYTES: usize = MAX_LINE_CHARS * 4 + 16;

/// Strongly-typed arguments for `read_file`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadFileArgs {
    /// File path (relative to workspace root, an absolute workspace path, or an allowed spilled output path).
    pub path: String,
    /// Optional 1-indexed first line to return (inclusive).
    #[serde(default)]
    pub start_line: Option<usize>,
    /// Optional 1-indexed last line to return (inclusive).
    #[serde(default)]
    pub end_line: Option<usize>,
    /// Maximum number of lines to return (default 250, cap 2000).
    #[serde(default)]
    pub max_lines: Option<usize>,
}

/// 只读并发文件读取工具（`read_file`）。
#[derive(Debug, Clone, Default)]
pub struct ReadFileTool {
    tracker: Option<Arc<FileReadTracker>>,
}

impl ReadFileTool {
    /// 注入会话级 [`FileReadTracker`] 以记录文件读取快照。
    #[must_use]
    pub fn with_tracker(tracker: Arc<FileReadTracker>) -> Self {
        Self {
            tracker: Some(tracker),
        }
    }
}

enum ReadBlockingOutcome {
    Text(ToolOutput),
    Multimodal {
        safe_path: PathBuf,
        std_file: std::fs::File,
        meta: std::fs::Metadata,
        kind: crate::multimodal::MultimodalKind,
    },
}

#[async_trait]
impl TypedTool for ReadFileTool {
    type Args = ReadFileArgs;

    fn name(&self) -> &'static str {
        "read_file"
    }

    fn description(&self) -> &'static str {
        "Read UTF-8 text files with 1-based line numbers (default up to 250 lines / 28 KiB per call), or inspect images (PNG/JPEG/GIF/WebP), PDF documents, and Jupyter notebooks (.ipynb). Supports line ranges, truncates overly long single lines, and rejects unsupported binary files, directories (use list_dir), or non-regular files."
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
        let start = args.start_line.unwrap_or(1).max(1);
        let limit = match (args.max_lines, args.end_line) {
            (Some(m), _) => m.clamp(1, MAX_EXPLICIT_LINES),
            (None, Some(_)) => MAX_EXPLICIT_LINES,
            (None, None) => DEFAULT_MAX_LINES,
        };
        let requested_end = args
            .end_line
            .unwrap_or_else(|| start.saturating_add(limit - 1));
        if requested_end < start {
            return Err(ToolError::InvalidInput {
                message: format!("end_line ({requested_end}) must be >= start_line ({start})"),
            });
        }
        let target_end = requested_end.min(start.saturating_add(limit - 1));
        let explicit_start_gt_one = args.start_line.is_some_and(|s| s > 1);
        let allow_multimodal = args.start_line.is_none() && args.end_line.is_none();

        let sandbox = Arc::clone(&ctx.sandbox);
        let tracker = self.tracker.clone();
        let display_path = args.path.clone();
        let cancel = ctx.cancel;

        let params = ReadBlockingParams {
            start,
            target_end,
            explicit_start_gt_one,
            allow_multimodal,
        };
        let outcome = tokio::task::spawn_blocking(move || {
            read_file_blocking(&sandbox, tracker.as_deref(), &display_path, params, &cancel)
        })
        .await
        .map_err(|err| ToolError::Internal {
            message: format!("read_file worker task panicked: {err}"),
        })??;

        match outcome {
            ReadBlockingOutcome::Text(output) => Ok(output),
            ReadBlockingOutcome::Multimodal {
                safe_path,
                std_file,
                meta,
                kind,
            } => {
                let tokio_file = tokio::fs::File::from_std(std_file);
                let (mm_output, raw_bytes) = crate::multimodal::read_multimodal_from_file(
                    kind,
                    tokio_file,
                    &args.path,
                    meta.len(),
                )
                .await?;
                if let Some(tracker) = self.tracker.clone() {
                    let _ = tokio::task::spawn_blocking(move || {
                        tracker.record_with_content(&safe_path, &meta, &raw_bytes);
                    })
                    .await;
                }
                Ok(mm_output)
            }
        }
    }
}

#[derive(Clone, Copy)]
struct ReadBlockingParams {
    start: usize,
    target_end: usize,
    explicit_start_gt_one: bool,
    allow_multimodal: bool,
}

fn read_file_blocking(
    sandbox: &Arc<dyn medal_core::ExecutionSandbox>,
    tracker: Option<&FileReadTracker>,
    display_path: &str,
    params: ReadBlockingParams,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<ReadBlockingOutcome, ToolError> {
    let (safe_path, std_file, meta) = open_regular_file_sync(sandbox, display_path)?;

    // 多模态格式（图片 / PDF / .ipynb）复用已打开普通文件 FD 走结构化多模态通道（无二次 open TOCTOU）
    if params.allow_multimodal
        && let Some(kind) = crate::multimodal::classify_multimodal_path(&safe_path)
    {
        return Ok(ReadBlockingOutcome::Multimodal {
            safe_path,
            std_file,
            meta,
            kind,
        });
    }

    let scanned = stream_read_lines_sync(
        std_file,
        meta.len(),
        display_path,
        params.start,
        params.target_end,
        cancel,
    )?;

    // 越界校验必须在记录 FileReadTracker 之前执行，防止失败调用污染已读快照
    if scanned.total_lines == 0 {
        if params.explicit_start_gt_one {
            return Err(ToolError::ExecutionFailed {
                message: format!(
                    "start_line {} exceeds file length of 0 lines in '{display_path}'",
                    params.start
                ),
            });
        }
        if let Some(tracker) = tracker {
            tracker.record_with_hash(&safe_path, &meta, scanned.sha256, scanned.bytes_hashed);
        }
        return Ok(ReadBlockingOutcome::Text(ToolOutput::text(format!(
            "{display_path} (empty file, 0 lines)"
        ))));
    }

    if params.start > scanned.total_lines {
        let message = if scanned.stop_reason == ScanStopReason::ByteCap {
            format!(
                "start_line {} exceeds the {} MiB scan limit (reached line {}) in '{display_path}'",
                params.start,
                MAX_READ_BYTES / (1024 * 1024),
                scanned.total_lines,
            )
        } else {
            format!(
                "start_line {} exceeds file length of {} lines in '{display_path}'",
                params.start, scanned.total_lines
            )
        };
        return Err(ToolError::ExecutionFailed { message });
    }

    if let Some(tracker) = tracker {
        tracker.record_with_hash(&safe_path, &meta, scanned.sha256, scanned.bytes_hashed);
    }

    Ok(ReadBlockingOutcome::Text(ToolOutput::text(
        format_read_output(display_path, params.start, meta.len(), &scanned),
    )))
}

fn open_regular_file_sync(
    sandbox: &Arc<dyn medal_core::ExecutionSandbox>,
    open_path: &str,
) -> Result<(PathBuf, std::fs::File, std::fs::Metadata), ToolError> {
    // 仅打开一次文件并直接在已打开 FD 上获取 metadata（fstat），彻底消除 open 前后 TOCTOU
    let (safe, file) = sandbox
        .open_file_read(Path::new(open_path))
        .map_err(|err| map_sandbox_err(&err))?;
    let meta = file.metadata().map_err(|err| ToolError::ExecutionFailed {
        message: format!("failed to read '{open_path}': {err}"),
    })?;
    if meta.is_dir() {
        return Err(ToolError::ExecutionFailed {
            message: format!(
                "'{open_path}' is a directory; use list_dir to inspect directory contents"
            ),
        });
    }
    if !meta.is_file() {
        return Err(ToolError::ExecutionFailed {
            message: format!("'{open_path}' is not a regular file (e.g. FIFO, socket, or device)"),
        });
    }
    Ok((safe, file, meta))
}

fn format_read_output(
    display_path: &str,
    start: usize,
    file_len: u64,
    scanned: &ScannedFile,
) -> String {
    let effective_end = start + scanned.selected.len().saturating_sub(1);
    let crlf_tag = if scanned.has_crlf { ", CRLF" } else { "" };
    let incomplete_total = matches!(
        scanned.stop_reason,
        ScanStopReason::ByteCap
            | ScanStopReason::EarlyAtTarget
            | ScanStopReason::ResponseBudgetEarly
    );
    let total_desc = if incomplete_total {
        format!(">{} lines ({file_len} bytes total)", scanned.total_lines)
    } else {
        format!("{} lines", scanned.total_lines)
    };

    let mut out =
        format!("{display_path} (lines {start}-{effective_end} of {total_desc}{crlf_tag}):\n");
    for (idx, line) in scanned.selected.iter().enumerate() {
        let line_no = start + idx;
        let _ = writeln!(out, "{line_no:>4} | {line}");
    }

    match scanned.stop_reason {
        ScanStopReason::ResponseBudget | ScanStopReason::ResponseBudgetEarly => {
            let _ = write!(
                out,
                "... (output truncated at {} KiB response budget; pass start_line={} to continue)",
                DEFAULT_RESPONSE_BYTE_BUDGET / 1024,
                effective_end + 1
            );
        }
        ScanStopReason::ByteCap | ScanStopReason::EarlyAtTarget => {
            let _ = write!(
                out,
                "... (more lines remain; pass start_line={} to continue)",
                effective_end + 1
            );
        }
        ScanStopReason::Complete if effective_end < scanned.total_lines => {
            let _ = write!(
                out,
                "... ({} more lines; pass start_line={} to continue)",
                scanned.total_lines - effective_end,
                effective_end + 1
            );
        }
        ScanStopReason::Complete => {}
    }

    out.trim_end().to_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanStopReason {
    Complete,
    ByteCap,
    EarlyAtTarget,
    ResponseBudget,
    ResponseBudgetEarly,
}

struct ScannedFile {
    selected: Vec<String>,
    total_lines: usize,
    has_crlf: bool,
    stop_reason: ScanStopReason,
    sha256: [u8; 32],
    bytes_hashed: usize,
}

fn push_captured_line(
    raw_buf: &[u8],
    line_bytes: usize,
    byte_capped: bool,
    selected: &mut Vec<String>,
    response_bytes: &mut usize,
    hit_response_budget: &mut bool,
) {
    let formatted = if byte_capped {
        format_byte_capped_line(raw_buf, line_bytes)
    } else {
        let line = String::from_utf8_lossy(raw_buf);
        truncate_line_chars(&line, MAX_LINE_CHARS).into_owned()
    };
    // 至少返回一行确保正向推进，超出 28 KiB 预算则截断并给出续读提示
    let estimated_entry_bytes = formatted.len().saturating_add(12);
    if !selected.is_empty()
        && response_bytes.saturating_add(estimated_entry_bytes) > DEFAULT_RESPONSE_BYTE_BUDGET
    {
        *hit_response_budget = true;
    } else {
        *response_bytes = response_bytes.saturating_add(estimated_entry_bytes);
        selected.push(formatted);
    }
}

fn fill_buf_retry_eintr<'a, R: BufRead>(
    reader: &'a mut R,
    display_path: &str,
) -> Result<&'a [u8], ToolError> {
    loop {
        match reader.fill_buf() {
            Ok(buf) => {
                if buf.is_empty() {
                    return Ok(&[]);
                }
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => {
                return Err(ToolError::ExecutionFailed {
                    message: format!("failed to read '{display_path}': {err}"),
                });
            }
        }
    }
    reader.fill_buf().map_err(|err| ToolError::ExecutionFailed {
        message: format!("failed to read '{display_path}': {err}"),
    })
}

#[allow(clippy::too_many_lines)]
fn stream_read_lines_sync(
    file: std::fs::File,
    file_len: u64,
    display_path: &str,
    start: usize,
    target_end: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<ScannedFile, ToolError> {
    let mut reader = BufReader::with_capacity(64 * 1024, file);

    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }

    // 仅嗅探首块缓冲，在未分配整文件前即可快速拦截二进制文件
    let sniff = fill_buf_retry_eintr(&mut reader, display_path)?;
    if is_likely_binary(sniff) {
        return Err(ToolError::ExecutionFailed {
            message: format!("'{display_path}' appears to be a binary file"),
        });
    }

    let mut selected = Vec::new();
    let mut raw_buf = Vec::with_capacity(256);
    let mut total_lines = 0usize;
    let mut total_bytes = 0usize;
    let mut response_bytes = 0usize;
    let mut has_crlf = false;
    let mut hit_response_budget = false;
    let mut stop_reason = ScanStopReason::Complete;
    let mut hasher = digest::Context::new(&digest::SHA256);
    let should_stop_early = file_len > FAST_FULL_SCAN_BYTES;

    let mut line_bytes = 0usize;
    let mut line_byte_capped = false;
    let mut line_prev_byte: Option<u8> = None;
    let mut line_capturing = false;

    loop {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let buf = fill_buf_retry_eintr(&mut reader, display_path)?;
        if buf.is_empty() {
            if line_bytes > 0 {
                total_lines += 1;
                if line_capturing {
                    push_captured_line(
                        &raw_buf,
                        line_bytes,
                        line_byte_capped,
                        &mut selected,
                        &mut response_bytes,
                        &mut hit_response_budget,
                    );
                }
            }
            break;
        }

        let max_remaining = MAX_READ_BYTES.saturating_sub(total_bytes);
        let limited = &buf[..buf.len().min(max_remaining)];
        let mut pos = 0usize;
        let mut stop_now = false;

        while pos < limited.len() {
            if line_bytes == 0 {
                let next_line_no = total_lines + 1;
                line_capturing =
                    next_line_no >= start && next_line_no <= target_end && !hit_response_budget;
                if line_capturing {
                    raw_buf.clear();
                }
                line_byte_capped = false;
                line_prev_byte = None;
            }

            let slice = &limited[pos..];
            let nl_pos = slice.iter().position(|&b| b == b'\n');
            let consume_len = nl_pos.map_or(slice.len(), |p| p + 1);
            let content_end = nl_pos.unwrap_or(consume_len);

            if line_capturing {
                let room = MAX_LINE_BUFFER_BYTES.saturating_sub(raw_buf.len());
                let take = content_end.min(room);
                if take > 0 {
                    raw_buf.extend_from_slice(&slice[..take]);
                }
                if content_end > take {
                    line_byte_capped = true;
                }
            }

            let line_has_crlf = if nl_pos.is_some() {
                let before_nl = if content_end > 0 {
                    Some(slice[content_end - 1])
                } else {
                    line_prev_byte
                };
                before_nl == Some(b'\r')
            } else {
                false
            };
            if content_end > 0 {
                line_prev_byte = Some(slice[content_end - 1]);
            }

            line_bytes = line_bytes.saturating_add(consume_len);
            pos += consume_len;

            if nl_pos.is_some() {
                if line_has_crlf {
                    has_crlf = true;
                    if line_capturing && !line_byte_capped && raw_buf.ends_with(b"\r") {
                        raw_buf.pop();
                    }
                }
                total_lines += 1;
                if line_capturing {
                    push_captured_line(
                        &raw_buf,
                        line_bytes,
                        line_byte_capped,
                        &mut selected,
                        &mut response_bytes,
                        &mut hit_response_budget,
                    );
                }
                line_bytes = 0;

                if total_bytes.saturating_add(pos) >= MAX_READ_BYTES
                    || (should_stop_early && (total_lines >= target_end || hit_response_budget))
                {
                    stop_now = true;
                    break;
                }
            } else if total_bytes.saturating_add(pos) >= MAX_READ_BYTES {
                // 恰好在行中触及 MAX_READ_BYTES：按截断行落盘并停止扫描
                line_byte_capped = true;
                total_lines += 1;
                if line_capturing {
                    push_captured_line(
                        &raw_buf,
                        line_bytes,
                        line_byte_capped,
                        &mut selected,
                        &mut response_bytes,
                        &mut hit_response_budget,
                    );
                }
                line_bytes = 0;
                stop_now = true;
                break;
            }
        }

        if total_bytes < 8 * 1024 {
            let sniff_len = (8 * 1024 - total_bytes).min(pos);
            if limited[..sniff_len].contains(&0) {
                return Err(ToolError::ExecutionFailed {
                    message: format!("'{display_path}' appears to be a binary file"),
                });
            }
        }

        hasher.update(&limited[..pos]);
        total_bytes = total_bytes.saturating_add(pos);
        reader.consume(pos);

        if stop_now {
            if total_bytes >= MAX_READ_BYTES {
                if has_remaining_bytes_sync(&mut reader, display_path)? {
                    stop_reason = ScanStopReason::ByteCap;
                }
            } else if should_stop_early
                && (total_lines >= target_end || hit_response_budget)
                && has_remaining_bytes_sync(&mut reader, display_path)?
            {
                stop_reason = if hit_response_budget {
                    ScanStopReason::ResponseBudgetEarly
                } else {
                    ScanStopReason::EarlyAtTarget
                };
            }
            break;
        }
    }

    if stop_reason == ScanStopReason::Complete && hit_response_budget {
        stop_reason = ScanStopReason::ResponseBudget;
    }

    let final_digest = hasher.finish();
    let mut sha256 = [0u8; 32];
    sha256.copy_from_slice(final_digest.as_ref());

    Ok(ScannedFile {
        selected,
        total_lines,
        has_crlf,
        stop_reason,
        sha256,
        bytes_hashed: total_bytes,
    })
}

fn has_remaining_bytes_sync(
    reader: &mut BufReader<std::fs::File>,
    display_path: &str,
) -> Result<bool, ToolError> {
    let remaining = fill_buf_retry_eintr(reader, display_path)?;
    Ok(!remaining.is_empty())
}

fn format_byte_capped_line(raw_buf: &[u8], total_line_bytes: usize) -> String {
    let valid_end = trim_incomplete_utf8_len(raw_buf);
    let text = String::from_utf8_lossy(&raw_buf[..valid_end]);
    let byte_end = text
        .char_indices()
        .nth(MAX_LINE_CHARS)
        .map_or(text.len(), |(idx, _)| idx);
    format!(
        "{}... [line truncated: {total_line_bytes} bytes]",
        &text[..byte_end]
    )
}

fn trim_incomplete_utf8_len(buf: &[u8]) -> usize {
    if buf.is_empty() {
        return 0;
    }
    let mut start = buf.len() - 1;
    let mut cont = 0usize;
    while cont < 3 && start > 0 && (buf[start] & 0xC0) == 0x80 {
        start -= 1;
        cont += 1;
    }
    if let Err(err) = std::str::from_utf8(&buf[start..])
        && err.error_len().is_none()
    {
        return start;
    }
    buf.len()
}

#[cfg(test)]
mod perf_tests {
    use std::io::{self, BufRead, Read};
    use std::path::PathBuf;
    use std::time::Instant;

    use medal_core::{
        CommandOutput, CommandSpec, ExecutionSandbox, PathAccess, ProgressSender, SandboxError,
        ToolContext, TypedTool,
    };
    use medal_protocol::{SessionId, ToolCallId, TurnId};
    use tokio_util::sync::CancellationToken;

    use super::*;

    #[test]
    fn fill_buf_retry_eintr_retries_interrupted_reads_without_failing() {
        struct FlakyReader<'a> {
            remaining_eintr: usize,
            data: &'a [u8],
            pos: usize,
        }

        impl Read for FlakyReader<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.remaining_eintr > 0 {
                    self.remaining_eintr -= 1;
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR"));
                }
                let avail = &self.data[self.pos..];
                let n = avail.len().min(buf.len());
                buf[..n].copy_from_slice(&avail[..n]);
                self.pos += n;
                Ok(n)
            }
        }

        impl BufRead for FlakyReader<'_> {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if self.remaining_eintr > 0 {
                    self.remaining_eintr -= 1;
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR"));
                }
                Ok(&self.data[self.pos..])
            }

            fn consume(&mut self, amt: usize) {
                self.pos = self.pos.saturating_add(amt).min(self.data.len());
            }
        }

        let mut reader = FlakyReader {
            remaining_eintr: 3,
            data: b"hello\nworld\n",
            pos: 0,
        };
        let chunk = fill_buf_retry_eintr(&mut reader, "test.txt").unwrap();
        assert_eq!(chunk, b"hello\nworld\n");
        let len = chunk.len();
        reader.consume(len);
        assert_eq!(fill_buf_retry_eintr(&mut reader, "test.txt").unwrap(), b"");
    }

    struct ReadBenchSandbox {
        root: PathBuf,
    }

    #[async_trait]
    impl ExecutionSandbox for ReadBenchSandbox {
        fn validate_path(&self, path: &Path, _access: PathAccess) -> Result<PathBuf, SandboxError> {
            let candidate = if path.is_absolute() {
                path.to_path_buf()
            } else {
                self.root.join(path)
            };
            std::fs::canonicalize(&candidate).map_err(|err| SandboxError::PathResolutionFailed {
                path: candidate,
                message: err.to_string(),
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

    #[tokio::test]
    #[ignore = "micro-benchmark for read_file small and large files"]
    async fn bench_read_file_small_and_large() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();

        let mut small = String::with_capacity(12_000);
        for i in 0..200 {
            let _ = writeln!(
                small,
                "let value_{i:04} = compute_something({i}, \"payload_data_segment\");"
            );
        }
        std::fs::write(root.join("small.rs"), &small).unwrap();

        let mut large = String::with_capacity(5_500_000);
        for i in 0..75_000 {
            let _ = writeln!(
                large,
                "let line_{i:06} = some_representative_source_line({i}, \"abcdef0123456789\");"
            );
        }
        std::fs::write(root.join("large.rs"), &large).unwrap();

        let sandbox: Arc<dyn ExecutionSandbox> = Arc::new(ReadBenchSandbox { root: root.clone() });
        let tracker = Arc::new(FileReadTracker::new());
        let tool = ReadFileTool::with_tracker(tracker);
        let make_ctx = || ToolContext {
            session_id: SessionId::new(),
            turn_id: TurnId::new(),
            call_id: ToolCallId::new("call_read").unwrap(),
            workspace_root: root.clone(),
            sandbox: Arc::clone(&sandbox),
            cancel: CancellationToken::new(),
            progress: ProgressSender::noop(),
            user_question: None,
        };

        let median_ms = |mut samples: Vec<f64>| -> f64 {
            samples.sort_by(f64::total_cmp);
            samples[samples.len() / 2]
        };

        let mut small_200 = Vec::new();
        let mut large_head_50 = Vec::new();
        let mut large_mid_50 = Vec::new();

        for _ in 0..7 {
            let t = Instant::now();
            for _ in 0..200 {
                let out = tool
                    .execute_typed(
                        make_ctx(),
                        ReadFileArgs {
                            path: "small.rs".to_owned(),
                            start_line: Some(1),
                            end_line: None,
                            max_lines: Some(250),
                        },
                    )
                    .await
                    .unwrap();
                assert_ne!(out.content, [] as [medal_protocol::ToolOutputBlock; 0]);
            }
            small_200.push(t.elapsed().as_secs_f64() * 1000.0);

            let t = Instant::now();
            for _ in 0..50 {
                let out = tool
                    .execute_typed(
                        make_ctx(),
                        ReadFileArgs {
                            path: "large.rs".to_owned(),
                            start_line: Some(1),
                            end_line: None,
                            max_lines: Some(250),
                        },
                    )
                    .await
                    .unwrap();
                assert_ne!(out.content, [] as [medal_protocol::ToolOutputBlock; 0]);
            }
            large_head_50.push(t.elapsed().as_secs_f64() * 1000.0);

            let t = Instant::now();
            for _ in 0..50 {
                let out = tool
                    .execute_typed(
                        make_ctx(),
                        ReadFileArgs {
                            path: "large.rs".to_owned(),
                            start_line: Some(20_000),
                            end_line: None,
                            max_lines: Some(250),
                        },
                    )
                    .await
                    .unwrap();
                assert_ne!(out.content, [] as [medal_protocol::ToolOutputBlock; 0]);
            }
            large_mid_50.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        println!(
            "BENCH_READ_FILE small_200x_ms={:.3} large_head_50x_ms={:.3} large_mid20k_50x_ms={:.3}",
            median_ms(small_200),
            median_ms(large_head_50),
            median_ms(large_mid_50),
        );
    }
}
