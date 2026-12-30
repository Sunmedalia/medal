//! 后台沙箱 Shell 生命周期管理（`shell_bg_start` / `shell_bg_poll` / `shell_bg_stop`）。
//!
//! # 安全与资源约束
//! 1. 所有后台进程 100% 经由注入的 [`medal_core::ExecutionSandbox::exec_streaming`] 启动，
//!    自动继承 macOS Seatbelt / Linux `bwrap` 隔离、工作区边界、网络开关与 Unix 独立进程组；
//! 2. 每会话最多 4 个并发运行中后台任务，单流环形缓冲直接限额 256 KiB（避免额外 2 MiB 双缓冲），最长运行 30 分钟；
//! 3. 会话退出或管理器 `Drop` 时触发根 [`CancellationToken`] 级联取消，并发回收所有后台进程组。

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
use regex::Regex;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::{Mutex, Notify};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::shell::{apply_non_interactive_env_defaults, preferred_shell};
use crate::util::map_sandbox_err;

const MAX_CONCURRENT_BG_JOBS: usize = 4;
const MAX_RETAINED_BG_JOBS: usize = 32;
const BG_STREAM_BUFFER_BYTES: usize = 256 * 1024;
const DEFAULT_BG_TIMEOUT_SECS: u64 = 300;
const MAX_BG_TIMEOUT_SECS: u64 = 1_800;
const DEFAULT_POLL_MAX_BYTES: usize = 16 * 1024;
const MAX_POLL_MAX_BYTES: usize = 64 * 1024;
const MAX_POLL_WAIT_SECS: u64 = 30;
const MAX_POLL_WAIT_MS: u64 = MAX_POLL_WAIT_SECS * 1_000;
const DEFAULT_WAIT_CONDITION_MS: u64 = 10_000;
/// `wait_for_pattern` 增量扫描时的前向重叠窗口，覆盖跨分块拆分的单行/多字符模式同时避免 O(N²) 整缓冲重扫。
const PATTERN_SCAN_OVERLAP_BYTES: usize = 4 * 1024;
/// 并发回收后台进程组的等待窗口（高于 `terminate_child_tree` ~900ms 清理耗时）。
const STOP_ALL_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const STOP_ONE_WAIT_TIMEOUT: Duration = Duration::from_secs(2);

/// 后台 Shell 任务的轻量状态摘要（供 TUI 状态栏、`/bg` 命令与单测查询）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundJobSummary {
    /// 任务唯一标识（如 `bg_1`）。
    pub id: String,
    /// 原始执行命令。
    pub command: String,
    /// 工作目录相对路径。
    pub cwd: String,
    /// 当前状态标签（如 `running`、`exited(0)`、`stopped`、`timed_out`）。
    pub status: String,
    /// 任务是否仍在运行中。
    pub running: bool,
    /// 任务运行耗时（毫秒；结束后冻结在完成时刻，不再继续增长）。
    pub elapsed_ms: u64,
}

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
    /// 当前保存在缓冲中的有效字节（按 UTF-8 字符边界裁齐，严格有界于 `BG_STREAM_BUFFER_BYTES`）。
    buf: String,
    /// 消费者上次 `poll` 读取到的全局偏移。
    cursor: usize,
}

impl StreamRing {
    /// 直接将增量片段写入有界环形缓冲：若单次写入超过上限仅保留尾缀，杜绝临时大缓冲翻倍分配。
    fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        if text.len() >= BG_STREAM_BUFFER_BYTES {
            let mut keep_from = text.len() - BG_STREAM_BUFFER_BYTES;
            while keep_from < text.len() && !text.is_char_boundary(keep_from) {
                keep_from += 1;
            }
            let skipped = self.buf.len().saturating_add(keep_from);
            self.base_offset = self.base_offset.saturating_add(skipped);
            self.buf.clear();
            self.buf.push_str(&text[keep_from..]);
            return;
        }

