//! `write_file` 工具：原子创建或覆写工作区内的文本文件，覆写时返回 Unified Diff 摘要。

use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;
use similar::TextDiff;

use crate::file_tracker::FileReadTracker;
use crate::util::{atomic_write_file, is_likely_binary, map_sandbox_err};

const MAX_DIFF_PREVIEW_BYTES: u64 = 1024 * 1024;

/// Strongly-typed arguments for `write_file`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteFileArgs {
    /// Target file path inside the workspace.
    pub path: String,
    /// Full UTF-8 text content to write.
    pub content: String,
    /// Automatically create missing parent directories (default: true).
    #[serde(default)]
    pub create_dirs: Option<bool>,
}

/// 串行文件写入工具（`write_file`）。
#[derive(Debug, Clone, Default)]
pub struct WriteFileTool {
    tracker: Option<Arc<FileReadTracker>>,
}

impl WriteFileTool {
    /// 注入会话级 [`FileReadTracker`] 以启用覆写前陈旧文件检测与写后快照刷新。
    #[must_use]
    pub fn with_tracker(tracker: Arc<FileReadTracker>) -> Self {
        Self {
            tracker: Some(tracker),
        }
    }
}

#[async_trait]
impl TypedTool for WriteFileTool {
    type Args = WriteFileArgs;

    fn name(&self) -> &'static str {
        "write_file"
    }

    fn description(&self) -> &'static str {
        "Create a new UTF-8 text file or overwrite an existing workspace file atomically. Prefer edit_file or multi_edit when modifying existing files."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::MutatingSerial
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::FsWrite
    }

    async fn execute_typed(
        &self,
        ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        let safe_path = ctx
            .sandbox
            .validate_path(std::path::Path::new(&args.path), PathAccess::Write)
            .map_err(|err| map_sandbox_err(&err))?;

        let existing_meta = tokio::fs::metadata(&safe_path).await.ok();
        let mut previous_text: Option<String> = None;

        if let Some(meta) = &existing_meta {
            if meta.is_dir() {
                return Err(ToolError::ExecutionFailed {
                    message: format!("cannot write '{}': target is a directory", args.path),
                });
            }
            if let Some(tracker) = &self.tracker {
                tracker.check_editable(&safe_path, &args.path, meta)?;
            }
            if meta.len() <= MAX_DIFF_PREVIEW_BYTES
                && let Ok(bytes) = tokio::fs::read(&safe_path).await
                && !is_likely_binary(&bytes)
            {
                previous_text = String::from_utf8(bytes).ok();
            }
        }

        if args.create_dirs.unwrap_or(true)
            && let Some(parent) = safe_path.parent()
        {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| ToolError::ExecutionFailed {
                    message: format!(
                        "failed to create parent directory for '{}': {err}",
                        args.path
                    ),
                })?;
        }

        let byte_len = args.content.len();
        let line_count = args.content.lines().count();
        atomic_write_file(&safe_path, args.content.as_bytes(), &args.path).await?;
        if let Some(tracker) = &self.tracker
            && let Ok(new_meta) = tokio::fs::metadata(&safe_path).await
        {
            tracker.record(&safe_path, &new_meta);
        }

        if let Some(old_text) = previous_text {
            if old_text == args.content {
                return Ok(ToolOutput::text(format!(
                    "wrote {byte_len} bytes ({line_count} lines) to '{}' (content unchanged)",
                    args.path
                )));
            }
            let diff = TextDiff::from_lines(&old_text, &args.content)
                .unified_diff()
                .context_radius(3)
                .header(&args.path, &args.path)
                .to_string();
            return Ok(ToolOutput::text(format!(
                "overwrote '{}' ({byte_len} bytes, {line_count} lines):\n{diff}",
                args.path
            )));
        }

        Ok(ToolOutput::text(format!(
            "wrote {byte_len} bytes ({line_count} lines) to '{}'",
            args.path
        )))
    }
}
