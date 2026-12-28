//! `read_file` 工具：按行号范围安全读取工作区内文本文件。

use async_trait::async_trait;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::util::{is_likely_binary, map_sandbox_err};

const DEFAULT_MAX_LINES: usize = 400;

/// `read_file` 工具的强类型入参（同时自动生成 JSON Schema）。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadFileArgs {
    /// 目标文件路径（相对工作区或位于工作区内的绝对路径）。
    pub path: String,
    /// 可选起始行号（从 1 开始计数，包含该行）。
    #[serde(default)]
    pub start_line: Option<usize>,
    /// 可选结束行号（从 1 开始计数，包含该行）。
    #[serde(default)]
    pub end_line: Option<usize>,
    /// 单次最多返回行数（默认 400 行，避免一次性读入巨型文件撑爆上下文）。
    #[serde(default)]
    pub max_lines: Option<usize>,
}

/// 只读并发文件读取工具（`read_file`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadFileTool;

#[async_trait]
impl TypedTool for ReadFileTool {
    type Args = ReadFileArgs;

    fn name(&self) -> &'static str {
        "read_file"
    }

    fn description(&self) -> &'static str {
        "Read UTF-8 text file contents with line numbers inside the workspace."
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

        let bytes =
            tokio::fs::read(&safe_path)
                .await
                .map_err(|err| ToolError::ExecutionFailed {
                    message: format!("failed to read '{}': {err}", args.path),
                })?;

        if is_likely_binary(&bytes) {
            return Err(ToolError::ExecutionFailed {
                message: format!("'{}' appears to be a binary file", args.path),
            });
        }

        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();

        if total == 0 {
            return Ok(ToolOutput::text(format!(
                "{} (empty file, 0 lines)",
                args.path
            )));
        }

        let start = args.start_line.unwrap_or(1).max(1);
        if start > total {
            return Err(ToolError::ExecutionFailed {
                message: format!(
                    "start_line {start} exceeds file length of {total} lines in '{}'",
                    args.path
                ),
            });
        }

        let limit = args.max_lines.unwrap_or(DEFAULT_MAX_LINES).max(1);
        let requested_end = args
            .end_line
            .unwrap_or_else(|| start.saturating_add(limit - 1));
        if requested_end < start {
            return Err(ToolError::InvalidInput {
                message: format!("end_line ({requested_end}) must be >= start_line ({start})"),
            });
        }

        let effective_end = requested_end
            .min(start.saturating_add(limit - 1))
            .min(total);

        let mut out = format!(
            "{} (lines {start}-{effective_end} of {total}):\n",
            args.path
        );
        for (idx, line) in lines
            .iter()
            .enumerate()
            .skip(start - 1)
            .take(effective_end - start + 1)
        {
            use std::fmt::Write as _;
            let line_no = idx + 1;
            let _ = writeln!(out, "{line_no:>4} | {line}");
        }

        if effective_end < total {
            use std::fmt::Write as _;
            let _ = write!(
                out,
                "... ({} more lines; pass start_line={} to continue)",
                total - effective_end,
                effective_end + 1
            );
        }

        Ok(ToolOutput::text(out.trim_end().to_owned()))
    }
}