        let projected = self.buf.len().saturating_add(text.len());
        if projected > BG_STREAM_BUFFER_BYTES {
            let excess = projected - BG_STREAM_BUFFER_BYTES;
            let mut drop_at = excess.min(self.buf.len());
            while drop_at < self.buf.len() && !self.buf.is_char_boundary(drop_at) {
                drop_at += 1;
            }
            self.buf.drain(..drop_at);
            self.base_offset = self.base_offset.saturating_add(drop_at);
        }
        self.buf.push_str(text);
    }

    fn end_offset(&self) -> usize {
        self.base_offset.saturating_add(self.buf.len())
    }

    fn has_unread(&self) -> bool {
        self.end_offset() > self.cursor
    }

    fn tail_slice(&self, tail_bytes: usize) -> &str {
        if self.buf.is_empty() || tail_bytes == 0 {
            return "";
        }
        let mut start = self.buf.len().saturating_sub(tail_bytes);
        while start < self.buf.len() && !self.buf.is_char_boundary(start) {
            start += 1;
        }
        &self.buf[start..]
    }

    /// 拷贝待扫描的增量输出片段（带小幅前向重叠窗口以覆盖跨块拆分的模式），
    /// 并推进 `scan_pos`，使调用方可以在释放 `StdMutex` 后执行正则匹配，杜绝持锁 O(N²) 重扫。
    fn extract_scan_slice(
        &self,
        scan_pos: &mut Option<usize>,
        tail_bytes: Option<usize>,
    ) -> String {
        let end = self.end_offset();
        if *scan_pos == Some(end) {
            return String::new();
        }
        if let Some(tail) = tail_bytes {
            *scan_pos = Some(end);
            return self.tail_slice(tail).to_owned();
        }
        let unread_start = self.cursor.max(self.base_offset);
        let global_start = match *scan_pos {
            Some(prev_end) => prev_end
                .saturating_sub(PATTERN_SCAN_OVERLAP_BYTES)
                .max(unread_start),
            None => unread_start,
        };
        *scan_pos = Some(end);
        let mut rel_start = global_start.saturating_sub(self.base_offset);
        while rel_start < self.buf.len() && !self.buf.is_char_boundary(rel_start) {
            rel_start += 1;
        }
        if rel_start >= self.buf.len() {
            String::new()
        } else {
            self.buf[rel_start..].to_owned()
        }
    }

    /// 读取输出：支持 `tail_bytes` 读尾缀与 `peek` 不推进游标，返回 `(text, dropped_bytes)`。
    fn read_output(
        &mut self,
        max_bytes: usize,
        tail_bytes: Option<usize>,
        peek: bool,
    ) -> (String, usize) {
        if let Some(tail) = tail_bytes {
            let effective = tail.min(max_bytes);
            let chunk = self.tail_slice(effective).to_owned();
            if !peek {
                self.cursor = self.base_offset.saturating_add(self.buf.len());
            }
            return (chunk, 0);
        }

        let mut dropped = 0usize;
        let effective_cursor = if self.cursor < self.base_offset {
            dropped = self.base_offset - self.cursor;
            if !peek {
                self.cursor = self.base_offset;
            }
            self.base_offset
        } else {
            self.cursor
        };

        let rel_start = effective_cursor.saturating_sub(self.base_offset);
        if rel_start >= self.buf.len() {
            return (String::new(), dropped);
        }
        let available = &self.buf[rel_start..];
        let mut take_end = available.len().min(max_bytes);
        while take_end > 0 && !available.is_char_boundary(take_end) {
            take_end -= 1;
        }
        let chunk = available[..take_end].to_owned();
        if !peek {
            self.cursor = effective_cursor.saturating_add(take_end);
        }
        (chunk, dropped)
    }
}

#[derive(Debug)]
struct BgJobBuffer {
    stdout: StreamRing,
    stderr: StreamRing,
    status: BgJobStatus,
    finished_at: Option<Instant>,
}

impl BgJobBuffer {
    fn mark_finished(&mut self, status: BgJobStatus) {
        self.status = status;
        if !self.status.is_running() && self.finished_at.is_none() {
            self.finished_at = Some(Instant::now());
        }
    }

    fn elapsed_since(&self, started_at: Instant) -> Duration {
        self.finished_at.map_or_else(
            || started_at.elapsed(),
            |done| done.saturating_duration_since(started_at),
        )
    }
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

struct PollRequest<'a> {
    job_id: Option<&'a str>,
    wait_duration: Duration,
    max_bytes: usize,
    tail_bytes: Option<usize>,
    peek: bool,
    filter: Option<Regex>,
    wait_for_pattern: Option<Regex>,
    wait_for_exit: bool,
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

