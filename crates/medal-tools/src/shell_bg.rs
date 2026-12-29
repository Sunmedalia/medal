//! 后台沙箱 Shell 生命周期管理（`shell_bg_start` / `shell_bg_poll` / `shell_bg_stop`）。
//!
//! # 安全与资源约束
//! 1. 所有后台进程 100% 经由注入的 [`medal_core::ExecutionSandbox::exec_streaming`] 启动，
//!    自动继承 macOS Seatbelt / Linux `bwrap` 隔离、工作区边界、网络开关与 Unix 独立进程组；
//! 2. 每会话最多 4 个并发运行中后台任务，单流环形缓冲上限 256 KiB，最长运行 30 分钟；
//! 3. 会话退出或管理器 `Drop` 时触发根 [`CancellationToken`] 级联取消，强杀所有后台进程组。

use std::collections::{BTreeMap, VecDeque};
use std::fmt::{self, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use medal_core::{
    CommandSpec, ExecutionSandbox, PathAccess, SandboxError, ToolContext, ToolError, ToolOutput,
    TypedTool,
};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::shell::preferred_shell;
use crate::util::map_sandbox_err;

const MAX_CONCURRENT_BG_JOBS: usize = 4;
const MAX_RETAINED_BG_JOBS: usize = 32;
const BG_STREAM_BUFFER_BYTES: usize = 256 * 1024;
const DEFAULT_BG_TIMEOUT_SECS: u64 = 300;
const MAX_BG_TIMEOUT_SECS: u64 = 1_800;
const DEFAULT_POLL_MAX_BYTES: usize = 16 * 1024;
const MAX_POLL_MAX_BYTES: usize = 64 * 1024;
const MAX_POLL_WAIT_SECS: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
enum BgJobStatus {
    Running,
    Exited(Option<i32>),
    TimedOut,
    Stopped,
    Failed(String),
}

impl BgJobStatus {
    const fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }

    fn label(&self) -> String {
        match self {
            Self::Running => "running".to_owned(),
            Self::Exited(Some(code)) => format!("exited({code})"),
            Self::Exited(None) => "terminated_by_signal".to_owned(),
            Self::TimedOut => "timed_out".to_owned(),
            Self::Stopped => "stopped".to_owned(),
            Self::Failed(err) => format!("failed({err})"),
        }
    }
}

#[derive(Debug, Default)]
struct StreamRing {
    /// 环形缓冲起始对应的全局单调字节偏移。
    base_offset: usize,
    /// 当前保存在缓冲中的有效字节（按 UTF-8 字符边界裁齐）。
    buf: String,
    /// 消费者上次 `poll` 读取到的全局偏移。
    cursor: usize,
}

impl StreamRing {
    fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.buf.push_str(text);
        if self.buf.len() > BG_STREAM_BUFFER_BYTES {
            let excess = self.buf.len() - BG_STREAM_BUFFER_BYTES;
            let mut drop_at = excess;
            while drop_at < self.buf.len() && !self.buf.is_char_boundary(drop_at) {
                drop_at += 1;
            }
            self.buf.drain(..drop_at);
            self.base_offset = self.base_offset.saturating_add(drop_at);
        }
    }

    fn has_unread(&self) -> bool {
        self.base_offset.saturating_add(self.buf.len()) > self.cursor
    }

    /// 读取自上次游标以来的新输出，返回 `(text, dropped_bytes)`。
    fn read_unread(&mut self, max_bytes: usize) -> (String, usize) {
        let mut dropped = 0usize;
        if self.cursor < self.base_offset {
            dropped = self.base_offset - self.cursor;
            self.cursor = self.base_offset;
        }
        let rel_start = self.cursor.saturating_sub(self.base_offset);
        if rel_start >= self.buf.len() {
            return (String::new(), dropped);
        }
        let available = &self.buf[rel_start..];
        let mut take_end = available.len().min(max_bytes);
        while take_end > 0 && !available.is_char_boundary(take_end) {
            take_end -= 1;
        }
        let chunk = available[..take_end].to_owned();
        self.cursor = self.cursor.saturating_add(take_end);
        (chunk, dropped)
    }
}

