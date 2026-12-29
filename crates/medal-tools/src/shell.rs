//! `shell_exec` 工具：通过注入的 [`medal_core::ExecutionSandbox`] 受控执行 Shell 命令。

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use async_trait::async_trait;
use medal_core::{CommandSpec, PathAccess, ToolContext, ToolError, ToolOutput, TypedTool};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::util::map_sandbox_err;

const DEFAULT_TIMEOUT_SECS: u64 = 60;
const MAX_TIMEOUT_SECS: u64 = 600;
const PIPELINE_TIMEOUT_GRACE_SECS: u64 = 5;

/// Strongly-typed arguments for `shell_exec`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShellExecArgs {
    /// Shell command string executed via `bash -c` (or `/bin/sh -c` fallback) inside the sandbox.
    pub command: String,
    /// Optional working directory inside the workspace (default: ".").
    #[serde(default)]
    pub cwd: Option<String>,
    /// Execution timeout in seconds (default: 60, max: 600).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Allow outbound network access when supported by sandbox policy (default: false).
    #[serde(default)]
    pub allow_network: Option<bool>,
}

/// 串行沙箱 Shell 执行工具（`shell_exec`）。
///
/// 设计意图：不直接调用 `std::process::Command`，而是全部委托给 `ctx.sandbox.exec`，
/// 从而确保在任意部署环境中自动继承工作区隔离与 OS 沙箱边界。
#[derive(Debug, Clone, Copy, Default)]
pub struct ShellExecTool;

/// 返回当前平台优先使用的 Shell 路径（Unix 优先 `/bin/bash`，缺失时回退 `/bin/sh`）。
pub fn preferred_shell() -> &'static str {
    if Path::new("/bin/bash").is_file() {
        "/bin/bash"
    } else {
        "/bin/sh"
    }
}

#[async_trait]
impl TypedTool for ShellExecTool {
    type Args = ShellExecArgs;

    fn name(&self) -> &'static str {
        "shell_exec"
    }

    fn description(&self) -> &'static str {
        "Execute a shell command inside the workspace sandbox with timeout and output capture. Prefer list_dir, glob, grep, read_file, edit_file, and multi_edit for file inspection and editing."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::MutatingSerial
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::ProcessExec
    }

    fn max_timeout(&self) -> Option<Duration> {
        // 允许单次命令最高运行至 MAX_TIMEOUT_SECS（600s），避免被运行时默认 120s 管线看门狗提前掐断
        Some(Duration::from_secs(
            MAX_TIMEOUT_SECS + PIPELINE_TIMEOUT_GRACE_SECS,
        ))
    }

    async fn execute_typed(
        &self,
        ctx: ToolContext,
        args: Self::Args,
    ) -> Result<ToolOutput, ToolError> {
        if args.command.trim().is_empty() {
            return Err(ToolError::InvalidInput {
                message: "command must not be empty".to_owned(),
            });
        }

        let cwd_input = args.cwd.as_deref().unwrap_or(".");
        // 使用 PathAccess::Write 强制 cwd 必须位于工作区根内（绝不允许切到 spill_dir 等工作区外只读根目录）
        let safe_cwd = ctx
            .sandbox
            .validate_path(Path::new(cwd_input), PathAccess::Write)
            .map_err(|err| map_sandbox_err(&err))?;

        let secs = args
            .timeout_secs
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);
        let timeout = Duration::from_secs(secs);

        let output = ctx
            .sandbox
            .exec(
                CommandSpec {
                    program: preferred_shell().to_owned(),
                    args: vec!["-c".to_owned(), args.command],
                    cwd: safe_cwd,
                    env: BTreeMap::new(),
                    timeout,
                    allow_network: args.allow_network.unwrap_or(false),
                },
                ctx.cancel,
            )
            .await
            .map_err(|err| map_sandbox_err(&err))?;

        if output.timed_out {
            // 超时后保留已捕获的部分 stdout/stderr 反馈给模型，帮助定位卡死点
            return Ok(ToolOutput::error(format_timeout_output(
                timeout,
                &output.stdout,
                &output.stderr,
            )));
        }

        let formatted = format_command_output(output.exit_code, &output.stdout, &output.stderr);
        if output.exit_code == Some(0) {
            Ok(ToolOutput::text(formatted))
        } else {
            // 非零退出码属于模型可感知/可自纠错的失败输出，保留完整 stdout/stderr
            Ok(ToolOutput::error(formatted))
        }
    }
}

fn format_timeout_output(timeout: Duration, stdout: &str, stderr: &str) -> String {
    let mut out = format!("command timed out after {}s\n", timeout.as_secs());
    if !stdout.is_empty() {
        let _ = writeln!(out, "--- stdout (partial) ---\n{}", stdout.trim_end());
    }
    if !stderr.is_empty() {
        let _ = writeln!(out, "--- stderr (partial) ---\n{}", stderr.trim_end());
    }
    out.trim_end().to_owned()
}

fn format_command_output(exit_code: Option<i32>, stdout: &str, stderr: &str) -> String {
    let mut out = String::new();
    match exit_code {
        Some(code) => {
            let _ = writeln!(out, "exit_code: {code}");
        }
        None => {
            let _ = writeln!(out, "exit_code: <terminated by signal>");
        }
    }
    if !stdout.is_empty() {
        let _ = writeln!(out, "--- stdout ---\n{}", stdout.trim_end());
    }
    if !stderr.is_empty() {
        let _ = writeln!(out, "--- stderr ---\n{}", stderr.trim_end());
    }
    out.trim_end().to_owned()
}