    /// 并发停止并尽力等待全部现有后台任务退出（建议在会话关闭、`/new` 或 `/resume` 切换时调用）。
    ///
    /// 设计意图：绝不取消 `self.root_cancel`（仅留给 `Drop` 使用），确保 `stop_all()` 后
    /// 同一会话管理器仍可继续正常启动新的后台任务。
    pub async fn stop_all(&self) {
        let (handles, job_states) = {
            let mut jobs = self.jobs.lock().await;
            let mut handles = Vec::new();
            let mut job_states = Vec::new();
            for job in jobs.iter_mut() {
                job.cancel.cancel();
                job_states.push((Arc::clone(&job.buffer), Arc::clone(&job.notify)));
                if let Some(handle) = job.join.take() {
                    handles.push(handle);
                }
            }
            (handles, job_states)
        };

        if !handles.is_empty() {
            let abort_handles: Vec<_> = handles.iter().map(JoinHandle::abort_handle).collect();
            let mut join_set = JoinSet::new();
            for handle in handles {
                join_set.spawn(async move {
                    let _ = handle.await;
                });
            }
            let timed_out = tokio::time::timeout(STOP_ALL_WAIT_TIMEOUT, async {
                while join_set.join_next().await.is_some() {}
            })
            .await
            .is_err();
            if timed_out {
                join_set.abort_all();
                for abort_handle in abort_handles {
                    abort_handle.abort();
                }
            }
        }

        for (buffer, notify) in job_states {
            let mut marked = false;
            if let Ok(mut guard) = buffer.lock()
                && guard.status.is_running()
            {
                guard.mark_finished(BgJobStatus::Stopped);
                marked = true;
            }
            if marked {
                notify.notify_waiters();
            }
        }
    }

    /// 返回当前仍在运行中的后台任务数量（用于状态提示与测试校验）。
    pub async fn active_count(&self) -> usize {
        let jobs = self.jobs.lock().await;
        jobs.iter()
            .filter(|j| j.buffer.lock().is_ok_and(|buf| buf.status.is_running()))
            .count()
    }

    /// 返回当前仍在运行中的后台任务数量（[`Self::active_count`] 的语义化别名）。
    pub async fn running_count(&self) -> usize {
        self.active_count().await
    }

    /// 返回当前仍在运行中的后台任务摘要列表（供 TUI 状态栏与 `/bg` 展示）。
    pub async fn active_summary(&self) -> Vec<BackgroundJobSummary> {
        self.list_summaries()
            .await
            .into_iter()
            .filter(|s| s.running)
            .collect()
    }

