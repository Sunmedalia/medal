//! `read_file` 工具：有界流式按行读取工作区内文本文件，防止巨型文件 OOM 并记录读取快照。

use std::fmt::Write as _;
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt as _, BufReader};

use crate::file_tracker::FileReadTracker;
use crate::util::{is_likely_binary, map_sandbox_err, truncate_line_chars};

const DEFAULT_MAX_LINES: usize = 1000;
const MAX_EXPLICIT_LINES: usize = 2000;
const MAX_READ_BYTES: usize = 16 * 1024 * 1024;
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
    /// Maximum number of lines to return (default 1000, cap 2000).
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
        "Read UTF-8 text files with 1-based line numbers, or inspect images (PNG/JPEG/GIF/WebP), PDF documents, and Jupyter notebooks (.ipynb). Supports line ranges for text files and rejects directories (use list_dir for directories)."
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
        let safe_path = ctx
            .sandbox
            .validate_path(std::path::Path::new(&args.path), PathAccess::Read)
            .map_err(|err| map_sandbox_err(&err))?;

        let meta =
            tokio::fs::metadata(&safe_path)
                .await
                .map_err(|err| ToolError::ExecutionFailed {
                    message: format!("failed to read '{}': {err}", args.path),
                })?;
        if meta.is_dir() {
            return Err(ToolError::ExecutionFailed {
                message: format!(
                    "'{}' is a directory; use list_dir to inspect directory contents",
                    args.path
                ),
            });
        }

        // 多模态格式（图片 / PDF / .ipynb）自动走结构化多模态读取通道（仅限普通文件，防止 FIFO 阻塞）
        if meta.is_file()
            && args.start_line.is_none()
            && args.end_line.is_none()
            && let Some(mm_output) =
                crate::multimodal::try_read_multimodal_file(&safe_path, &args.path, meta.len())
                    .await?
        {
            if let Some(tracker) = &self.tracker {
                tracker.record(&safe_path, &meta);
            }
            return Ok(mm_output);
        }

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

        let scanned =
            stream_read_lines(&safe_path, &args.path, start, target_end, &ctx.cancel).await?;

        if let Some(tracker) = &self.tracker {
            tracker.record(&safe_path, &meta);
        }

        if scanned.total_lines == 0 {
            return Ok(ToolOutput::text(format!(
                "{} (empty file, 0 lines)",
                args.path
            )));
        }

        if start > scanned.total_lines {
            return Err(ToolError::ExecutionFailed {
                message: format!(
                    "start_line {start} exceeds file length of {} lines in '{}'",
                    scanned.total_lines, args.path
                ),
            });
        }

        let effective_end = start + scanned.selected.len().saturating_sub(1);
        let crlf_tag = if scanned.has_crlf { ", CRLF" } else { "" };
        let total_desc = if scanned.hit_byte_cap {
            format!(
                ">{} lines ({} bytes total)",
                scanned.total_lines,
                meta.len()
            )
        } else {
            format!("{} lines", scanned.total_lines)
        };

        let mut out = format!(
            "{} (lines {start}-{effective_end} of {total_desc}{crlf_tag}):\n",
            args.path
        );
        for (idx, line) in scanned.selected.iter().enumerate() {
            let line_no = start + idx;
            let _ = writeln!(out, "{line_no:>4} | {line}");
        }

        if scanned.hit_byte_cap || effective_end < scanned.total_lines {
            let remaining = if scanned.hit_byte_cap {
                format!(
                    "... (more lines remain; pass start_line={} to continue)",
                    effective_end + 1
                )
            } else {
                format!(
                    "... ({} more lines; pass start_line={} to continue)",
                    scanned.total_lines - effective_end,
                    effective_end + 1
                )
            };
            let _ = write!(out, "{remaining}");
        }

        Ok(ToolOutput::text(out.trim_end().to_owned()))
    }
}

struct ScannedFile {
    selected: Vec<String>,
    total_lines: usize,
    has_crlf: bool,
    hit_byte_cap: bool,
}

async fn stream_read_lines(
    path: &std::path::Path,
    display_path: &str,
    start: usize,
    target_end: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<ScannedFile, ToolError> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|err| ToolError::ExecutionFailed {
            message: format!("failed to read '{display_path}': {err}"),
        })?;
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
    let mut has_crlf = false;
    let mut hit_byte_cap = false;

    while let Some(line_info) = read_bounded_line(
        &mut reader,
        &mut raw_buf,
        &mut total_bytes,
        display_path,
        cancel,
    )
    .await?
    {
        total_lines += 1;
        if line_info.has_crlf {
            has_crlf = true;
        }

        if total_lines >= start && total_lines <= target_end {
            if line_info.byte_capped {
                selected.push(format_byte_capped_line(&raw_buf, line_info.bytes_read));
            } else {
                let line = String::from_utf8_lossy(&raw_buf);
                selected.push(truncate_line_chars(&line, MAX_LINE_CHARS).into_owned());
            }
        }

        // 超过字节上限且目标行区间已收集完毕时立即停止扫描，避免扫描数百 MB 大文件；
        // 仅在确认尚未到达 EOF 时标记 hit_byte_cap，避免最后一行恰好触达上限时误报。
        if total_bytes >= MAX_READ_BYTES && total_lines >= target_end {
            let remaining_buf =
                reader
                    .fill_buf()
                    .await
                    .map_err(|err| ToolError::ExecutionFailed {
                        message: format!("failed to read '{display_path}': {err}"),
                    })?;
            if !remaining_buf.is_empty() {
                hit_byte_cap = true;
            }
            break;
        }
    }

    Ok(ScannedFile {
        selected,
        total_lines,
        has_crlf,
        hit_byte_cap,
    })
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

        let nl_pos = buf.iter().position(|&b| b == b'\n');
        let consume_len = nl_pos.map_or(buf.len(), |p| p + 1);
        let chunk = &buf[..consume_len];

        if *total_bytes < 8 * 1024 {
            let sniff_len = (8 * 1024 - *total_bytes).min(chunk.len());
            if chunk[..sniff_len].contains(&0) {
                return Err(ToolError::ExecutionFailed {
                    message: format!("'{display_path}' appears to be a binary file"),
                });
            }
        }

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
