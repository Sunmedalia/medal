//! `read_file` 工具：有界流式按行读取工作区内文本文件，防止巨型文件 OOM 并记录读取快照。

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use ring::digest;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt as _, BufReader};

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

        let (safe_path, std_file, meta) =
            open_regular_file(Arc::clone(&ctx.sandbox), args.path.clone()).await?;

        let tokio_file = tokio::fs::File::from_std(std_file);

        // 多模态格式（图片 / PDF / .ipynb）复用已打开普通文件 FD 走结构化多模态通道（无二次 open TOCTOU）
        if args.start_line.is_none()
            && args.end_line.is_none()
            && let Some(kind) = crate::multimodal::classify_multimodal_path(&safe_path)
        {
            let (mm_output, raw_bytes) = crate::multimodal::read_multimodal_from_file(
                kind,
                tokio_file,
                &args.path,
                meta.len(),
            )
            .await?;
            if let Some(tracker) = &self.tracker {
                tracker.record_with_content(&safe_path, &meta, &raw_bytes);
            }
            return Ok(mm_output);
        }

        let scanned = stream_read_lines(
            tokio_file,
            meta.len(),
            &args.path,
            start,
            target_end,
            &ctx.cancel,
        )
        .await?;

        // 越界校验必须在记录 FileReadTracker 之前执行，防止失败调用污染已读快照
        if scanned.total_lines == 0 {
            if args.start_line.is_some_and(|s| s > 1) {
                return Err(ToolError::ExecutionFailed {
                    message: format!(
                        "start_line {start} exceeds file length of 0 lines in '{}'",
                        args.path
                    ),
                });
            }
            if let Some(tracker) = &self.tracker {
                tracker.record_with_hash(&safe_path, &meta, scanned.sha256, scanned.bytes_hashed);
            }
            return Ok(ToolOutput::text(format!(
                "{} (empty file, 0 lines)",
                args.path
            )));
        }

        if start > scanned.total_lines {
            let message = if scanned.stop_reason == ScanStopReason::ByteCap {
                format!(
                    "start_line {start} exceeds the {} MiB scan limit (reached line {}) in '{}'",
                    MAX_READ_BYTES / (1024 * 1024),
                    scanned.total_lines,
                    args.path
                )
            } else {
                format!(
                    "start_line {start} exceeds file length of {} lines in '{}'",
                    scanned.total_lines, args.path
                )
            };
            return Err(ToolError::ExecutionFailed { message });
        }

        if let Some(tracker) = &self.tracker {
            tracker.record_with_hash(&safe_path, &meta, scanned.sha256, scanned.bytes_hashed);
        }

        Ok(ToolOutput::text(format_read_output(
            &args.path,
            start,
            meta.len(),
            &scanned,
        )))
    }
}

async fn open_regular_file(
    sandbox: Arc<dyn medal_core::ExecutionSandbox>,
    open_path: String,
) -> Result<(std::path::PathBuf, std::fs::File, std::fs::Metadata), ToolError> {
    // 仅打开一次文件并直接在已打开 FD 上获取 metadata（fstat），彻底消除 open 前后 TOCTOU
    let (safe_path, std_file, meta) = tokio::task::spawn_blocking(move || {
        let (safe, file) = sandbox
            .open_file_read(Path::new(&open_path))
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
                message: format!(
                    "'{open_path}' is not a regular file (e.g. FIFO, socket, or device)"
                ),
            });
        }
        Ok::<_, ToolError>((safe, file, meta))
    })
    .await
    .map_err(|err| ToolError::Internal {
        message: format!("read_file open task panicked: {err}"),
    })??;
    Ok((safe_path, std_file, meta))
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

