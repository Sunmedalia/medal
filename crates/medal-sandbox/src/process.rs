//! 跨平台子进程托管运行器：并发排空 `stdout`/`stderr` 防管道死锁，并支持超时与取消强杀。

use std::collections::VecDeque;
use std::process::Stdio;
use std::time::Duration;

use medal_core::{CommandOutput, SandboxError};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 执行预配置好的 [`Command`]，保证：
/// 1. 开启 `kill_on_drop(true)` 防止孤儿/僵尸子进程；
/// 2. 并发读取 `stdout` 与 `stderr` 避免大输出塞满 OS 管道缓冲区引发死锁；
/// 3. 在超时或 `cancel` 触发时立即 `kill` 子进程。
pub(crate) async fn run_command(
    mut cmd: Command,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<CommandOutput, SandboxError> {
    if cancel.is_cancelled() {
        return Err(SandboxError::Cancelled);
    }

    cmd.kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|err| SandboxError::ExecutionFailed {
        message: format!("failed to spawn subprocess: {err}"),
    })?;

    let stdout_task = spawn_pipe_reader(child.stdout.take());
    let stderr_task = spawn_pipe_reader(child.stderr.take());

    tokio::select! {
        () = cancel.cancelled() => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            stdout_task.abort();
            stderr_task.abort();
            Err(SandboxError::Cancelled)
        }
        () = tokio::time::sleep(timeout) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let stdout = collect_reader_bounded(stdout_task).await;
            let stderr = collect_reader_bounded(stderr_task).await;
            Ok(CommandOutput {
                exit_code: None,
                stdout,
                stderr,
                timed_out: true,
            })
        }
        wait_res = child.wait() => {
            let status = wait_res.map_err(|err| SandboxError::ExecutionFailed {
                message: format!("failed waiting for subprocess: {err}"),
            })?;
            let stdout = collect_reader(stdout_task).await;
            let stderr = collect_reader(stderr_task).await;
            Ok(CommandOutput {
                exit_code: status.code(),
                stdout,
                stderr,
                timed_out: false,
            })
        }
    }
}

// 每条管道分别限制原始字节数，超过上限仍持续排空，避免子进程阻塞。
const PIPE_LIMIT: usize = 1024 * 1024;

fn spawn_pipe_reader<R>(maybe_pipe: Option<R>) -> JoinHandle<String>
where
    R: AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let Some(mut pipe) = maybe_pipe else {
            return String::new();
        };
        let mut head = Vec::new();
        let mut tail = VecDeque::<u8>::new();
        let mut chunk = [0_u8; 8192];
        let mut dropped = 0_usize;
        while let Ok(n) = pipe.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            let take = n.min(PIPE_LIMIT / 2 - head.len());
            head.extend_from_slice(&chunk[..take]);
            let excess = (tail.len() + n - take).saturating_sub(PIPE_LIMIT / 2);
            tail.drain(..excess);
            dropped = dropped.saturating_add(excess);
            tail.extend(&chunk[take..n]);
        }
        if dropped > 0 {
            head.extend_from_slice(
                format!("\n[pipe truncated: {dropped} bytes omitted]\n").as_bytes(),
            );
        }
        head.extend(tail);
        String::from_utf8_lossy(&head).into_owned()
    })
}

async fn collect_reader(task: JoinHandle<String>) -> String {
    task.await.unwrap_or_default()
}

async fn collect_reader_bounded(mut task: JoinHandle<String>) -> String {
    // 若子进程派生的孙进程仍持有管道写端，短暂等待后立即中止读取避免超时卡死
    if let Ok(res) = tokio::time::timeout(Duration::from_millis(150), &mut task).await {
        res.unwrap_or_default()
    } else {
        task.abort();
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn drains_large_pipe_and_keeps_both_ends() {
        let mut input = vec![b'x'; 3 * PIPE_LIMIT];
        input[0] = b'A';
        input[3 * PIPE_LIMIT - 1] = b'Z';
        let output = spawn_pipe_reader(Some(std::io::Cursor::new(input)))
            .await
            .unwrap();
        assert!(output.starts_with('A') && output.ends_with('Z'));
        assert!(output.contains("[pipe truncated: 2097152 bytes omitted]"));
        assert!(output.len() < PIPE_LIMIT + 100);
    }
}
