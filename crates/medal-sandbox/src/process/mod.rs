//! 跨平台子进程托管运行器：并发排空 `stdout`/`stderr` 防管道死锁、安全进程组回收、
//! RAII `Drop` 守卫与零 `unsafe` 资源限额包装。

mod pipe;
#[cfg(test)]
mod tests;

#[cfg(unix)]
use std::fmt::Write as _;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use medal_core::{CommandOutput, ProcessIoOptions, SandboxError};
use tokio::io::AsyncWriteExt;
use tokio::process::{Child, Command};
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;

use pipe::{PipeReaderHandle, collect_reader_bounded, spawn_pipe_reader};

/// 实时流式输出块回调签名：`(is_stderr, utf8_chunk)`。
pub(crate) type OutputChunkCallback = Arc<dyn Fn(bool, &str) + Send + Sync>;

/// 子进程资源限额配置（保持 `#![forbid(unsafe_code)]`，Unix 上通过 POSIX `ulimit` 外壳施加）。
///
/// 默认所有字段为 `None`（不限制），以免过紧的 `RLIMIT_AS` 误伤 Rust/Go/JVM/macOS 正常工具链；
/// 可按需为高风险或无头执行场景显式收紧单文件写入大小、CPU 秒数、进程数或地址空间。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResourceLimits {
    /// 最大进程数（`RLIMIT_NPROC` / `ulimit -u`）。
    pub max_processes: Option<u64>,
    /// 单文件最大写入字节数（`RLIMIT_FSIZE` / `ulimit -f`，按 512 字节块向上取整）。
    pub max_file_size_bytes: Option<u64>,
    /// 最大 CPU 秒数（`RLIMIT_CPU` / `ulimit -t`）。
    pub max_cpu_secs: Option<u64>,
    /// 最大虚拟地址空间字节数（`RLIMIT_AS` / `ulimit -v`，按 1024 字节块向上取整）。
    pub max_address_space_bytes: Option<u64>,
}

impl ResourceLimits {
    /// 判断是否配置了任意一项资源限额。
    pub const fn is_active(self) -> bool {
        self.max_processes.is_some()
            || self.max_file_size_bytes.is_some()
            || self.max_cpu_secs.is_some()
            || self.max_address_space_bytes.is_some()
    }

    /// 构造一组兼顾正常编译与防失控的安全默认限额预设（不设置 `RLIMIT_AS` 防误伤 macOS/Rust 工具链）。
    pub const fn conservative() -> Self {
        Self {
            max_processes: Some(256),
            max_file_size_bytes: Some(256 * 1024 * 1024),
            max_cpu_secs: Some(300),
            max_address_space_bytes: None,
        }
    }

    /// 若配置了资源限额（且在 Unix 平台上），用零 `unsafe` 的 `/bin/sh -c 'ulimit ...; exec -- "$@"'`
    /// 包装目标程序与参数；未启用限额时原样返回。
    pub(crate) fn wrap_command(self, program: &str, args: &[String]) -> (String, Vec<String>) {
        #[cfg(unix)]
        if self.is_active() {
            let mut script = String::new();
            if let Some(bytes) = self.max_file_size_bytes {
                let blocks = if bytes == 0 { 0 } else { bytes.div_ceil(512) };
                let _ = write!(
                    script,
                    "ulimit -f {blocks} 2>/dev/null || ulimit -S -f {blocks} 2>/dev/null || true; "
                );
            }
            if let Some(secs) = self.max_cpu_secs {
                let _ = write!(
                    script,
                    "ulimit -t {secs} 2>/dev/null || ulimit -S -t {secs} 2>/dev/null || true; "
                );
            }
            if let Some(procs) = self.max_processes {
                // 不使用子 shell `(...)`，确保在 Debian/Ubuntu `dash`（使用 `-p`）与 bash/zsh（使用 `-u`）下均生效
                let _ = write!(
                    script,
                    "ulimit -u {procs} 2>/dev/null || ulimit -p {procs} 2>/dev/null || true; "
                );
            }
            if let Some(as_bytes) = self.max_address_space_bytes {
                #[cfg(target_os = "macos")]
                tracing::warn!(
                    max_address_space_bytes = as_bytes,
                    "RLIMIT_AS (ulimit -v) is unsupported on macOS and will not be enforced"
                );
                let kib = if as_bytes == 0 {
                    0
                } else {
                    as_bytes.div_ceil(1024)
                };
                let _ = write!(script, "ulimit -v {kib} 2>/dev/null || true; ");
            }
            // Debian/Ubuntu `dash` 的 `exec` 不支持 `--`（会把 `--` 当作命令名报 127），
            // 而 bash/zsh 的 `exec` 会把 `-` 开头的程序名当选项；仅对 `-*` 走 `exec env -- "$@"` 兼顾所有 POSIX sh。
            script.push_str("case \"$1\" in -*) exec env -- \"$@\" ;; *) exec \"$@\" ;; esac");

            let mut wrapped = Vec::with_capacity(args.len() + 4);
            wrapped.push("-c".to_owned());
            wrapped.push(script);
            wrapped.push("medal-rlimit".to_owned());
            wrapped.push(program.to_owned());
            wrapped.extend(args.iter().cloned());
            return ("/bin/sh".to_owned(), wrapped);
        }

        (program.to_owned(), args.to_vec())
    }
}

