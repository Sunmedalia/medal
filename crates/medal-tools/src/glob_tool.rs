//! `glob` 工具：遵循 `.gitignore` 规则遍历工作区并按路径 Glob 模式检索文件。

use std::path::Path;

use async_trait::async_trait;
use ignore::WalkBuilder;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::util::{map_sandbox_err, normalize_rel_path, path_glob_match};

const DEFAULT_MAX_RESULTS: usize = 200;

/// `glob` 工具的强类型入参。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GlobArgs {
    /// 路径匹配模式（支持 `**` 跨目录通配、`*` 与 `?`，例如 `"crates/**/*.rs"` 或 `"*.toml"`）。
    pub pattern: String,
    /// 可选搜索基准目录（相对工作区，默认 `"."`）。
    #[serde(default)]
    pub base_dir: Option<String>,
    /// 最多返回匹配文件数（默认 200）。
    #[serde(default)]
    pub max_results: Option<usize>,
}

/// 只读并发文件路径检索工具（`glob`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct GlobTool;

#[async_trait]
impl TypedTool for GlobTool {
    type Args = GlobArgs;

    fn name(&self) -> &'static str {
        "glob"
    }

    fn description(&self) -> &'static str {
        "Find workspace files matching a glob pattern (supports **, *, ?; respects .gitignore)."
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
        if args.pattern.trim().is_empty() {
            return Err(ToolError::InvalidInput {
                message: "pattern must not be empty".to_owned(),
            });
        }

        let base_input = args.base_dir.as_deref().unwrap_or(".");
        let safe_base = ctx
            .sandbox
            .validate_path(Path::new(base_input), PathAccess::Read)
            .map_err(|err| map_sandbox_err(&err))?;

        let limit = args.max_results.unwrap_or(DEFAULT_MAX_RESULTS).max(1);
        let pattern = args.pattern;
        let cancel = ctx.cancel;

        let (matches, total_found) = tokio::task::spawn_blocking(move || {
            let mut results = Vec::new();
            let mut total = 0usize;

            let walker = WalkBuilder::new(&safe_base)
                .hidden(false)
                .git_ignore(true)
                .git_global(false)
                .filter_entry(|entry| entry.file_name() != ".git")
                .build();

            for entry in walker.flatten() {
                if cancel.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                    continue;
                }
                let rel = normalize_rel_path(entry.path(), &safe_base);
                if path_glob_match(&pattern, &rel) {
                    total += 1;
                    results.push(rel);
                }
            }

            results.sort();
            results.truncate(limit);
            Ok((results, total))
        })
        .await
        .map_err(|err| ToolError::Internal {
            message: format!("glob worker panicked: {err}"),
        })??;

        if matches.is_empty() {
            return Ok(ToolOutput::text("no matching files found"));
        }

        let mut out = matches.join("\n");
        if total_found > limit {
            use std::fmt::Write as _;
            let _ = write!(
                out,
                "\n... (showing {limit} of {total_found} matches; refine your pattern)"
            );
        }

        Ok(ToolOutput::text(out))
    }
}
