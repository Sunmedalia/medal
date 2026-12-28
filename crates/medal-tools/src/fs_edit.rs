//! `edit_file` 工具：基于精确匹配的安全局部编辑，返回 Unified Diff 确认变更。

use async_trait::async_trait;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;
use similar::TextDiff;

use crate::util::map_sandbox_err;

/// `edit_file` 工具的强类型入参。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct EditFileArgs {
    /// 目标文件路径（位于工作区内）。
    pub path: String,
    /// 待替换的精确原文片段（不得为空；当 `replace_all` 为 `false` 时在文件中必须唯一匹配）。
    pub old_text: String,
    /// 替换后的新文本片段。
    pub new_text: String,
    /// 是否替换文件内的全部匹配项（默认 `false`，要求唯一匹配防止误改）。
    #[serde(default)]
    pub replace_all: Option<bool>,
}

/// 串行局部文本编辑工具（`edit_file`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct EditFileTool;

#[async_trait]
impl TypedTool for EditFileTool {
    type Args = EditFileArgs;

    fn name(&self) -> &'static str {
        "edit_file"
    }

    fn description(&self) -> &'static str {
        "Replace an exact text occurrence in a workspace file and return a unified diff."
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
        if args.old_text.is_empty() {
            return Err(ToolError::InvalidInput {
                message: "old_text must not be empty".to_owned(),
            });
        }

        let safe_path = ctx
            .sandbox
            .validate_path(std::path::Path::new(&args.path), PathAccess::Write)
            .map_err(|err| map_sandbox_err(&err))?;

        let original = tokio::fs::read_to_string(&safe_path).await.map_err(|err| {
            ToolError::ExecutionFailed {
                message: format!("failed to read '{}' for editing: {err}", args.path),
            }
        })?;

        let match_count = original.match_indices(&args.old_text).count();
        if match_count == 0 {
            return Err(ToolError::ExecutionFailed {
                message: format!("old_text was not found in '{}'", args.path),
            });
        }

        let replace_all = args.replace_all.unwrap_or(false);
        if match_count > 1 && !replace_all {
            return Err(ToolError::ExecutionFailed {
                message: format!(
                    "old_text matched {match_count} times in '{}'; provide more surrounding context or set replace_all=true",
                    args.path
                ),
            });
        }

        let updated = if replace_all {
            original.replace(&args.old_text, &args.new_text)
        } else {
            original.replacen(&args.old_text, &args.new_text, 1)
        };

        tokio::fs::write(&safe_path, updated.as_bytes())
            .await
            .map_err(|err| ToolError::ExecutionFailed {
                message: format!("failed to write edited file '{}': {err}", args.path),
            })?;

        let diff = TextDiff::from_lines(&original, &updated)
            .unified_diff()
            .context_radius(3)
            .header(&args.path, &args.path)
            .to_string();

        let replacements = if replace_all { match_count } else { 1 };
        Ok(ToolOutput::text(format!(
            "applied {replacements} edit(s) to '{}':\n{diff}",
            args.path
        )))
    }
}