#[derive(Debug)]
struct BgJobBuffer {
    stdout: StreamRing,
    stderr: StreamRing,
    status: BgJobStatus,
}

struct BgJobEntry {
    id: String,
    command: String,
    cwd: String,
    started_at: Instant,
    cancel: CancellationToken,
    buffer: Arc<StdMutex<BgJobBuffer>>,
    notify: Arc<Notify>,
    join: Option<JoinHandle<()>>,
}

/// 会话级后台 Shell 进程管理器（共享于 `shell_bg_start` / `shell_bg_poll` / `shell_bg_stop`）。
pub struct BackgroundShellManager {
    next_id: AtomicU64,
    root_cancel: CancellationToken,
    jobs: Mutex<VecDeque<BgJobEntry>>,
}

impl fmt::Debug for BackgroundShellManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackgroundShellManager")
            .field("next_id", &self.next_id.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl Default for BackgroundShellManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for BackgroundShellManager {
    fn drop(&mut self) {
        self.root_cancel.cancel();
    }
}

impl BackgroundShellManager {
    /// 创建绑定到单个会话生命周期的后台进程管理器。
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            root_cancel: CancellationToken::new(),
            jobs: Mutex::new(VecDeque::new()),
        }
    }

    /// 停止并尽力等待全部后台任务退出（建议在会话关闭、`/new` 或 `/resume` 切换时调用）。
    pub async fn stop_all(&self) {
        self.root_cancel.cancel();
        let handles: Vec<JoinHandle<()>> = {
            let mut jobs = self.jobs.lock().await;
            jobs.iter_mut()
                .filter_map(|job| {
                    job.cancel.cancel();
                    job.join.take()
                })
                .collect()
        };
        for handle in handles {
            let _ = tokio::time::timeout(Duration::from_millis(400), handle).await;
        }
    }

    /// 返回当前仍在运行中的后台任务数量（用于状态提示与测试校验）。
    pub async fn active_count(&self) -> usize {
        let jobs = self.jobs.lock().await;
        jobs.iter()
            .filter(|j| j.buffer.lock().is_ok_and(|buf| buf.status.is_running()))
            .count()
    }

    async fn start_job(
        &self,
        sandbox: Arc<dyn ExecutionSandbox>,
        spec: CommandSpec,
        command_label: String,
        cwd_label: String,
    ) -> Result<String, ToolError> {
        let mut jobs = self.jobs.lock().await;
        let running = jobs
            .iter()
            .filter(|j| j.buffer.lock().is_ok_and(|b| b.status.is_running()))
            .count();
        if running >= MAX_CONCURRENT_BG_JOBS {
            return Err(ToolError::ExecutionFailed {
                message: format!(
                    "maximum concurrent background shells ({MAX_CONCURRENT_BG_JOBS}) reached; stop an existing job with shell_bg_stop first"
                ),
            });
        }

        // 清理超量的历史已结束记录，保留运行中的任务
        while jobs.len() >= MAX_RETAINED_BG_JOBS {
            let Some(pos) = jobs
                .iter()
                .position(|j| j.buffer.lock().is_ok_and(|b| !b.status.is_running()))
            else {
                break;
            };
            let _ = jobs.remove(pos);
        }

        let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
        let id = format!("bg_{seq}");
        let cancel = self.root_cancel.child_token();
        let buffer = Arc::new(StdMutex::new(BgJobBuffer {
            stdout: StreamRing::default(),
            stderr: StreamRing::default(),
            status: BgJobStatus::Running,
        }));
        let notify = Arc::new(Notify::new());

        let task_buf = Arc::clone(&buffer);
        let task_notify = Arc::clone(&notify);
        let task_cancel = cancel.clone();
        let join = tokio::spawn(async move {
            let cb_buf = Arc::clone(&task_buf);
            let cb_notify = Arc::clone(&task_notify);
            let on_chunk = Arc::new(move |is_stderr: bool, chunk: &str| {
                if let Ok(mut guard) = cb_buf.lock() {
                    if is_stderr {
                        guard.stderr.push(chunk);
                    } else {
                        guard.stdout.push(chunk);
                    }
                }
                cb_notify.notify_waiters();
            });

            let final_status = match sandbox
                .exec_streaming(spec, task_cancel.clone(), on_chunk)
                .await
            {
                Ok(out) if out.timed_out => BgJobStatus::TimedOut,
                Ok(out) => BgJobStatus::Exited(out.exit_code),
                Err(SandboxError::Cancelled) => BgJobStatus::Stopped,
                Err(err) => BgJobStatus::Failed(err.to_string()),
            };
            if let Ok(mut guard) = task_buf.lock() {
                guard.status = final_status;
            }
            task_notify.notify_waiters();
        });

        jobs.push_back(BgJobEntry {
            id: id.clone(),
            command: command_label,
            cwd: cwd_label,
            started_at: Instant::now(),
            cancel,
            buffer,
            notify,
            join: Some(join),
        });
        Ok(id)
    }

    async fn poll_job(
        &self,
        job_id: Option<&str>,
        wait_secs: u64,
        max_bytes: usize,
        cancel: &CancellationToken,
    ) -> Result<String, ToolError> {
        let Some(target_id) = job_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(self.format_job_list().await);
        };

        let (buffer, notify, command, started_at) = {
            let jobs = self.jobs.lock().await;
            let job =
                jobs.iter()
                    .find(|j| j.id == target_id)
                    .ok_or_else(|| ToolError::InvalidInput {
                        message: format!("unknown background job '{target_id}'"),
                    })?;
            (
                Arc::clone(&job.buffer),
                Arc::clone(&job.notify),
                job.command.clone(),
                job.started_at,
            )
        };

        // 若当前没有未读输出且任务仍在运行，则按 wait_secs 阻塞等待新块或退出（响应 cancel）。
        // 关键：必须在加锁检查条件之前先 enable() 注册 waiter，杜绝检查与等待窗口间的 lost-wakeup 竞态。
        if wait_secs > 0 {
            let notified = notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let should_wait = buffer.lock().is_ok_and(|b| {
                b.status.is_running() && !b.stdout.has_unread() && !b.stderr.has_unread()
            });
            if should_wait {
                let wait_dur = Duration::from_secs(wait_secs.min(MAX_POLL_WAIT_SECS));
                tokio::select! {
                    () = cancel.cancelled() => return Err(ToolError::Cancelled),
                    () = tokio::time::sleep(wait_dur) => {}
                    () = notified => {}
                }
            }
        }

        let (status, stdout, stdout_dropped, stderr, stderr_dropped) = {
            let mut guard = buffer.lock().map_err(|_| ToolError::ExecutionFailed {
                message: "background job buffer lock poisoned".to_owned(),
            })?;
            let (out, out_drop) = guard.stdout.read_unread(max_bytes);
            let (err, err_drop) = guard.stderr.read_unread(max_bytes);
            (guard.status.clone(), out, out_drop, err, err_drop)
        };

        Ok(format_poll_report(
            target_id,
            &status,
            started_at.elapsed(),
            &command,
            &stdout,
            stdout_dropped,
            &stderr,
            stderr_dropped,
        ))
    }

    async fn stop_job(&self, job_id: &str) -> Result<String, ToolError> {
        let target_id = job_id.trim();
        let (buffer, join, command, started_at) = {
            let mut jobs = self.jobs.lock().await;
            let job = jobs.iter_mut().find(|j| j.id == target_id).ok_or_else(|| {
                ToolError::InvalidInput {
                    message: format!("unknown background job '{target_id}'"),
                }
            })?;
            job.cancel.cancel();
            (
                Arc::clone(&job.buffer),
                job.join.take(),
                job.command.clone(),
                job.started_at,
            )
        };

        if let Some(handle) = join {
            let _ = tokio::time::timeout(Duration::from_secs(1), handle).await;
        }

        let (status, stdout, stdout_dropped, stderr, stderr_dropped) = {
            let mut guard = buffer.lock().map_err(|_| ToolError::ExecutionFailed {
                message: "background job buffer lock poisoned".to_owned(),
            })?;
            if guard.status.is_running() {
                guard.status = BgJobStatus::Stopped;
            }
            let (out, out_drop) = guard.stdout.read_unread(DEFAULT_POLL_MAX_BYTES);
            let (err, err_drop) = guard.stderr.read_unread(DEFAULT_POLL_MAX_BYTES);
            (guard.status.clone(), out, out_drop, err, err_drop)
        };

        Ok(format_poll_report(
            target_id,
            &status,
            started_at.elapsed(),
            &command,
            &stdout,
            stdout_dropped,
            &stderr,
            stderr_dropped,
        ))
    }

    async fn format_job_list(&self) -> String {
        let jobs = self.jobs.lock().await;
        if jobs.is_empty() {
            return "No background shell jobs in this session.".to_owned();
        }
        let mut out = format!("Background shell jobs ({}):\n", jobs.len());
        for job in jobs.iter() {
            let status = job
                .buffer
                .lock()
                .map_or_else(|_| "unknown".to_owned(), |b| b.status.label());
            let _ = writeln!(
                out,
                "- {} [{}] ({}s, cwd={}): {}",
                job.id,
                status,
                job.started_at.elapsed().as_secs(),
                job.cwd,
                job.command
            );
        }
        out.trim_end().to_owned()
    }
}

