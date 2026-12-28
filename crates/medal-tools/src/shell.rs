//! `shell_exec` 工具：通过注入的 [`medal_core::ExecutionSandbox`] 受控执行 Shell 命令。

use std::collections::BTreeMap;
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

/// `shell_exec` 工具的强类型入参。
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShellExecArgs {
    /// 交给 `/bin/sh -c` 执行的命令文本。
    pub command: String,
    /// 可选工作目录（位于工作区内，默认 `"."`）。
    #[serde(default)]
    pub cwd: Option<String>,
    /// 超时秒数（默认 60 秒，最大 600 秒）。
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// 是否允许出站网络访问（默认 `false`，最终受沙箱配置约束）。
    #[serde(default)]
    pub allow_network: Option<bool>,
}

/// 串行沙箱 Shell 执行工具（`shell_exec`）。
///
/// 设计意图：不直接调用 `std::process::Command`，而是全部委托给 `ctx.sandbox.exec`，
/// 从而确保在任意部署环境中自动继承工作区隔离与 OS 沙箱边界。
#[derive(Debug, Clone, Copy, Default)]
pub struct ShellExecTool;

#[async_trait]
impl TypedTool for ShellExecTool {
    type Args = ShellExecArgs;

    fn name(&self) -> &'static str {
        "shell_exec"
    }

    fn description(&self) -> &'static str {
        "Execute a shell command inside the workspace sandbox with timeout and output capture."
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
        if args.command.trim().is_empty() {
            return Err(ToolError::InvalidInput {
                message: "command must not be empty".to_owned(),
            });
        }

        let cwd_input = args.cwd.as_deref().unwrap_or(".");
        let safe_cwd = ctx
            .sandbox
            .validate_path(Path::new(cwd_input), PathAccess::Read)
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
                    program: "/bin/sh".to_owned(),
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
            return Err(ToolError::Timeout { duration: timeout });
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

fn format_command_output(exit_code: Option<i32>, stdout: &str, stderr: &str) -> String {
    use std::fmt::Write as _;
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
