//! 后台沙箱 Shell 的强类型工具定义（`shell_bg_start` / `shell_bg_poll` / `shell_bg_stop`）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{
    CommandSandboxOverrides, CommandSpec, PathAccess, ToolContext, ToolError, ToolOutput, TypedTool,
};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::shell::{apply_non_interactive_env_defaults, preferred_shell};
use crate::util::map_sandbox_err;

use super::ring::{PollRequest, compile_regex_or_substring};
use super::{BackgroundShellManager, DEFAULT_POLL_MAX_BYTES};

const DEFAULT_BG_TIMEOUT_SECS: u64 = 300;
const MAX_BG_TIMEOUT_SECS: u64 = 1_800;
const MAX_POLL_MAX_BYTES: usize = 64 * 1024;
const MAX_POLL_WAIT_SECS: u64 = 30;
const MAX_POLL_WAIT_MS: u64 = MAX_POLL_WAIT_SECS * 1_000;
const DEFAULT_WAIT_CONDITION_MS: u64 = 10_000;

/// Strongly-typed arguments for `shell_bg_start`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShellBgStartArgs {
    /// Shell command to start asynchronously inside the workspace sandbox (e.g. dev server, watcher, long build).
    pub command: String,
    /// Optional working directory inside the workspace (default: ".").
    #[serde(default)]
    pub cwd: Option<String>,
    /// Maximum lifetime in seconds before automatic termination (default: 300, max: 1800).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Allow outbound network access when supported by sandbox policy (default: false).
    #[serde(default)]
    pub allow_network: Option<bool>,
    /// Temporarily allow writing `.git` metadata for this job only (hooks/config stay read-only; requires explicit operator approval).
    #[serde(default)]
    pub allow_git_write: Option<bool>,
    /// Temporarily allow writing to additional host directories for this job only while staying inside the OS sandbox.
    #[serde(default)]
    pub extra_writable_paths: Option<Vec<String>>,
    /// Temporarily exempt specific host paths from the default secret read-deny list for this job only.
    #[serde(default)]
    pub allow_read_paths: Option<Vec<String>>,
    /// Temporarily allow connecting to specific host Unix domain sockets for this job only.
    #[serde(default)]
    pub allow_unix_sockets: Option<Vec<String>>,
    /// Request running this background job outside the OS sandbox (default: false; always requires explicit operator approval and is disabled in read-only mode).
    #[serde(default)]
    pub bypass_sandbox: Option<bool>,
    /// Concise reason shown to the operator when requesting `bypass_sandbox: true` or `allow_network: true`.
    #[serde(default)]
    pub justification: Option<String>,
}

/// 启动后台沙箱 Shell 任务的工具（`shell_bg_start`）。
#[derive(Debug, Clone)]
pub struct ShellBgStartTool {
    manager: Arc<BackgroundShellManager>,
}

impl ShellBgStartTool {
    /// 包装会话共享 [`BackgroundShellManager`] 构造启动工具。
    pub const fn new(manager: Arc<BackgroundShellManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl TypedTool for ShellBgStartTool {
    type Args = ShellBgStartArgs;

    fn name(&self) -> &'static str {
        "shell_bg_start"
    }

    fn description(&self) -> &'static str {
        "Start a long-running shell command in the background inside the workspace OS sandbox (e.g., dev server, file watcher, long build). Pass allow_network=true for internet access, or bypass_sandbox=true with a justification (requires explicit operator approval) only when host daemons or credentials are needed. Returns a job_id for use with shell_bg_poll and shell_bg_stop."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::MutatingSerial
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::ProcessExec
    }

    async fn execute_typed(
        &self,
        ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        let command = args.command.trim().to_owned();
        if command.is_empty() {
            return Err(ToolError::InvalidInput {
                message: "command must not be empty".to_owned(),
            });
        }

        let cwd_input = args.cwd.as_deref().unwrap_or(".");
        // 使用 PathAccess::Write 强制后台 Shell 的 cwd 必须位于工作区根内（绝不允许切到 spill_dir）
        let safe_cwd = ctx
            .sandbox
            .validate_path(Path::new(cwd_input), PathAccess::Write)
            .map_err(|err| map_sandbox_err(&err))?;

        let timeout_secs = args
            .timeout_secs
            .unwrap_or(DEFAULT_BG_TIMEOUT_SECS)
            .clamp(5, MAX_BG_TIMEOUT_SECS);
        let mut env = BTreeMap::new();
        apply_non_interactive_env_defaults(&mut env);
        let bypass_sandbox = args.bypass_sandbox.unwrap_or(false);
        let allow_network = bypass_sandbox || args.allow_network.unwrap_or(false);
        let sandbox_overrides = CommandSandboxOverrides {
            extra_writable_paths: args
                .extra_writable_paths
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            allow_read_paths: args
                .allow_read_paths
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            allow_unix_sockets: args
                .allow_unix_sockets
                .unwrap_or_default()
                .into_iter()
                .map(PathBuf::from)
                .collect(),
            allow_git_write: args.allow_git_write.unwrap_or(false),
            local_proxy_port: None,
        };
        let spec = CommandSpec {
            program: preferred_shell().to_owned(),
            args: vec!["-c".to_owned(), command.clone()],
            cwd: safe_cwd,
            env,
            timeout: Duration::from_secs(timeout_secs),
            allow_network,
            bypass_sandbox,
            sandbox_overrides,
        };

        let job_id = self
            .manager
            .start_job(ctx.sandbox, spec, command, cwd_input.to_owned())
            .await?;
        Ok(ToolOutput::text(format!(
            "Started background job '{job_id}' (timeout: {timeout_secs}s). Use shell_bg_poll to inspect output and shell_bg_stop to terminate it when finished."
        )))
    }
}