#[allow(clippy::too_many_arguments)]
fn format_poll_report(
    job_id: &str,
    status: &BgJobStatus,
    elapsed: Duration,
    command: &str,
    stdout: &str,
    stdout_dropped: usize,
    stderr: &str,
    stderr_dropped: usize,
) -> String {
    let mut out = format!(
        "job_id: {job_id}\nstatus: {}\nelapsed_secs: {}\ncommand: {command}",
        status.label(),
        elapsed.as_secs()
    );
    if stdout_dropped > 0 {
        let _ = write!(
            out,
            "\n[stdout ring buffer dropped {stdout_dropped} oldest bytes]"
        );
    }
    if !stdout.is_empty() {
        let _ = write!(out, "\n--- stdout (new) ---\n{}", stdout.trim_end());
    }
    if stderr_dropped > 0 {
        let _ = write!(
            out,
            "\n[stderr ring buffer dropped {stderr_dropped} oldest bytes]"
        );
    }
    if !stderr.is_empty() {
        let _ = write!(out, "\n--- stderr (new) ---\n{}", stderr.trim_end());
    }
    if stdout.is_empty() && stderr.is_empty() {
        out.push_str("\n(no new output)");
    }
    out
}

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
        "Start a long-running shell command in the background inside the workspace sandbox (e.g., dev server, file watcher, long build). Returns a job_id for use with shell_bg_poll and shell_bg_stop."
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
        let spec = CommandSpec {
            program: preferred_shell().to_owned(),
            args: vec!["-c".to_owned(), command.clone()],
            cwd: safe_cwd,
            env: BTreeMap::new(),
            timeout: Duration::from_secs(timeout_secs),
            allow_network: args.allow_network.unwrap_or(false),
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
    /// Optional seconds to wait for new output or job exit before returning (default: 0, max: 30).
    #[serde(default)]
    pub wait_secs: Option<u64>,
    /// Maximum bytes to return per stream (`stdout`/`stderr`) in this poll (default: 16384, max: 65536).
    #[serde(default)]
    pub max_bytes: Option<usize>,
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
        "Poll status and new stdout/stderr output from a background shell job started with shell_bg_start, or list all session background jobs when job_id is omitted."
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
        let wait_secs = args.wait_secs.unwrap_or(0).min(MAX_POLL_WAIT_SECS);
        let max_bytes = args
            .max_bytes
            .unwrap_or(DEFAULT_POLL_MAX_BYTES)
            .clamp(256, MAX_POLL_MAX_BYTES);
        let report = self
            .manager
            .poll_job(args.job_id.as_deref(), wait_secs, max_bytes, &ctx.cancel)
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
