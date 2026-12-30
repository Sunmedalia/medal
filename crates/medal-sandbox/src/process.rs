//! 跨平台子进程托管运行器：并发排空 `stdout`/`stderr` 防管道死锁，并支持进程组超时与取消强杀。

use std::collections::VecDeque;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use medal_core::{CommandOutput, ProcessIoOptions, SandboxError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// 实时流式输出块回调签名：`(is_stderr, utf8_chunk)`。
pub(crate) type OutputChunkCallback = Arc<dyn Fn(bool, &str) + Send + Sync>;

/// 执行预配置好的 [`Command`]，保证：
/// 1. 在 Unix 上创建独立进程组（`process_group(0)`，零 `unsafe`）并开启 `kill_on_drop(true)`；
/// 2. 并发读取 `stdout` 与 `stderr` 避免大输出塞满 OS 管道缓冲区引发死锁；
/// 3. 在超时或 `cancel` 触发时强杀整个进程组并尽量保留超时前已采集的输出。
pub(crate) async fn run_command(
    cmd: Command,
    timeout: Duration,
    cancel: CancellationToken,
) -> Result<CommandOutput, SandboxError> {
    run_command_streaming(cmd, timeout, cancel, None).await
}

/// 同 [`run_command`]，额外支持通过 `on_chunk` 在子进程运行期间实时流式回传 `stdout`/`stderr`。
pub(crate) async fn run_command_streaming(
    cmd: Command,
    timeout: Duration,
    cancel: CancellationToken,
    on_chunk: Option<OutputChunkCallback>,
) -> Result<CommandOutput, SandboxError> {
    run_command_with_io(cmd, ProcessIoOptions::default(), timeout, cancel, on_chunk).await
}

/// 执行受控子进程并支持可选 `stdin` 字节写入（写入后自动关闭发送 EOF）与 PTY 提示。
pub async fn run_command_with_io(
    mut cmd: Command,
    io: ProcessIoOptions,
    timeout: Duration,
    cancel: CancellationToken,
    on_chunk: Option<OutputChunkCallback>,
) -> Result<CommandOutput, SandboxError> {
    if cancel.is_cancelled() {
        return Err(SandboxError::Cancelled);
    }

    #[cfg(unix)]
    cmd.process_group(0);

    let has_stdin = io.stdin.is_some();
    cmd.kill_on_drop(true)
        .stdin(if has_stdin {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|err| SandboxError::ExecutionFailed {
        message: format!("failed to spawn subprocess: {err}"),
    })?;

    let stdin_task = if let (Some(payload), Some(mut child_stdin)) = (io.stdin, child.stdin.take())
    {
        Some(tokio::spawn(async move {
            let _ = child_stdin.write_all(&payload).await;
            let _ = child_stdin.shutdown().await;
        }))
    } else {
        None
    };

    let is_streaming = on_chunk.is_some();
    let stdout_task = spawn_pipe_reader(child.stdout.take(), false, on_chunk.clone());
    let stderr_task = spawn_pipe_reader(child.stderr.take(), true, on_chunk);

    tokio::select! {
        () = cancel.cancelled() => {
            if let Some(task) = stdin_task {
                task.abort();
            }
            terminate_child_tree(&mut child).await;
            if is_streaming {
                // 流式后台任务在 SIGTERM 退出前可能刷出最后一批日志，短暂排空后回传
                let _ = collect_reader_bounded(stdout_task).await;
                let _ = collect_reader_bounded(stderr_task).await;
            } else {
                stdout_task.abort();
                stderr_task.abort();
            }
            Err(SandboxError::Cancelled)
        }
        () = tokio::time::sleep(timeout) => {
            if let Some(task) = stdin_task {
                task.abort();
            }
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
            if let Some(task) = stdin_task {
                task.abort();
            }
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

/// 使用操作系统自带 `/usr/bin/script` 以零 `unsafe` 构造 PTY 包装命令，消除长编译输出的全缓冲延迟。
pub fn wrap_command_in_pty(program: &str, args: &[String]) -> Option<(String, Vec<String>)> {
    #[cfg(target_os = "macos")]
    {
        if !std::path::Path::new("/usr/bin/script").is_file() {
            return None;
        }
        let mut out = vec!["-q".to_owned(), "/dev/null".to_owned(), program.to_owned()];
        out.extend(args.iter().cloned());
        Some(("/usr/bin/script".to_owned(), out))
    }
    #[cfg(target_os = "linux")]
    {
        let script_bin = if std::path::Path::new("/usr/bin/script").is_file() {
            "/usr/bin/script"
        } else {
            return None;
        };
        let mut quoted = shell_single_quote(program);
        for arg in args {
            quoted.push(' ');
            quoted.push_str(&shell_single_quote(arg));
        }
        Some((
            script_bin.to_owned(),
            vec!["-qefc".to_owned(), quoted, "/dev/null".to_owned()],
        ))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (program, args);
        None
    }
}

#[cfg(target_os = "linux")]
fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// 每条管道分别限制原始字节数，超过上限仍持续排空，避免子进程阻塞。
const PIPE_LIMIT: usize = 1024 * 1024;

fn spawn_pipe_reader<R>(
    maybe_pipe: Option<R>,
    is_stderr: bool,
    on_chunk: Option<OutputChunkCallback>,
) -> JoinHandle<String>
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
        let mut pending_utf8 = Vec::new();
        let mut dropped = 0_usize;
        while let Ok(n) = pipe.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            if let Some(cb) = &on_chunk {
                emit_utf8_stream_chunk(&mut pending_utf8, &chunk[..n], is_stderr, cb.as_ref());
            }
            let take = n.min(PIPE_LIMIT / 2 - head.len());
            head.extend_from_slice(&chunk[..take]);
            let excess = (tail.len() + n - take).saturating_sub(PIPE_LIMIT / 2);
            tail.drain(..excess);
            dropped = dropped.saturating_add(excess);
            tail.extend(&chunk[take..n]);
        }
        if let Some(cb) = &on_chunk
            && !pending_utf8.is_empty()
        {
            let flushed = String::from_utf8_lossy(&pending_utf8);
            cb(is_stderr, &flushed);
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

/// 将新读取字节增量解码并回调，缓存末尾不完整的 UTF-8 多字节尾缀避免跨块乱码。
fn emit_utf8_stream_chunk(
    pending: &mut Vec<u8>,
    incoming: &[u8],
    is_stderr: bool,
    cb: &dyn Fn(bool, &str),
) {
    pending.extend_from_slice(incoming);
    let mut offset = 0;
    while offset < pending.len() {
        match std::str::from_utf8(&pending[offset..]) {
            Ok(valid) => {
                if !valid.is_empty() {
                    cb(is_stderr, valid);
                }
                offset = pending.len();
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0
                    && let Ok(valid) = std::str::from_utf8(&pending[offset..offset + valid_len])
                {
                    cb(is_stderr, valid);
                }
                offset += valid_len;
                if let Some(bad_len) = err.error_len() {
                    cb(is_stderr, "\u{FFFD}");
                    offset += bad_len;
                } else {
                    // 剩余字节为不完整的 UTF-8 多字节序列前缀，留待下一块拼接
                    break;
                }
            }
        }
    }
    if offset > 0 {
        pending.drain(..offset);
    }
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
        let output = spawn_pipe_reader(Some(std::io::Cursor::new(input)), false, None)
            .await
            .unwrap();
        assert!(output.starts_with('A') && output.ends_with('Z'));
        assert!(output.contains("[pipe truncated: 2097152 bytes omitted]"));
        assert!(output.len() < PIPE_LIMIT + 100);
    }

    #[tokio::test]
    async fn streaming_reader_preserves_split_multibyte_utf8() {
        let collected = Arc::new(std::sync::Mutex::new(String::new()));
        let sink = Arc::clone(&collected);
        let mut pending = Vec::new();
        let bytes = "你好世界-stream".as_bytes();
        // 按 2 字节拆分（切在 3 字节中文字符中间），校验拼接无 U+FFFD
        for piece in bytes.chunks(2) {
            emit_utf8_stream_chunk(&mut pending, piece, false, &|is_err, text| {
                assert!(!is_err);
                sink.lock().unwrap().push_str(text);
            });
        }
        assert_eq!(pending, [] as [u8; 0]);
        assert_eq!(collected.lock().unwrap().as_str(), "你好世界-stream");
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

    #[cfg(unix)]
    #[tokio::test]
    async fn run_command_with_io_pipes_stdin_and_supports_pty_wrapping() {
        let cmd = Command::new("/bin/cat");
        let out = run_command_with_io(
            cmd,
            ProcessIoOptions {
                stdin: Some(b"hello-via-stdin\n".to_vec()),
                use_pty: false,
            },
            Duration::from_secs(5),
            CancellationToken::new(),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout, "hello-via-stdin\n");

        if let Some((prog, args)) =
            wrap_command_in_pty("/bin/sh", &["-c".to_owned(), "printf pty_ok".to_owned()])
        {
            let mut pty_cmd = Command::new(prog);
            pty_cmd.args(args);
            let pty_out = run_command_with_io(
                pty_cmd,
                ProcessIoOptions::default(),
                Duration::from_secs(5),
                CancellationToken::new(),
                None,
            )
            .await
            .unwrap();
            assert_eq!(pty_out.exit_code, Some(0));
            assert!(pty_out.stdout.contains("pty_ok"), "{:?}", pty_out.stdout);
        }
    }
}