    /// 返回本会话保留的全部后台任务摘要（含运行中与已结束任务，已结束任务的 `elapsed_ms` 保持冻结）。
    pub async fn list_summaries(&self) -> Vec<BackgroundJobSummary> {
        let jobs = self.jobs.lock().await;
        jobs.iter()
            .map(|job| {
                let (status, running, elapsed) = job.buffer.lock().map_or_else(
                    |_| ("unknown".to_owned(), false, job.started_at.elapsed()),
                    |b| {
                        (
                            b.status.label(),
                            b.status.is_running(),
                            b.elapsed_since(job.started_at),
                        )
                    },
                );
                BackgroundJobSummary {
                    id: job.id.clone(),
                    command: job.command.clone(),
                    cwd: job.cwd.clone(),
                    status,
                    running,
                    elapsed_ms: duration_to_ms(elapsed),
                }
            })
            .collect()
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
            finished_at: None,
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

            // 仅通过 on_chunk 流式写入有界环形缓冲，忽略返回的汇总缓冲以立即释放内存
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
                guard.mark_finished(final_status);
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
        req: PollRequest<'_>,
        cancel: &CancellationToken,
    ) -> Result<String, ToolError> {
        let Some(target_id) = req.job_id.map(str::trim).filter(|s| !s.is_empty()) else {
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

        let mut stdout_scan_pos: Option<usize> = None;
        let mut stderr_scan_pos: Option<usize> = None;
        let pattern_matched_in_wait = if req.wait_duration.is_zero() {
            false
        } else {
            wait_for_poll_condition(
                &buffer,
                &notify,
                &req,
                &mut stdout_scan_pos,
                &mut stderr_scan_pos,
                cancel,
            )
            .await?
        };

        let (status, elapsed, final_scan, raw_stdout, stdout_dropped, raw_stderr, stderr_dropped) = {
            let mut guard = buffer.lock().map_err(|_| ToolError::ExecutionFailed {
                message: "background job buffer lock poisoned".to_owned(),
            })?;
            let pending_scan = if req.wait_for_pattern.is_some() && !pattern_matched_in_wait {
                Some((
                    guard
                        .stdout
                        .extract_scan_slice(&mut stdout_scan_pos, req.tail_bytes),
                    guard
                        .stderr
                        .extract_scan_slice(&mut stderr_scan_pos, req.tail_bytes),
                ))
            } else {
                None
            };
            let (out, out_drop) = guard
                .stdout
                .read_output(req.max_bytes, req.tail_bytes, req.peek);
            let (err, err_drop) = guard
                .stderr
                .read_output(req.max_bytes, req.tail_bytes, req.peek);
            (
                guard.status.clone(),
                guard.elapsed_since(started_at),
                pending_scan,
                out,
                out_drop,
                err,
                err_drop,
            )
        };

        let pattern_matched = req.wait_for_pattern.as_ref().map(|pat| {
            pattern_matched_in_wait
                || final_scan.is_some_and(|(out_chunk, err_chunk)| {
                    (!out_chunk.is_empty() && pat.is_match(&out_chunk))
                        || (!err_chunk.is_empty() && pat.is_match(&err_chunk))
                })
        });

        let stdout = apply_line_filter(&raw_stdout, req.filter.as_ref());
        let stderr = apply_line_filter(&raw_stderr, req.filter.as_ref());

        Ok(format_poll_report(&PollReportData {
            job_id: target_id,
            status: &status,
            elapsed,
            command: &command,
            stdout: &stdout,
            stdout_dropped,
            stderr: &stderr,
            stderr_dropped,
            peek: req.peek,
            tail_mode: req.tail_bytes.is_some(),
            filtered: req.filter.is_some(),
            pattern_matched,
        }))
    }

    async fn stop_job(&self, job_id: &str) -> Result<String, ToolError> {
        let target_id = job_id.trim();
        let (buffer, notify, join, command, started_at) = {
            let mut jobs = self.jobs.lock().await;
            let job = jobs.iter_mut().find(|j| j.id == target_id).ok_or_else(|| {
                ToolError::InvalidInput {
                    message: format!("unknown background job '{target_id}'"),
                }
            })?;
            job.cancel.cancel();
            (
                Arc::clone(&job.buffer),
                Arc::clone(&job.notify),
                job.join.take(),
                job.command.clone(),
                job.started_at,
            )
        };

        if let Some(handle) = join {
            let abort_handle = handle.abort_handle();
            if tokio::time::timeout(STOP_ONE_WAIT_TIMEOUT, handle)
                .await
                .is_err()
            {
                abort_handle.abort();
            }
        }

        let (marked_stopped, status, elapsed, stdout, stdout_dropped, stderr, stderr_dropped) = {
            let mut guard = buffer.lock().map_err(|_| ToolError::ExecutionFailed {
                message: "background job buffer lock poisoned".to_owned(),
            })?;
            let mut marked = false;
            if guard.status.is_running() {
                guard.mark_finished(BgJobStatus::Stopped);
                marked = true;
            }
            let (out, out_drop) = guard
                .stdout
                .read_output(DEFAULT_POLL_MAX_BYTES, None, false);
            let (err, err_drop) = guard
                .stderr
                .read_output(DEFAULT_POLL_MAX_BYTES, None, false);
            (
                marked,
                guard.status.clone(),
                guard.elapsed_since(started_at),
                out,
                out_drop,
                err,
                err_drop,
            )
        };
        if marked_stopped {
            notify.notify_waiters();
        }

        Ok(format_poll_report(&PollReportData {
            job_id: target_id,
            status: &status,
            elapsed,
            command: &command,
            stdout: &stdout,
            stdout_dropped,
            stderr: &stderr,
            stderr_dropped,
            peek: false,
            tail_mode: false,
            filtered: false,
            pattern_matched: None,
        }))
    }

    async fn format_job_list(&self) -> String {
        let summaries = self.list_summaries().await;
        if summaries.is_empty() {
            return "No background shell jobs in this session.".to_owned();
        }
        let mut out = format!("Background shell jobs ({}):\n", summaries.len());
        for job in summaries {
            let _ = writeln!(
                out,
                "- {} [{}] ({}ms, cwd={}): {}",
                job.id, job.status, job.elapsed_ms, job.cwd, job.command
            );
        }
        out.trim_end().to_owned()
    }
}

/// 按统一截止时间等待：支持普通增量等待、`wait_for_pattern`、`wait_for_exit` 并全程响应 `cancel`。
///
/// 必须在加锁检查条件前 `enable()` 注册 waiter 以杜绝 lost-wakeup 竞态；
/// 对 `wait_for_pattern` 仅拷贝增量片段出锁后再运行正则，避免持 `StdMutex` 发生 O(N²) 重扫。
async fn wait_for_poll_condition(
    buffer: &StdMutex<BgJobBuffer>,
    notify: &Notify,
    req: &PollRequest<'_>,
    stdout_scan_pos: &mut Option<usize>,
    stderr_scan_pos: &mut Option<usize>,
    cancel: &CancellationToken,
) -> Result<bool, ToolError> {
    let deadline = tokio::time::Instant::now() + req.wait_duration;
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let (satisfied, pending_scan) = {
            let Ok(guard) = buffer.lock() else {
                return Ok(false);
            };
            if !guard.status.is_running() {
                (true, None)
            } else if req.wait_for_exit {
                (false, None)
            } else if req.wait_for_pattern.is_some() {
                let out_chunk = guard
                    .stdout
                    .extract_scan_slice(stdout_scan_pos, req.tail_bytes);
                let err_chunk = guard
                    .stderr
                    .extract_scan_slice(stderr_scan_pos, req.tail_bytes);
                (false, Some((out_chunk, err_chunk)))
            } else {
                (guard.stdout.has_unread() || guard.stderr.has_unread(), None)
            }
        };

        if satisfied {
            return Ok(false);
        }
        if let (Some(pat), Some((out_chunk, err_chunk))) = (&req.wait_for_pattern, pending_scan)
            && ((!out_chunk.is_empty() && pat.is_match(&out_chunk))
                || (!err_chunk.is_empty() && pat.is_match(&err_chunk)))
        {
            return Ok(true);
        }

        tokio::select! {
            () = cancel.cancelled() => return Err(ToolError::Cancelled),
            () = tokio::time::sleep_until(deadline) => return Ok(false),
            () = notified => {}
        }
    }
}

