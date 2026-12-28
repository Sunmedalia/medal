//! `write_file` 工具：创建或覆写工作区内的文本文件。

use async_trait::async_trait;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::util::map_sandbox_err;

/// `write_file` 工具的强类型入参。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct WriteFileArgs {
    /// 目标文件路径（位于工作区内）。
    pub path: String,
    /// 要写入的完整 UTF-8 文本内容。
    pub content: String,
    /// 当父目录不存在时是否自动创建（默认 `true`）。
    #[serde(default)]
    pub create_dirs: Option<bool>,
}

/// 串行文件写入工具（`write_file`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteFileTool;

#[async_trait]
impl TypedTool for WriteFileTool {
    type Args = WriteFileArgs;

    fn name(&self) -> &'static str {
        "write_file"
    }

    fn description(&self) -> &'static str {
        "Create or overwrite a UTF-8 text file inside the workspace."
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
        tokio::fs::write(&safe_path, args.content.as_bytes())
            .await
            .map_err(|err| ToolError::ExecutionFailed {
                message: format!("failed to write '{}': {err}", args.path),
            })?;

        Ok(ToolOutput::text(format!(
            "wrote {byte_len} bytes ({line_count} lines) to '{}'",
            args.path
        )))
    }
}