/// RAII 进程组守卫：当执行 Future 被外部 `Drop` 或取消时，同步通过安全 `rustix::process::kill_process_group`
/// 终止整个 `-PGID` 进程树并 abort 管道读取任务，杜绝孤儿孙进程与后台任务泄漏。
struct ProcessGroupGuard {
    #[cfg(unix)]
    pgid: Option<u32>,
    stdin_abort: Option<AbortHandle>,
    stdout_abort: Option<AbortHandle>,
    stderr_abort: Option<AbortHandle>,
}

impl ProcessGroupGuard {
    fn new(
        #[cfg_attr(not(unix), allow(unused_variables))] pgid: Option<u32>,
        stdin_abort: Option<AbortHandle>,
        stdout_abort: AbortHandle,
        stderr_abort: AbortHandle,
    ) -> Self {
        Self {
            #[cfg(unix)]
            pgid,
            stdin_abort,
            stdout_abort: Some(stdout_abort),
            stderr_abort: Some(stderr_abort),
        }
    }

    fn disarm_pgid(&mut self) {
        #[cfg(unix)]
        {
            self.pgid = None;
        }
    }

    fn disarm_all(&mut self) {
        self.disarm_pgid();
        self.stdin_abort = None;
        self.stdout_abort = None;
        self.stderr_abort = None;
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.stdin_abort.take() {
            handle.abort();
        }
        if let Some(handle) = self.stdout_abort.take() {
            handle.abort();
        }
        if let Some(handle) = self.stderr_abort.take() {
            handle.abort();
        }
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            send_pgid_signal_sync(pgid, rustix::process::Signal::TERM);
            send_pgid_signal_sync(pgid, rustix::process::Signal::KILL);
        }
    }
}

