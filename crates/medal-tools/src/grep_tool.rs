//! `grep` 工具：遵循 `.gitignore` 在工作区文件中执行正则表达式文本检索。

use std::path::Path;

use async_trait::async_trait;
use ignore::WalkBuilder;
use medal_core::{PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use regex::RegexBuilder;
use schemars::JsonSchema;
use serde::Deserialize;

use crate::util::{is_likely_binary, map_sandbox_err, match_include_filter, normalize_rel_path};

const DEFAULT_MAX_MATCHES: usize = 100;
const MAX_SEARCHABLE_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// `grep` 工具的强类型入参。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct GrepArgs {
    /// 正则表达式匹配模式。
    pub pattern: String,
    /// 可选目标目录或单文件路径（默认工作区根目录 `"."`）。
    #[serde(default)]
    pub path: Option<String>,
    /// 可选文件过滤 Glob（例如 `"*.rs"` 或 `"crates/**/*.toml"`）。
    #[serde(default)]
    pub include: Option<String>,
    /// 是否忽略大小写（默认 `false`）。
    #[serde(default)]
    pub case_insensitive: Option<bool>,
    /// 最多返回匹配行数（默认 100）。
    #[serde(default)]
    pub max_matches: Option<usize>,
}

/// 只读并发正则代码搜索工具（`grep`）。
#[derive(Debug, Clone, Copy, Default)]
pub struct GrepTool;

#[async_trait]
impl TypedTool for GrepTool {
    type Args = GrepArgs;

    fn name(&self) -> &'static str {
        "grep"
    }

    fn description(&self) -> &'static str {
        "Search workspace text files with a regular expression (respects .gitignore)."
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
        let regex = RegexBuilder::new(&args.pattern)
            .case_insensitive(args.case_insensitive.unwrap_or(false))
            .build()
            .map_err(|err| ToolError::InvalidInput {
                message: format!("invalid regex pattern '{}': {err}", args.pattern),
            })?;

        let target_input = args.path.as_deref().unwrap_or(".");
        let safe_target = ctx
            .sandbox
            .validate_path(Path::new(target_input), PathAccess::Read)
            .map_err(|err| map_sandbox_err(&err))?;

        let limit = args.max_matches.unwrap_or(DEFAULT_MAX_MATCHES).max(1);
        let include = args.include;
        let cancel = ctx.cancel;
        let workspace_root = ctx.workspace_root;

        let (hits, truncated) = tokio::task::spawn_blocking(move || {
            search_path(
                &safe_target,
                &workspace_root,
                &regex,
                include.as_deref(),
                limit,
                &cancel,
            )
        })
        .await
        .map_err(|err| ToolError::Internal {
            message: format!("grep worker panicked: {err}"),
        })??;

        if hits.is_empty() {
            return Ok(ToolOutput::text("no matches found"));
        }

        let mut out = hits.join("\n");
        if truncated {
            use std::fmt::Write as _;
            let _ = write!(out, "\n... (stopped at max_matches={limit})");
        }

        Ok(ToolOutput::text(out))
    }
}

fn search_path(
    safe_target: &Path,
    workspace_root: &Path,
    regex: &regex::Regex,
    include: Option<&str>,
    limit: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(Vec<String>, bool), ToolError> {
    if !safe_target.exists() {
        return Err(ToolError::ExecutionFailed {
            message: format!("search path '{}' does not exist", safe_target.display()),
        });
    }

    let mut files = Vec::new();
    if safe_target.is_file() {
        files.push(safe_target.to_path_buf());
    } else {
        let walker = WalkBuilder::new(safe_target)
            .hidden(false)
            .git_ignore(true)
            .git_global(false)
            .filter_entry(|entry| entry.file_name() != ".git")
            .build();
        for entry in walker.flatten() {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            if entry.file_type().is_some_and(|ft| ft.is_file()) {
                files.push(entry.into_path());
            }
        }
        files.sort();
    }

    let mut hits = Vec::new();
    let mut truncated = false;

    for file_path in files {
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let rel = normalize_rel_path(&file_path, workspace_root);
        if let Some(filter) = include
            && !match_include_filter(filter, &rel)
        {
            continue;
        }
        if let Ok(meta) = std::fs::metadata(&file_path)
            && meta.len() > MAX_SEARCHABLE_FILE_BYTES
        {
            continue;
        }
        let Ok(bytes) = std::fs::read(&file_path) else {
            continue;
        };
        if is_likely_binary(&bytes) {
            continue;
        }

        let text = String::from_utf8_lossy(&bytes);
        for (idx, line) in text.lines().enumerate() {
            if regex.is_match(line) {
                hits.push(format!("{rel}:{}: {line}", idx + 1));
                if hits.len() >= limit {
                    truncated = true;
                    return Ok((hits, truncated));
                }
            }
        }
    }

    Ok((hits, truncated))
}