async fn stream_read_lines(
    file: tokio::fs::File,
    file_len: u64,
    display_path: &str,
    start: usize,
    target_end: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<ScannedFile, ToolError> {
    let mut reader = BufReader::with_capacity(64 * 1024, file);

    // 仅嗅探首块缓冲，在未分配整文件前即可快速拦截二进制文件
    let sniff = reader
        .fill_buf()
        .await
        .map_err(|err| ToolError::ExecutionFailed {
            message: format!("failed to read '{display_path}': {err}"),
        })?;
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

    while let Some(line_info) = read_bounded_line(
        &mut reader,
        &mut raw_buf,
        &mut total_bytes,
        &mut hasher,
        display_path,
        cancel,
    )
    .await?
    {
        total_lines += 1;
        if line_info.has_crlf {
            has_crlf = true;
        }

        if total_lines >= start && total_lines <= target_end && !hit_response_budget {
            let formatted = if line_info.byte_capped {
                format_byte_capped_line(&raw_buf, line_info.bytes_read)
            } else {
                let line = String::from_utf8_lossy(&raw_buf);
                truncate_line_chars(&line, MAX_LINE_CHARS).into_owned()
            };
            // 至少返回一行确保正向推进，超出 28 KiB 预算则截断并给出续读提示
            let estimated_entry_bytes = formatted.len().saturating_add(12);
            if !selected.is_empty()
                && response_bytes.saturating_add(estimated_entry_bytes)
                    > DEFAULT_RESPONSE_BYTE_BUDGET
            {
                hit_response_budget = true;
            } else {
                response_bytes = response_bytes.saturating_add(estimated_entry_bytes);
                selected.push(formatted);
            }
        }

        // 无论 start_line 多大，累计扫描字节触及 MAX_READ_BYTES 一律立即停止，杜绝绕过字节上限
        if total_bytes >= MAX_READ_BYTES {
            if has_remaining_bytes(&mut reader, display_path).await? {
                stop_reason = ScanStopReason::ByteCap;
            }
            break;
        }

        // 大文件一旦收集完目标行区间（或触及响应预算）即刻停扫，不再为了数行数扫描整文件
        if should_stop_early && (total_lines >= target_end || hit_response_budget) {
            if has_remaining_bytes(&mut reader, display_path).await? {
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

async fn has_remaining_bytes(
    reader: &mut BufReader<tokio::fs::File>,
    display_path: &str,
) -> Result<bool, ToolError> {
    let remaining = reader
        .fill_buf()
        .await
        .map_err(|err| ToolError::ExecutionFailed {
            message: format!("failed to read '{display_path}': {err}"),
        })?;
    Ok(!remaining.is_empty())
}

struct BoundedLine {
    bytes_read: usize,
    has_crlf: bool,
    byte_capped: bool,
}

async fn read_bounded_line(
    reader: &mut BufReader<tokio::fs::File>,
    raw_buf: &mut Vec<u8>,
    total_bytes: &mut usize,
    hasher: &mut digest::Context,
    display_path: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<BoundedLine>, ToolError> {
    raw_buf.clear();
    let mut line_bytes = 0usize;
    let mut byte_capped = false;
    let mut prev_byte: Option<u8> = None;
    let mut has_crlf = false;

    loop {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        if *total_bytes >= MAX_READ_BYTES {
            if line_bytes == 0 {
                return Ok(None);
            }
            byte_capped = true;
            break;
        }

        let buf = reader
            .fill_buf()
            .await
            .map_err(|err| ToolError::ExecutionFailed {
                message: format!("failed to read '{display_path}': {err}"),
            })?;
        if buf.is_empty() {
            if line_bytes == 0 {
                return Ok(None);
            }
            break;
        }

        let max_remaining = MAX_READ_BYTES.saturating_sub(*total_bytes);
        let limited = &buf[..buf.len().min(max_remaining)];
        let nl_pos = limited.iter().position(|&b| b == b'\n');
        let consume_len = nl_pos.map_or(limited.len(), |p| p + 1);
        let chunk = &limited[..consume_len];

        if *total_bytes < 8 * 1024 {
            let sniff_len = (8 * 1024 - *total_bytes).min(chunk.len());
            if chunk[..sniff_len].contains(&0) {
                return Err(ToolError::ExecutionFailed {
                    message: format!("'{display_path}' appears to be a binary file"),
                });
            }
        }

        hasher.update(chunk);

        let content_end = nl_pos.unwrap_or(consume_len);
        if nl_pos.is_some() {
            let before_nl = if content_end > 0 {
                Some(chunk[content_end - 1])
            } else {
                prev_byte
            };
            has_crlf = before_nl == Some(b'\r');
        }
        if content_end > 0 {
            prev_byte = Some(chunk[content_end - 1]);
        }

        let room = MAX_LINE_BUFFER_BYTES.saturating_sub(raw_buf.len());
        let take = content_end.min(room);
        if take > 0 {
            raw_buf.extend_from_slice(&chunk[..take]);
        }
        if content_end > take {
            byte_capped = true;
        }

        line_bytes = line_bytes.saturating_add(consume_len);
        *total_bytes = total_bytes.saturating_add(consume_len);
        reader.consume(consume_len);

        if nl_pos.is_some() {
            break;
        }
    }

    if has_crlf && !byte_capped && raw_buf.ends_with(b"\r") {
        raw_buf.pop();
    }

    Ok(Some(BoundedLine {
        bytes_read: line_bytes,
        has_crlf,
        byte_capped,
    }))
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