/// Strongly-typed arguments for `shell_bg_poll`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShellBgPollArgs {
    /// Background job identifier returned by `shell_bg_start`. Omit to list all jobs in this session.
    #[serde(default)]
    pub job_id: Option<String>,
    /// Optional seconds to wait for new output, `wait_for_pattern`, or `wait_for_exit` before returning (default: 0, max: 30).
    #[serde(default)]
    pub wait_secs: Option<u64>,
    /// Optional milliseconds to wait (overrides `wait_secs` when set; max: 30000).
    #[serde(default)]
    pub wait_ms: Option<u64>,
    /// Maximum bytes to return per stream (`stdout`/`stderr`) in this poll (default: 16384, max: 65536).
    #[serde(default)]
    pub max_bytes: Option<usize>,
    /// Optional trailing byte count to read from the end of each stream buffer instead of incremental cursor read (max: 65536).
    #[serde(default)]
    pub tail_bytes: Option<usize>,
    /// Read output without advancing the incremental read cursor (default: false).
    #[serde(default)]
    pub peek: bool,
    /// Optional regex (or substring) line filter applied to returned stdout/stderr lines.
    #[serde(default)]
    pub filter: Option<String>,
    /// Optional regex (or substring) pattern to wait for in stdout/stderr before returning (bounded by `wait_ms`/`wait_secs`).
    #[serde(default)]
    pub wait_for_pattern: Option<String>,
    /// Wait until the background job exits before returning (bounded by `wait_ms`/`wait_secs`, default: false).
    #[serde(default)]
    pub wait_for_exit: bool,
}

/// 轮询后台 Shell 增量输出与状态的工具（`shell_bg_poll`）。
#[derive(Debug, Clone)]
pub struct ShellBgPollTool {
    manager: Arc<BackgroundShellManager>,
}

impl ShellBgPollTool {
    /// 包装会话共享 [`BackgroundShellManager`] 构造轮询工具。
    pub const fn new(manager: Arc<BackgroundShellManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl TypedTool for ShellBgPollTool {
    type Args = ShellBgPollArgs;

    fn name(&self) -> &'static str {
        "shell_bg_poll"
    }

    fn description(&self) -> &'static str {
        "Poll status and output from a background shell job started with shell_bg_start (supports incremental read, tail_bytes, peek, regex/substring line filter, wait_for_pattern, and wait_for_exit), or list all session background jobs when job_id is omitted."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::ReadOnlyParallel
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::FsRead
    }

    fn max_timeout(&self) -> Option<Duration> {
        Some(Duration::from_secs(MAX_POLL_WAIT_SECS + 15))
    }

    async fn execute_typed(
        &self,
        ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        let filter = args
            .filter
            .as_deref()
            .map(compile_regex_or_substring)
            .transpose()?;
        let wait_for_pattern = args
            .wait_for_pattern
            .as_deref()
            .map(compile_regex_or_substring)
            .transpose()?;

        let wait_duration = if let Some(ms) = args.wait_ms {
            Duration::from_millis(ms.min(MAX_POLL_WAIT_MS))
        } else if let Some(secs) = args.wait_secs {
            Duration::from_secs(secs.min(MAX_POLL_WAIT_SECS))
        } else if wait_for_pattern.is_some() || args.wait_for_exit {
            Duration::from_millis(DEFAULT_WAIT_CONDITION_MS)
        } else {
            Duration::ZERO
        };

        let max_bytes = args
            .max_bytes
            .unwrap_or(DEFAULT_POLL_MAX_BYTES)
            .clamp(256, MAX_POLL_MAX_BYTES);
        let tail_bytes = args.tail_bytes.map(|n| n.clamp(1, MAX_POLL_MAX_BYTES));

        let report = self
            .manager
            .poll_job(
                PollRequest {
                    job_id: args.job_id.as_deref(),
                    wait_duration,
                    max_bytes,
                    tail_bytes,
                    peek: args.peek,
                    filter,
                    wait_for_pattern,
                    wait_for_exit: args.wait_for_exit,
                },
                &ctx.cancel,
            )
            .await?;
        Ok(ToolOutput::text(report))
    }
}

/// Strongly-typed arguments for `shell_bg_stop`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShellBgStopArgs {
    /// Background job identifier returned by `shell_bg_start`.
    pub job_id: String,
}

/// 终止指定后台沙箱 Shell 进程组的工具（`shell_bg_stop`）。
#[derive(Debug, Clone)]
pub struct ShellBgStopTool {
    manager: Arc<BackgroundShellManager>,
}

impl ShellBgStopTool {
    /// 包装会话共享 [`BackgroundShellManager`] 构造终止工具。
    pub const fn new(manager: Arc<BackgroundShellManager>) -> Self {
        Self { manager }
    }
}

#[async_trait]
impl TypedTool for ShellBgStopTool {
    type Args = ShellBgStopArgs;

    fn name(&self) -> &'static str {
        "shell_bg_stop"
    }

    fn description(&self) -> &'static str {
        "Stop a background shell job started in this session and terminate its process group cleanly."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::MutatingSerial
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::Pure
    }

    async fn execute_typed(
        &self,
        _ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        if args.job_id.trim().is_empty() {
            return Err(ToolError::InvalidInput {
                message: "job_id must not be empty".to_owned(),
            });
        }
        let report = self.manager.stop_job(&args.job_id).await?;
        Ok(ToolOutput::text(report))
    }
}
