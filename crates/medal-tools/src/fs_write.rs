//! `write_file` 工具：原子创建或覆写工作区内的文本文件，覆写时返回 Unified Diff 摘要。

use std::io::Read as _;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::file_tracker::FileReadTracker;
use crate::util::{MAX_EDIT_FILE_BYTES, is_likely_binary, map_sandbox_err, with_unified_diff};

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

enum ExistingTarget {
    Missing,
    Regular {
        meta: std::fs::Metadata,
        bytes: Option<Vec<u8>>,
    },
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
        let create_dirs = args.create_dirs.unwrap_or(true);
        let (safe_path, existing) =
            inspect_existing_target(Arc::clone(&ctx.sandbox), args.path.clone(), create_dirs)
                .await?;

        let mut previous = None;
        if let ExistingTarget::Regular { meta, bytes } = existing {
            if let Some(tracker) = &self.tracker {
                if let Some(ref raw) = bytes {
                    tracker.check_editable_with_content(&safe_path, &args.path, &meta, raw)?;
                } else {
                    tracker.check_editable(&safe_path, &args.path, &meta)?;
                }
            }
            if self.tracker.as_ref().is_some_and(|t| t.history().is_some()) && bytes.is_none() {
                return Err(ToolError::ExecutionFailed {
                    message: "cannot snapshot original file (unreadable or larger than 16 MiB)"
                        .into(),
                });
            }
            previous = bytes;
        }

        let byte_len = args.content.len();
        let line_count = args.content.lines().count();
        let content = args.content;
        let sandbox = Arc::clone(&ctx.sandbox);
        let write_path = args.path.clone();

        let tracker = self.tracker.clone();
        let (written_path, content, previous) = tokio::task::spawn_blocking(move || {
            if let Some(tracker) = tracker {
                tracker.capture(&ctx, &safe_path, previous.as_deref(), content.as_bytes())?;
            }
            sandbox
                .write_file_atomic(Path::new(&write_path), content.as_bytes())
                .map(|path| (path, content, previous))
                .map_err(|err| map_sandbox_err(&err))
        })
        .await
        .map_err(|err| ToolError::Internal {
            message: format!("write_file commit task panicked: {err}"),
        })??;

        if let Some(tracker) = &self.tracker
            && let Ok(new_meta) = tokio::fs::metadata(&written_path).await
        {
            tracker.record_with_content(&written_path, &new_meta, content.as_bytes());
        }

        let previous_text = previous
            .filter(|raw| (raw.len() as u64) <= MAX_DIFF_PREVIEW_BYTES && !is_likely_binary(raw))
            .and_then(|raw| String::from_utf8(raw).ok());
        Ok(ToolOutput::text(format_write_result(
            &args.path,
            &content,
            byte_len,
            line_count,
            previous_text.as_deref(),
        )))
    }
}

async fn inspect_existing_target(
    sandbox: Arc<dyn medal_core::ExecutionSandbox>,
    req_path: String,
    create_dirs: bool,
) -> Result<(std::path::PathBuf, ExistingTarget), ToolError> {
    tokio::task::spawn_blocking(move || {
        let safe = sandbox
            .validate_path(Path::new(&req_path), PathAccess::Write)
            .map_err(|err| map_sandbox_err(&err))?;

        if !create_dirs
            && let Some(parent) = safe.parent()
            && !parent.exists()
        {
            return Err(ToolError::ExecutionFailed {
                message: format!(
                    "parent directory for '{req_path}' does not exist and create_dirs=false"
                ),
            });
        }

        // 尝试通过安全 FD 打开已存在目标，避免 open 前后 metadata TOCTOU
        let target = match sandbox.open_file_read(Path::new(&req_path)) {
            Ok((_, file)) => {
                let meta = file.metadata().map_err(|err| ToolError::ExecutionFailed {
                    message: format!("failed to inspect '{req_path}': {err}"),
                })?;
                if meta.is_dir() {
                    return Err(ToolError::ExecutionFailed {
                        message: format!("cannot write '{req_path}': target is a directory"),
                    });
                }
                if !meta.is_file() {
                    return Err(ToolError::ExecutionFailed {
                        message: format!("cannot write '{req_path}': target is not a regular file"),
                    });
                }
                let bytes = if meta.len() <= MAX_EDIT_FILE_BYTES {
                    let mut buf = Vec::with_capacity(
                        usize::try_from(meta.len()).unwrap_or(0).min(1024 * 1024),
                    );
                    let mut bounded = file.take(MAX_EDIT_FILE_BYTES.saturating_add(1));
                    if bounded.read_to_end(&mut buf).is_ok()
                        && (buf.len() as u64) <= MAX_EDIT_FILE_BYTES
                    {
                        Some(buf)
                    } else {
                        None
                    }
                } else {
                    None
                };
                ExistingTarget::Regular { meta, bytes }
            }
            Err(_) if !safe.exists() => ExistingTarget::Missing,
            Err(err) => return Err(map_sandbox_err(&err)),
        };

        Ok::<_, ToolError>((safe, target))
    })
    .await
    .map_err(|err| ToolError::Internal {
        message: format!("write_file inspect task panicked: {err}"),
    })?
}

fn format_write_result(
    display_path: &str,
    content: &str,
    byte_len: usize,
    line_count: usize,
    previous_text: Option<&str>,
) -> String {
    if let Some(old_text) = previous_text {
        if old_text == content {
            return format!(
                "wrote {byte_len} bytes ({line_count} lines) to '{display_path}' (content unchanged)"
            );
        }
        let summary =
            format!("overwrote '{display_path}' ({byte_len} bytes, {line_count} lines):\n");
        return with_unified_diff(summary, display_path, old_text, content);
    }
    format!("wrote {byte_len} bytes ({line_count} lines) to '{display_path}'")
}