/// 执行预配置好的 [`Command`]，保证：
/// 1. 在 Unix 上创建独立进程组（`process_group(0)`，零 `unsafe`）并开启 `kill_on_drop(true)`；
/// 2. 并发读取 `stdout` 与 `stderr` 避免大输出塞满 OS 管道缓冲区引发死锁；
/// 3. 在超时、取消、直接子进程退出后遗留孙进程（如 `sleep 3600 &`）或 Future 被丢弃时，
///    安全清理整个 `-PGID` 进程组并保留超时前已采集的部分输出。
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

    let deadline = Instant::now() + timeout;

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
    let pgid = child.id();

    let stdin_task = spawn_stdin_writer(io.stdin, child.stdin.take());

    let is_streaming = on_chunk.is_some();
    let mut stdout_reader = spawn_pipe_reader(child.stdout.take(), false, on_chunk.clone());
    let mut stderr_reader = spawn_pipe_reader(child.stderr.take(), true, on_chunk);

    // 声明在 `child` 之后，确保 Future 被 Drop 时先执行 ProcessGroupGuard::drop（在 child 回收前清理 -PGID）
    let mut guard = ProcessGroupGuard::new(
        pgid,
        stdin_task.as_ref().map(JoinHandle::abort_handle),
        stdout_reader.task.abort_handle(),
        stderr_reader.task.abort_handle(),
    );

    tokio::select! {
        () = cancel.cancelled() => {
            if let Some(task) = stdin_task {
                task.abort();
            }
            terminate_child_tree(&mut child, &mut guard, &mut stdout_reader, &mut stderr_reader, is_streaming).await;
            if is_streaming {
                // 流式后台任务在 SIGTERM 退出前可能刷出最后一批日志，短暂排空后回传
                let _ = collect_reader_bounded(stdout_reader, Duration::from_millis(200)).await;
                let _ = collect_reader_bounded(stderr_reader, Duration::from_millis(200)).await;
            } else {
                stdout_reader.abort();
                stderr_reader.abort();
            }
            guard.disarm_all();
            Err(SandboxError::Cancelled)
        }
        () = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
            if let Some(task) = stdin_task {
                task.abort();
            }
            terminate_child_tree(&mut child, &mut guard, &mut stdout_reader, &mut stderr_reader, true).await;
            let stdout = collect_reader_bounded(stdout_reader, Duration::from_millis(300)).await;
            let stderr = collect_reader_bounded(stderr_reader, Duration::from_millis(300)).await;
            guard.disarm_all();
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
            // 先短暂等待（最多 10ms）确认 stdout/stderr 管道是否已自然到达 EOF：
            // 正常退出的命令无需在 child.wait() 回收后向 -PGID 发信号，避免潜在的 PID 复用窗口；
            // 仅当管道仍被残留后台孙进程持有（例如 `sleep 3600 &`）或触发取消时才清理进程组。
            let drain_res = drain_pipes_after_clean_exit(
                stdout_reader,
                stderr_reader,
                pgid,
                &mut guard,
                deadline,
                &cancel,
            )
            .await;
            guard.disarm_all();
            match drain_res {
                PipeDrainOutcome::Completed { stdout, stderr } => Ok(CommandOutput {
                    exit_code: status.code(),
                    stdout,
                    stderr,
                    timed_out: false,
                }),
                PipeDrainOutcome::TimedOut { stdout, stderr } => Ok(CommandOutput {
                    exit_code: None,
                    stdout,
                    stderr,
                    timed_out: true,
                }),
                PipeDrainOutcome::Cancelled => Err(SandboxError::Cancelled),
            }
        }
    }
}

fn spawn_stdin_writer(
    stdin: Option<Vec<u8>>,
    child_stdin: Option<tokio::process::ChildStdin>,
) -> Option<JoinHandle<()>> {
    let (payload, mut child_stdin) = (stdin?, child_stdin?);
    Some(tokio::spawn(async move {
        let _ = child_stdin.write_all(&payload).await;
        let _ = child_stdin.shutdown().await;
    }))
}

enum PipeDrainOutcome {
    Completed { stdout: String, stderr: String },
    TimedOut { stdout: String, stderr: String },
    Cancelled,
}

const CLEAN_EXIT_PIPE_GRACE: Duration = Duration::from_millis(10);

async fn drain_pipes_after_clean_exit(
    stdout_reader: PipeReaderHandle,
    stderr_reader: PipeReaderHandle,
    pgid: Option<u32>,
    guard: &mut ProcessGroupGuard,
    deadline: Instant,
    cancel: &CancellationToken,
) -> PipeDrainOutcome {
    let (outcome, _) = drain_pipes_after_clean_exit_inner(
        stdout_reader,
        stderr_reader,
        pgid,
        guard,
        deadline,
        cancel,
    )
    .await;
    outcome
}

async fn drain_pipes_after_clean_exit_inner(
    mut stdout_reader: PipeReaderHandle,
    mut stderr_reader: PipeReaderHandle,
    #[cfg_attr(not(unix), allow(unused_variables))] pgid: Option<u32>,
    guard: &mut ProcessGroupGuard,
    deadline: Instant,
    cancel: &CancellationToken,
) -> (PipeDrainOutcome, bool) {
    let mut stdout_done: Option<String> = None;
    let mut stderr_done: Option<String> = None;

    let remaining = deadline.saturating_duration_since(Instant::now());
    let quick_deadline = Instant::now() + remaining.min(CLEAN_EXIT_PIPE_GRACE);

    loop {
        if stdout_done.is_some() && stderr_done.is_some() {
            guard.disarm_pgid();
            return (
                PipeDrainOutcome::Completed {
                    stdout: stdout_done.unwrap_or_default(),
                    stderr: stderr_done.unwrap_or_default(),
                },
                false,
            );
        }

        let quick_sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(quick_deadline));
        tokio::select! {
            () = cancel.cancelled() => {
                let signaled = signal_lingering_pgid(pgid);
                guard.disarm_pgid();
                stdout_reader.abort();
                stderr_reader.abort();
                return (PipeDrainOutcome::Cancelled, signaled);
            }
            () = quick_sleep => {
                break;
            }
            res = &mut stdout_reader.task, if stdout_done.is_none() => {
                stdout_done = Some(res.unwrap_or_else(|_| stdout_reader.snapshot()));
            }
            res = &mut stderr_reader.task, if stderr_done.is_none() => {
                stderr_done = Some(res.unwrap_or_else(|_| stderr_reader.snapshot()));
            }
        }
    }

    // 管道在短等待后仍未关闭，说明有后台孙进程继续持有写端：清理进程组后再等待至 deadline。
    let signaled = signal_lingering_pgid(pgid);
    guard.disarm_pgid();

    let outcome = drain_remaining_pipes_with_deadline(
        stdout_reader,
        stderr_reader,
        stdout_done,
        stderr_done,
        deadline,
        cancel,
    )
    .await;
    (outcome, signaled)
}

