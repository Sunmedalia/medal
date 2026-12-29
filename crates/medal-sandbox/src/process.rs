//! 跨平台子进程托管运行器：并发排空 `stdout`/`stderr` 防管道死锁，并支持进程组超时与取消强杀。

use std::collections::VecDeque;
use std::process::Stdio;
use std::time::Duration;

use medal_core::{CommandOutput, SandboxError};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 执行预配置好的 [`Command`]，保证：
/// 1. 在 Unix 上创建独立进程组（`process_group(0)`，零 `unsafe`）并开启 `kill_on_drop(true)`；
/// 2. 并发读取 `stdout` 与 `stderr` 避免大输出塞满 OS 管道缓冲区引发死锁；
/// 3. 在超时或 `cancel` 触发时强杀整个进程组并尽量保留超时前已采集的输出。
pub(crate) async fn run_command(
    mut cmd: Command,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<CommandOutput, SandboxError> {
    if cancel.is_cancelled() {
        return Err(SandboxError::Cancelled);
    }

    #[cfg(unix)]
    cmd.process_group(0);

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
            terminate_child_tree(&mut child).await;
            stdout_task.abort();
            stderr_task.abort();
            Err(SandboxError::Cancelled)
        }
        () = tokio::time::sleep(timeout) => {
            terminate_child_tree(&mut child).await;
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

#[cfg(unix)]
async fn send_pgid_signal(pid: u32, signal: &str) {
    let kill_bin = if std::path::Path::new("/bin/kill").is_file() {
        "/bin/kill"
    } else {
        "kill"
    };
    let group_arg = format!("-{pid}");
    let _ = Command::new(kill_bin)
        .args(["-s", signal, "--", &group_arg])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;
}

/// 终止子进程及其派生进程组（保持 `#![forbid(unsafe_code)]`，Unix 上使用 `/bin/kill` 清理负 PGID）。
async fn terminate_child_tree(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        send_pgid_signal(pid, "TERM").await;
        if tokio::time::timeout(Duration::from_millis(100), child.wait())
            .await
            .is_ok()
        {
            // 即使直接子进程已退出，也向同一进程组补发 SIGKILL 清理残留孙进程
            send_pgid_signal(pid, "KILL").await;
            return;
        }
        send_pgid_signal(pid, "KILL").await;
    }

    let _ = child.kill().await;
    let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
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
            trim_incomplete_utf8_suffix(&mut head);
            while tail.front().is_some_and(|&b| (b & 0xC0) == 0x80) {
                tail.pop_front();
            }
            head.extend_from_slice(
                format!("\n[pipe truncated: {dropped} bytes omitted]\n").as_bytes(),
            );
        }
        head.extend(tail);
        String::from_utf8_lossy(&head).into_owned()
    })
}

/// 裁掉 `buf` 末尾不完整的 UTF-8 多字节序列前缀，避免截断拼接处引入 `\u{FFFD}`。
fn trim_incomplete_utf8_suffix(buf: &mut Vec<u8>) {
    if buf.is_empty() {
        return;
    }
    let mut start = buf.len() - 1;
    let mut cont = 0usize;
    while cont < 3 && start > 0 && (buf[start] & 0xC0) == 0x80 {
        start -= 1;
        cont += 1;
    }
    if let Err(err) = std::str::from_utf8(&buf[start..])
        && err.error_len().is_none()
    {
        buf.truncate(start);
    }
}

async fn collect_reader(task: JoinHandle<String>) -> String {
    task.await.unwrap_or_default()
}

async fn collect_reader_bounded(mut task: JoinHandle<String>) -> String {
    // 进程组已清理后管道写端应迅速关闭；仍保留短超时兜底防异常卡死
    if let Ok(res) = tokio::time::timeout(Duration::from_millis(300), &mut task).await {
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

    #[cfg(unix)]
    #[tokio::test]
    async fn timeout_kills_grandchild_process_group_and_preserves_partial_output() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf 'partial-stdout\\n'; sleep 30 & wait"]);
        let out = run_command(cmd, Duration::from_millis(180), CancellationToken::new())
            .await
            .unwrap();
        assert!(out.timed_out);
        assert_eq!(out.exit_code, None);
        assert!(
            out.stdout.contains("partial-stdout"),
            "expected captured output before timeout, got: {:?}",
            out.stdout
        );
    }
}
