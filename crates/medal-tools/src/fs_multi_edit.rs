//! `multi_edit` 工具：对同一文件在内存中按序验证全部编辑并在全部通过后一次性原子写盘。

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::file_tracker::FileReadTracker;
use crate::fs_edit::{MatchTier, edit_into};
use crate::util::{
    MAX_EDIT_FILE_BYTES, map_sandbox_err, read_regular_file_bounded, with_unified_diff,
};

/// A single replacement step inside [`MultiEditArgs`].
#[derive(Debug, Deserialize, JsonSchema)]
pub struct SingleEdit {
    /// Exact text snippet to find and replace (must be non-empty).
    pub old_text: String,
    /// Replacement text snippet (must differ from `old_text`).
    pub new_text: String,
    /// Replace every occurrence of `old_text` in this step (default: false).
    #[serde(default)]
    pub replace_all: Option<bool>,
}

/// Strongly-typed arguments for `multi_edit`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct MultiEditArgs {
    /// Target file path inside the workspace.
    pub path: String,
    /// Ordered list of edits applied sequentially in memory; atomic all-or-nothing commit.
    pub edits: Vec<SingleEdit>,
}

/// 串行原子多处局部编辑工具（`multi_edit`）。
#[derive(Debug, Clone, Default)]
pub struct MultiEditTool {
    tracker: Option<Arc<FileReadTracker>>,
}

impl MultiEditTool {
    /// 注入会话级 [`FileReadTracker`] 以启用陈旧文件检测与写后快照刷新。
    #[must_use]
    pub fn with_tracker(tracker: Arc<FileReadTracker>) -> Self {
        Self {
            tracker: Some(tracker),
        }
    }
}

#[async_trait]
impl TypedTool for MultiEditTool {
    type Args = MultiEditArgs;

    fn name(&self) -> &'static str {
        "multi_edit"
    }

    fn description(&self) -> &'static str {
        "Apply multiple ordered text replacements to a single workspace file atomically (all-or-nothing) and return one unified diff."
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
        if args.edits.is_empty() {
            return Err(ToolError::InvalidInput {
                message: "edits must contain at least one edit".to_owned(),
            });
        }

        let sandbox = Arc::clone(&ctx.sandbox);
        let req_path = args.path.clone();
        let (safe_path, meta, raw_bytes) = tokio::task::spawn_blocking(move || {
            let write_safe = sandbox
                .validate_path(Path::new(&req_path), PathAccess::Write)
                .map_err(|err| map_sandbox_err(&err))?;
            let (_, file) = sandbox
                .open_file_read(Path::new(&req_path))
                .map_err(|err| map_sandbox_err(&err))?;
            let (meta, bytes) =
                read_regular_file_bounded(file, &req_path, MAX_EDIT_FILE_BYTES, "for editing")?;
            Ok::<_, ToolError>((write_safe, meta, bytes))
        })
        .await
        .map_err(|err| ToolError::Internal {
            message: format!("multi_edit read task panicked: {err}"),
        })??;

        if let Some(tracker) = &self.tracker {
            tracker.check_editable_with_content(&safe_path, &args.path, &meta, &raw_bytes)?;
        }

        let original = String::from_utf8(raw_bytes).map_err(|err| ToolError::ExecutionFailed {
            message: format!("failed to read '{}' as UTF-8 for editing: {err}", args.path),
        })?;

        let mut working = String::new();
        let mut spare = String::new();
        let mut total_replacements = 0usize;
        let mut used_fallback = false;

        for (idx, edit) in args.edits.iter().enumerate() {
            let applied = edit_into(
                if idx == 0 { &original } else { &working },
                &edit.old_text,
                &edit.new_text,
                edit.replace_all.unwrap_or(false),
                &args.path,
                spare,
            )
            .map_err(|err| match err {
                ToolError::InvalidInput { message } => ToolError::InvalidInput {
                    message: format!("edit #{} invalid (no changes written): {message}", idx + 1),
                },
                ToolError::ExecutionFailed { message } => ToolError::ExecutionFailed {
                    message: format!("edit #{} failed (no changes written): {message}", idx + 1),
                },
                other => other,
            })?;

            spare = std::mem::replace(&mut working, applied.updated);
            total_replacements += applied.replacements;
            if applied.tier != MatchTier::Exact {
                used_fallback = true;
            }
        }

        drop(spare);
        let sandbox = Arc::clone(&ctx.sandbox);
        let write_path = args.path.clone();
        let tracker = self.tracker.clone();
        let (written_path, working, original) = tokio::task::spawn_blocking(move || {
            if let Some(tracker) = tracker {
                tracker.capture(
                    &ctx,
                    &safe_path,
                    Some(original.as_bytes()),
                    working.as_bytes(),
                )?;
            }
            sandbox
                .write_file_atomic(Path::new(&write_path), working.as_bytes())
                .map(|path| (path, working, original))
                .map_err(|err| map_sandbox_err(&err))
        })
        .await
        .map_err(|err| ToolError::Internal {
            message: format!("multi_edit write task panicked: {err}"),
        })??;

        if let Some(tracker) = &self.tracker
            && let Ok(new_meta) = tokio::fs::metadata(&written_path).await
        {
            tracker.record_with_content(&written_path, &new_meta, working.as_bytes());
        }

        let fallback_note = if used_fallback {
            " (with line-ending/trailing-whitespace normalization)"
        } else {
            ""
        };
        let summary = format!(
            "applied {} edit step(s) ({total_replacements} replacement(s)) to '{}'{fallback_note}:\n",
            args.edits.len(),
            args.path
        );
        Ok(ToolOutput::text(with_unified_diff(
            summary, &args.path, &original, &working,
        )))
    }
}