fn duration_to_ms(dur: Duration) -> u64 {
    u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
}

/// 编译行过滤/等待模式：优先按正则解析，若非合法正则语法则退回字面量精确子串匹配。
fn compile_regex_or_substring(raw: &str) -> Result<Regex, ToolError> {
    if raw.is_empty() {
        return Err(ToolError::InvalidInput {
            message: "filter/wait_for_pattern must not be empty".to_owned(),
        });
    }
    Regex::new(raw)
        .or_else(|_| Regex::new(&regex::escape(raw)))
        .map_err(|err| ToolError::InvalidInput {
            message: format!("invalid pattern '{raw}': {err}"),
        })
}

fn apply_line_filter(text: &str, filter: Option<&Regex>) -> String {
    let Some(re) = filter else {
        return text.to_owned();
    };
    if text.is_empty() {
        return String::new();
    }
    text.lines()
        .filter(|line| re.is_match(line))
        .collect::<Vec<_>>()
        .join("\n")
}

struct PollReportData<'a> {
    job_id: &'a str,
    status: &'a BgJobStatus,
    elapsed: Duration,
    command: &'a str,
    stdout: &'a str,
    stdout_dropped: usize,
    stderr: &'a str,
    stderr_dropped: usize,
    peek: bool,
    tail_mode: bool,
    filtered: bool,
    pattern_matched: Option<bool>,
}

