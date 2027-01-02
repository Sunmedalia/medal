//! 后台沙箱 Shell 生命周期管理（`shell_bg_start` / `shell_bg_poll` / `shell_bg_stop`）。
//!
//! # 安全与资源约束
//! 1. 所有后台进程 100% 经由注入的 [`medal_core::ExecutionSandbox::exec_streaming`] 启动，
//!    自动继承 macOS Seatbelt / Linux `bwrap` 隔离、工作区边界、网络开关与 Unix 独立进程组；
//! 2. 每会话最多 4 个并发运行中后台任务，单流环形缓冲直接限额 256 KiB（避免额外 2 MiB 双缓冲），最长运行 30 分钟；
//! 3. 会话退出或管理器 `Drop` 时触发根 [`CancellationToken`] 级联取消，并发回收所有后台进程组。

mod ring;
#[cfg(test)]
mod tests;
mod tools;

use std::collections::VecDeque;
use std::fmt::{self, Write as _};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use medal_core::{CommandSpec, ExecutionSandbox, SandboxError, ToolError};
use tokio::sync::{Mutex, Notify};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use ring::{
    BgJobBuffer, BgJobStatus, PollReportData, PollRequest, StreamRing, apply_line_filter,
    duration_to_ms, format_poll_report, wait_for_poll_condition,
};

pub use tools::{
    ShellBgPollArgs, ShellBgPollTool, ShellBgStartArgs, ShellBgStartTool, ShellBgStopArgs,
    ShellBgStopTool,
};

const MAX_CONCURRENT_BG_JOBS: usize = 4;
const MAX_RETAINED_BG_JOBS: usize = 32;
const DEFAULT_POLL_MAX_BYTES: usize = 16 * 1024;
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

    /// 读取指定后台任务的最近有界输出尾缀 `(stdout, stderr)`，不推进增量轮询游标。
    pub async fn peek_output(
        &self,
        job_id: &str,
        max_bytes: usize,
    ) -> Result<(String, String), ToolError> {
        let target_id = job_id.trim();
        if target_id.is_empty() {
            return Err(ToolError::InvalidInput {
                message: "job_id must not be empty".to_owned(),
            });
        }
        let buffer = {
            let jobs = self.jobs.lock().await;
            let job =
                jobs.iter()
                    .find(|j| j.id == target_id)
                    .ok_or_else(|| ToolError::InvalidInput {
                        message: format!("unknown background job '{target_id}'"),
                    })?;
            Arc::clone(&job.buffer)
        };
        let mut guard = buffer.lock().map_err(|_| ToolError::ExecutionFailed {
            message: "background job buffer lock poisoned".to_owned(),
        })?;
        let (stdout, _) = guard.stdout.read_output(max_bytes, Some(max_bytes), true);
        let (stderr, _) = guard.stderr.read_output(max_bytes, Some(max_bytes), true);
        Ok((stdout, stderr))
    }

    /// 终止指定后台任务并返回其最终状态与剩余输出报告。
    pub async fn stop_job(&self, job_id: &str) -> Result<String, ToolError> {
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

#[cfg(test)]
mod manager_tests {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    use async_trait::async_trait;
    use medal_core::{
        CommandOutput, CommandSandboxOverrides, CommandSpec, ExecutionSandbox, PathAccess,
        SandboxError,
    };
    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::ring::PollRequest;
    use super::*;

    struct FakeBgSandbox {
        release: Arc<Notify>,
    }

    #[async_trait]
    impl ExecutionSandbox for FakeBgSandbox {
        fn validate_path(&self, path: &Path, _access: PathAccess) -> Result<PathBuf, SandboxError> {
            Ok(path.to_path_buf())
        }

        async fn exec(
            &self,
            _spec: CommandSpec,
            _cancel: CancellationToken,
        ) -> Result<CommandOutput, SandboxError> {
            Ok(CommandOutput {
                exit_code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
            })
        }

        async fn exec_streaming(
            &self,
            spec: CommandSpec,
            cancel: CancellationToken,
            on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync>,
        ) -> Result<CommandOutput, SandboxError> {
            if spec.program == "emit-and-wait" {
                on_chunk(false, "alpha-1\nbeta-2\ngamma-3\n");
                on_chunk(true, "warn-1\nerr-2\n");
                tokio::select! {
                    () = cancel.cancelled() => Err(SandboxError::Cancelled),
                    () = self.release.notified() => Ok(CommandOutput {
                        exit_code: Some(0),
                        stdout: String::new(),
                        stderr: String::new(),
                        timed_out: false,
                    }),
                }
            } else {
                Ok(CommandOutput {
                    exit_code: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                    timed_out: false,
                })
            }
        }
    }

    fn dummy_spec(program: &str) -> CommandSpec {
        CommandSpec {
            program: program.to_owned(),
            args: Vec::new(),
            cwd: PathBuf::from("."),
            env: BTreeMap::new(),
            timeout: Duration::from_secs(30),
            allow_network: false,
            bypass_sandbox: false,
            sandbox_overrides: CommandSandboxOverrides::default(),
        }
    }

    #[tokio::test]
    async fn peek_output_returns_bounded_tail_without_mutating_poll_cursors_and_stop_job_works() {
        let manager = BackgroundShellManager::new();
        let release = Arc::new(Notify::new());
        let sandbox: Arc<dyn ExecutionSandbox> = Arc::new(FakeBgSandbox {
            release: Arc::clone(&release),
        });

        let job_id = manager
            .start_job(
                sandbox,
                dummy_spec("emit-and-wait"),
                "emit-and-wait".to_owned(),
                ".".to_owned(),
            )
            .await
            .expect("start fake bg job");

        // Wait briefly until streamed chunks land in the ring buffers.
        let mut peeked = (String::new(), String::new());
        for _ in 0..40 {
            peeked = manager
                .peek_output(&job_id, 1024)
                .await
                .expect("peek output");
            if !peeked.0.is_empty() && !peeked.1.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(peeked.0, "alpha-1\nbeta-2\ngamma-3\n");
        assert_eq!(peeked.1, "warn-1\nerr-2\n");

        // Bounded tail returns only trailing bytes.
        let (out_tail, err_tail) = manager
            .peek_output(&job_id, 8)
            .await
            .expect("bounded tail peek");
        assert_eq!(out_tail, "gamma-3\n");
        assert_eq!(err_tail, "1\nerr-2\n");

        // Polling afterward must still observe the full unread stream (cursors untouched).
        let report = manager
            .poll_job(
                PollRequest {
                    job_id: Some(&job_id),
                    wait_duration: Duration::ZERO,
                    max_bytes: 1024,
                    tail_bytes: None,
                    peek: false,
                    filter: None,
                    wait_for_pattern: None,
                    wait_for_exit: false,
                },
                &CancellationToken::new(),
            )
            .await
            .expect("poll after peek");
        assert!(report.contains("alpha-1\nbeta-2\ngamma-3"));
        assert!(report.contains("warn-1\nerr-2"));

        // Unknown job returns InvalidInput.
        assert!(matches!(
            manager.peek_output("bg_missing", 64).await,
            Err(ToolError::InvalidInput { .. })
        ));

        // Public stop_job terminates the running job cleanly.
        let stopped_report = manager.stop_job(&job_id).await.expect("stop running job");
        assert!(
            stopped_report.contains("status: stopped"),
            "{stopped_report}"
        );
        assert_eq!(manager.active_count().await, 0);
    }
}
