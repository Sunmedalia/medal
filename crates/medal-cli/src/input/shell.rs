use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use medal_core::{CommandSpec, ExecutionSandbox, SandboxError};
use medal_sandbox::{NoopSandbox, SandboxEnvPolicy};
use tokio_util::sync::CancellationToken;

use crate::error::CliError;

pub(super) const MAX_CAPTURED_SHELL_BYTES: usize = 64 * 1024;

/// 在工作区中直接执行本地 `!command` Shell 逃逸命令，不进入智能体上下文且零 Token 消耗。
pub async fn run_local_shell(command: &str, workspace_root: &Path) -> Result<i32, CliError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(CliError::Parse(
            "usage: !<shell command> (for example !git status)".to_owned(),
        ));
    }

    #[cfg(unix)]
    let mut cmd = {
        let mut c = tokio::process::Command::new("sh");
        c.arg("-c").arg(trimmed);
        c
    };
    #[cfg(not(unix))]
    let mut cmd = {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(trimmed);
        c
    };

    cmd.current_dir(workspace_root)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);

    let mut child = cmd.spawn()?;
    tokio::select! {
        status_res = child.wait() => {
            let status = status_res?;
            Ok(status.code().unwrap_or(1))
        }
        ctrl = tokio::signal::ctrl_c() => {
            let _ = ctrl;
            let _ = child.kill().await;
            let _ = child.wait().await;
            Err(CliError::Interrupted)
        }
    }
}

/// 在工作区中执行本地 `!command` 并有界捕获输出，用于 `/fullscreen` 模式下免切屏回显。
///
/// 底层通过 [`NoopSandbox`] 复用 `medal-sandbox` 的有界流式管道采集与独立进程组（`process_group(0)` +
/// `rustix` `-PGID` 信号回收），防止 `!cat hugefile` OOM 及取消时残留孙进程挂起。
pub async fn run_local_shell_captured(
    command: &str,
    workspace_root: &Path,
) -> Result<(i32, String), CliError> {
    let cancel = CancellationToken::new();
    let cancel_on_ctrl_c = cancel.clone();
    let exec_fut = run_local_shell_captured_with_cancel(command, workspace_root, cancel);
    tokio::pin!(exec_fut);

    tokio::select! {
        res = &mut exec_fut => res,
        ctrl = tokio::signal::ctrl_c() => {
            let _ = ctrl;
            cancel_on_ctrl_c.cancel();
            let _ = tokio::time::timeout(Duration::from_millis(500), exec_fut).await;
            Err(CliError::Interrupted)
        }
    }
}

/// 同 [`run_local_shell_captured`]，支持显式注入 [`CancellationToken`] 以协作式终止整个进程组。
pub async fn run_local_shell_captured_with_cancel(
    command: &str,
    workspace_root: &Path,
    cancel: CancellationToken,
) -> Result<(i32, String), CliError> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return Err(CliError::Parse(
            "usage: !<shell command> (for example !git status)".to_owned(),
        ));
    }

    let sandbox = NoopSandbox::new(workspace_root)?.with_env_policy(SandboxEnvPolicy {
        scrub_secrets: false,
        pass_through: Vec::new(),
        extra_scrub: Vec::new(),
    });

    #[cfg(unix)]
    let (program, args) = ("sh".to_owned(), vec!["-c".to_owned(), trimmed.to_owned()]);
    #[cfg(not(unix))]
    let (program, args) = ("cmd".to_owned(), vec!["/C".to_owned(), trimmed.to_owned()]);

    let spec = CommandSpec {
        program,
        args,
        cwd: PathBuf::from("."),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(60 * 60 * 24),
        allow_network: true,
        bypass_sandbox: false,
        sandbox_overrides: medal_core::CommandSandboxOverrides::default(),
    };

    match sandbox.exec(spec, cancel).await {
        Ok(output) => {
            let code = output.exit_code.unwrap_or(1);
            let mut combined = output.stdout;
            if !output.stderr.is_empty() {
                if !combined.is_empty() && !combined.ends_with('\n') {
                    combined.push('\n');
                }
                combined.push_str(&output.stderr);
            }
            if combined.len() > MAX_CAPTURED_SHELL_BYTES {
                let end = medal_protocol::floor_char_boundary(&combined, MAX_CAPTURED_SHELL_BYTES);
                combined.truncate(end);
                combined.push_str("\n… [output truncated]");
            }
            Ok((code, combined))
        }
        Err(SandboxError::Cancelled) => Err(CliError::Interrupted),
        Err(err) => Err(CliError::Sandbox(err)),
    }
}