fn format_poll_report(data: &PollReportData<'_>) -> String {
    let elapsed_ms = duration_to_ms(data.elapsed);
    let mut out = format!(
        "job_id: {}\nstatus: {}\nelapsed_ms: {elapsed_ms}\ncommand: {}",
        data.job_id,
        data.status.label(),
        data.command
    );
    if let Some(matched) = data.pattern_matched {
        let _ = write!(out, "\npattern_matched: {matched}");
    }
    let stream_tag = match (data.tail_mode, data.peek) {
        (true, true) => "tail, peek",
        (true, false) => "tail",
        (false, true) => "peek",
        (false, false) => "new",
    };
    if data.stdout_dropped > 0 {
        let _ = write!(
            out,
            "\n[stdout ring buffer dropped {} oldest bytes]",
            data.stdout_dropped
        );
    }
    if !data.stdout.is_empty() {
        let _ = write!(
            out,
            "\n--- stdout ({stream_tag}) ---\n{}",
            data.stdout.trim_end()
        );
    }
    if data.stderr_dropped > 0 {
        let _ = write!(
            out,
            "\n[stderr ring buffer dropped {} oldest bytes]",
            data.stderr_dropped
        );
    }
    if !data.stderr.is_empty() {
        let _ = write!(
            out,
            "\n--- stderr ({stream_tag}) ---\n{}",
            data.stderr.trim_end()
        );
    }
    if data.stdout.is_empty() && data.stderr.is_empty() {
        if data.filtered {
            out.push_str("\n(no matching output)");
        } else {
            out.push_str("\n(no new output)");
        }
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
        let mut env = BTreeMap::new();
        apply_non_interactive_env_defaults(&mut env);
        let spec = CommandSpec {
            program: preferred_shell().to_owned(),
            args: vec!["-c".to_owned(), command.clone()],
            cwd: safe_cwd,
            env,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_ring_supports_peek_tail_and_oversized_chunk_direct_trim() {
        let mut ring = StreamRing::default();
        ring.push("line1\nline2\nline3\n");

        // peek 不推进游标
        let (peeked, dropped) = ring.read_output(1024, None, true);
        assert_eq!(peeked, "line1\nline2\nline3\n");
        assert_eq!(dropped, 0);
        assert!(ring.has_unread());

        // tail_bytes + peek 读取尾缀且不推进游标
        let (tail_peek, _) = ring.read_output(1024, Some(6), true);
        assert_eq!(tail_peek, "line3\n");
        assert!(ring.has_unread());

        // 非 peek 正常推进游标
        let (consumed, _) = ring.read_output(1024, None, false);
        assert_eq!(consumed, "line1\nline2\nline3\n");
        assert!(!ring.has_unread());

        // 超大单块直接裁至 BG_STREAM_BUFFER_BYTES 尾部而不超限
        let huge = format!("{}{}", "x".repeat(BG_STREAM_BUFFER_BYTES + 100), "TAIL");
        ring.push(&huge);
        assert!(ring.buf.len() <= BG_STREAM_BUFFER_BYTES);
        assert!(ring.buf.ends_with("TAIL"));
    }

    #[test]
    fn stream_ring_extract_scan_slice_is_incremental_with_overlap() {
        let mut ring = StreamRing::default();
        let mut scan_pos = None;

        // 写入大段前置数据 + 跨分块拆分的模式前缀
        ring.push(&"a".repeat(20_000));
        ring.push("READ");
        let first = ring.extract_scan_slice(&mut scan_pos, None);
        assert_eq!(first.len(), 20_004);
        assert_eq!(scan_pos, Some(20_004));

        // 无新增数据时返回空串，避免重复拷贝/重扫
        assert!(ring.extract_scan_slice(&mut scan_pos, None).is_empty());

        // 追加剩余模式后缀：只拷贝重叠窗口 + 新片段，而非整段 20 KiB
        ring.push("Y port=8080\n");
        let second = ring.extract_scan_slice(&mut scan_pos, None);
        assert!(second.contains("READY port=8080"));
        assert!(second.len() <= PATTERN_SCAN_OVERLAP_BYTES + 32);
    }
}