fn signal_lingering_pgid(
    #[cfg_attr(not(unix), allow(unused_variables))] pgid: Option<u32>,
) -> bool {
    #[cfg(unix)]
    if let Some(pid) = pgid {
        send_pgid_signal_sync(pid, rustix::process::Signal::TERM);
        send_pgid_signal_sync(pid, rustix::process::Signal::KILL);
        return true;
    }
    false
}

async fn drain_remaining_pipes_with_deadline(
    mut stdout_reader: PipeReaderHandle,
    mut stderr_reader: PipeReaderHandle,
    mut stdout_done: Option<String>,
    mut stderr_done: Option<String>,
    deadline: Instant,
    cancel: &CancellationToken,
) -> PipeDrainOutcome {
    let deadline_sleep = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline));
    tokio::pin!(deadline_sleep);

    loop {
        if stdout_done.is_some() && stderr_done.is_some() {
            return PipeDrainOutcome::Completed {
                stdout: stdout_done.unwrap_or_default(),
                stderr: stderr_done.unwrap_or_default(),
            };
        }

        tokio::select! {
            () = cancel.cancelled() => {
                stdout_reader.abort();
                stderr_reader.abort();
                return PipeDrainOutcome::Cancelled;
            }
            () = &mut deadline_sleep => {
                let stdout = stdout_done.unwrap_or_else(|| stdout_reader.abort_and_snapshot());
                let stderr = stderr_done.unwrap_or_else(|| stderr_reader.abort_and_snapshot());
                return PipeDrainOutcome::TimedOut { stdout, stderr };
            }
            res = &mut stdout_reader.task, if stdout_done.is_none() => {
                stdout_done = Some(res.unwrap_or_else(|_| stdout_reader.snapshot()));
            }
            res = &mut stderr_reader.task, if stderr_done.is_none() => {
                stderr_done = Some(res.unwrap_or_else(|_| stderr_reader.snapshot()));
            }
        }
    }
}

#[cfg(unix)]
fn send_pgid_signal_sync(pid: u32, signal: rustix::process::Signal) {
    let Ok(raw_pid) = i32::try_from(pid) else {
        return;
    };
    let Some(typed_pid) = rustix::process::Pid::from_raw(raw_pid) else {
        return;
    };
    let _ = rustix::process::kill_process_group(typed_pid, signal);
}

/// 终止子进程及其派生进程组（保持 `#![forbid(unsafe_code)]`，使用安全 `rustix::process::kill_process_group`）。
///
/// 关键不变量：`SIGTERM` 与 `SIGKILL` 全部在 `child.wait()` 回收直接子进程 **之前** 发出，
/// 因此内核保证该 PID/PGID 尚未释放，彻底消除回收后 PID 复用误杀风险。
async fn terminate_child_tree(
    child: &mut Child,
    guard: &mut ProcessGroupGuard,
    stdout_reader: &mut PipeReaderHandle,
    stderr_reader: &mut PipeReaderHandle,
    allow_grace_drain: bool,
) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        send_pgid_signal_sync(pid, rustix::process::Signal::TERM);
        if allow_grace_drain {
            // 不调用 child.wait()（避免提前回收 PID），仅短暂等待管道随优雅退出关闭
            let _ = tokio::time::timeout(Duration::from_millis(100), async {
                while !stdout_reader.task.is_finished() || !stderr_reader.task.is_finished() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
        }
        // 在 child 尚未被 wait() 回收前补发 SIGKILL 清理整个进程组（零 PID 复用竞态）
        send_pgid_signal_sync(pid, rustix::process::Signal::KILL);
    }

    guard.disarm_pgid();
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
