//! 跨平台子进程托管运行器：并发排空 `stdout`/`stderr` 防管道死锁、安全进程组回收、
//! RAII `Drop` 守卫与零 `unsafe` 资源限额包装。

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use medal_core::{CommandOutput, ProcessIoOptions, SandboxError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::task::{AbortHandle, JoinHandle};
use tokio_util::sync::CancellationToken;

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

// 每条管道分别限制原始字节数，超过上限仍持续排空，避免子进程阻塞。
const PIPE_LIMIT: usize = 1024 * 1024;

struct PipeBuffer {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    dropped: usize,
}

impl PipeBuffer {
    fn new() -> Self {
        Self {
            head: Vec::new(),
            tail: VecDeque::new(),
            dropped: 0,
        }
    }

    fn push(&mut self, incoming: &[u8]) {
        let n = incoming.len();
        let take = n.min(PIPE_LIMIT / 2 - self.head.len());
        self.head.extend_from_slice(&incoming[..take]);
        let excess = (self.tail.len() + n - take).saturating_sub(PIPE_LIMIT / 2);
        self.tail.drain(..excess);
        self.dropped = self.dropped.saturating_add(excess);
        self.tail.extend(&incoming[take..n]);
    }

    fn render_snapshot(&self) -> String {
        let mut head = self.head.clone();
        let mut tail = self.tail.clone();
        if self.dropped > 0 {
            trim_incomplete_utf8_suffix(&mut head);
            while tail.front().is_some_and(|&b| (b & 0xC0) == 0x80) {
                tail.pop_front();
            }
            head.extend_from_slice(
                format!("\n[pipe truncated: {} bytes omitted]\n", self.dropped).as_bytes(),
            );
        }
        head.extend(tail);
        String::from_utf8_lossy(&head).into_owned()
    }
}

struct PipeReaderHandle {
    task: JoinHandle<String>,
    buffer: Arc<Mutex<PipeBuffer>>,
}

impl PipeReaderHandle {
    fn abort(&self) {
        self.task.abort();
    }

    fn snapshot(&self) -> String {
        self.buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .render_snapshot()
    }

    fn abort_and_snapshot(self) -> String {
        self.task.abort();
        self.snapshot()
    }
}

fn spawn_pipe_reader<R>(
    maybe_pipe: Option<R>,
    is_stderr: bool,
    on_chunk: Option<OutputChunkCallback>,
) -> PipeReaderHandle
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let buffer = Arc::new(Mutex::new(PipeBuffer::new()));
    let buf_clone = Arc::clone(&buffer);
    let task = tokio::spawn(async move {
        let Some(mut pipe) = maybe_pipe else {
            return String::new();
        };
        let mut chunk = [0_u8; 8192];
        let mut pending_utf8 = Vec::new();
        while let Ok(n) = pipe.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            if let Some(cb) = &on_chunk {
                emit_utf8_stream_chunk(&mut pending_utf8, &chunk[..n], is_stderr, cb.as_ref());
            }
            let mut guard = buf_clone
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.push(&chunk[..n]);
        }
        if let Some(cb) = &on_chunk
            && !pending_utf8.is_empty()
        {
            let flushed = String::from_utf8_lossy(&pending_utf8);
            cb(is_stderr, &flushed);
        }
        buf_clone
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .render_snapshot()
    });
    PipeReaderHandle { task, buffer }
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

async fn collect_reader_bounded(mut reader: PipeReaderHandle, wait: Duration) -> String {
    // 进程组已清理后管道写端应迅速关闭；若超时仍未关闭，保留已缓冲的部分输出而非丢弃返回空串
    if let Ok(res) = tokio::time::timeout(wait, &mut reader.task).await {
        res.unwrap_or_else(|_| reader.snapshot())
    } else {
        reader.abort_and_snapshot()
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
            .task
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

    #[cfg(unix)]
    #[tokio::test]
    async fn background_grandchild_holding_stdout_does_not_hang_after_child_exit() {
        // 经典挂起绕过用例：直接子进程立即退出，但后台孙进程 `sleep 3600 &` 仍持有 stdout/stderr FD
        let start = Instant::now();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf 'hello-before-bg\\n'; sleep 3600 &"]);
        let out = run_command(cmd, Duration::from_secs(5), CancellationToken::new())
            .await
            .unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "command hung on background grandchild holding stdout"
        );
        assert_eq!(out.exit_code, Some(0));
        assert!(!out.timed_out);
        assert!(
            out.stdout.contains("hello-before-bg"),
            "expected partial output preserved, got: {:?}",
            out.stdout
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancel_terminates_background_grandchild_quickly() {
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            trigger.cancel();
        });

        let start = Instant::now();
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 3600 & wait"]);
        let res = run_command(cmd, Duration::from_secs(30), cancel).await;
        assert!(matches!(res, Err(SandboxError::Cancelled)));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_future_kills_process_group_via_raii_guard() {
        let marker = tempfile::tempdir().unwrap();
        let pid_file = marker.path().join("child.pid");
        let mut cmd = Command::new("/bin/sh");
        cmd.args([
            "-c",
            "sleep 3600 & echo $! > \"$1\"; wait",
            "sh",
            &pid_file.display().to_string(),
        ]);

        // 启动后短暂等待 pid 文件落盘，随后直接 Drop run_command Future
        let fut = run_command(cmd, Duration::from_secs(30), CancellationToken::new());
        let _ = tokio::time::timeout(Duration::from_millis(250), fut).await;

        if let Ok(raw_pid) = std::fs::read_to_string(&pid_file)
            && let Ok(grandchild_pid) = raw_pid.trim().parse::<i32>()
            && let Some(typed) = rustix::process::Pid::from_raw(grandchild_pid)
        {
            // 给内核短暂时间完成 SIGKILL 清理
            let mut dead = false;
            for _ in 0..20 {
                if rustix::process::test_kill_process(typed).is_err() {
                    dead = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                dead,
                "grandchild PID {grandchild_pid} survived ProcessGroupGuard drop"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resource_limits_enforces_max_file_size() {
        let ws = tempfile::tempdir().unwrap();
        let target = ws.path().join("too_big.bin");
        let limits = ResourceLimits {
            max_file_size_bytes: Some(1024),
            ..ResourceLimits::default()
        };
        let (prog, args) = limits.wrap_command(
            "/bin/sh",
            &[
                "-c".to_owned(),
                "dd if=/dev/zero of=\"$1\" bs=1024 count=64 2>/dev/null".to_owned(),
                "sh".to_owned(),
                target.display().to_string(),
            ],
        );
        let mut cmd = Command::new(prog);
        cmd.args(args);
        let out = run_command(cmd, Duration::from_secs(5), CancellationToken::new())
            .await
            .unwrap();
        assert_ne!(out.exit_code, Some(0));
        if let Ok(meta) = std::fs::metadata(&target) {
            assert!(
                meta.len() <= 2048,
                "expected file size capped by RLIMIT_FSIZE, got {}",
                meta.len()
            );
        }
    }

    #[tokio::test]
    async fn bounded_drain_timeout_preserves_already_buffered_partial_output() {
        use tokio::io::AsyncWriteExt;

        let (mut writer, reader) = tokio::io::duplex(4096);
        let handle = spawn_pipe_reader(Some(reader), false, None);
        writer.write_all(b"already-buffered-line\n").await.unwrap();
        writer.flush().await.unwrap();
        // 故意保持 writer 打开，模拟脱离 PGID 的孙进程永久持有管道写端
        tokio::time::sleep(Duration::from_millis(30)).await;

        let captured = collect_reader_bounded(handle, Duration::from_millis(50)).await;
        drop(writer);
        assert_eq!(captured, "already-buffered-line\n");
    }

    #[cfg(unix)]
    #[test]
    fn resource_limits_wrap_command_uses_portable_ulimit_and_exec_double_dash() {
        let limits = ResourceLimits {
            max_processes: Some(128),
            max_file_size_bytes: Some(2048),
            max_cpu_secs: Some(60),
            max_address_space_bytes: Some(1024 * 1024),
        };
        let (prog, args) = limits.wrap_command("-weird-bin", &["arg1".to_owned()]);
        assert_eq!(prog, "/bin/sh");
        assert_eq!(args[0], "-c");
        let script = &args[1];
        assert!(script.contains("ulimit -f 4 2>/dev/null || ulimit -S -f 4 2>/dev/null || true;"));
        assert!(
            script.contains("ulimit -t 60 2>/dev/null || ulimit -S -t 60 2>/dev/null || true;")
        );
        assert!(script.contains("ulimit -u 128 2>/dev/null || ulimit -p 128 2>/dev/null || true;"));
        assert!(!script.contains("(ulimit"));
        assert!(
            script.ends_with("case \"$1\" in -*) exec env -- \"$@\" ;; *) exec \"$@\" ;; esac")
        );
        assert_eq!(args[3], "-weird-bin");
        assert_eq!(args[4], "arg1");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resource_limits_silences_hard_limit_raise_error_and_execs_dash_program_safely() {
        let limits = ResourceLimits {
            max_file_size_bytes: Some(u64::MAX / 2),
            max_cpu_secs: Some(u64::MAX / 2),
            max_processes: Some(256),
            max_address_space_bytes: None,
        };
        let (prog, args) = limits.wrap_command("/bin/echo", &["hello".to_owned()]);
        let mut cmd = Command::new(prog);
        cmd.args(args);
        let out = run_command(cmd, Duration::from_secs(5), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout.trim(), "hello");
        assert!(
            out.stderr.trim().is_empty(),
            "unexpected ulimit stderr: {:?}",
            out.stderr
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn clean_exit_does_not_signal_reaped_pgid_when_pipes_close_immediately() {
        let stdout_reader = spawn_pipe_reader(Some(std::io::Cursor::new(b"ok\n")), false, None);
        let stderr_reader = spawn_pipe_reader(Some(std::io::Cursor::new(b"")), true, None);
        // 传入一个假想 PID，验证管道自然关闭时绝不会触发信号发送路径
        let mut guard = ProcessGroupGuard::new(
            Some(999_999),
            None,
            stdout_reader.task.abort_handle(),
            stderr_reader.task.abort_handle(),
        );
        let (outcome, signaled) = drain_pipes_after_clean_exit_inner(
            stdout_reader,
            stderr_reader,
            Some(999_999),
            &mut guard,
            Instant::now() + Duration::from_secs(5),
            &CancellationToken::new(),
        )
        .await;
        guard.disarm_all();
        assert!(
            !signaled,
            "clean exit with closed pipes must not signal reaped PGID"
        );
        match outcome {
            PipeDrainOutcome::Completed { stdout, stderr } => {
                assert_eq!(stdout, "ok\n");
                assert_eq!(stderr, "");
            }
            _ => panic!("expected clean completion"),
        }
    }
}
