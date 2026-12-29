//! `shell_exec` 工具：通过注入的 [`medal_core::ExecutionSandbox`] 受控执行 Shell 命令。

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use medal_core::{
    CommandSpec, PathAccess, ProgressSender, ToolContext, ToolError, ToolOutput, TypedTool,
};
use medal_protocol::{CapabilityKind, ConcurrencySafety};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::util::map_sandbox_err;

const DEFAULT_TIMEOUT_SECS: u64 = 60;
const MAX_TIMEOUT_SECS: u64 = 600;
const PIPELINE_TIMEOUT_GRACE_SECS: u64 = 5;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(100);
const MAX_PROGRESS_LINE_BYTES: usize = 240;
const MAX_PARTIAL_BUF_BYTES: usize = 4096;

/// Strongly-typed arguments for `shell_exec`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShellExecArgs {
    /// Shell command string executed via `bash -c` (or `/bin/sh -c` fallback) inside the sandbox.
    pub command: String,
    /// Optional working directory inside the workspace (default: ".").
    #[serde(default)]
    pub cwd: Option<String>,
    /// Execution timeout in seconds (default: 60, max: 600).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Allow outbound network access when supported by sandbox policy (default: false).
    #[serde(default)]
    pub allow_network: Option<bool>,
}

/// 串行沙箱 Shell 执行工具（`shell_exec`）。
///
/// 设计意图：不直接调用 `std::process::Command`，而是全部委托给 `ctx.sandbox.exec`，
/// 从而确保在任意部署环境中自动继承工作区隔离与 OS 沙箱边界。
#[derive(Debug, Clone, Copy, Default)]
pub struct ShellExecTool;

/// 返回当前平台优先使用的 Shell 路径（Unix 优先 `/bin/bash`，缺失时回退 `/bin/sh`）。
pub fn preferred_shell() -> &'static str {
    if Path::new("/bin/bash").is_file() {
        "/bin/bash"
    } else {
        "/bin/sh"
    }
}

#[async_trait]
impl TypedTool for ShellExecTool {
    type Args = ShellExecArgs;

    fn name(&self) -> &'static str {
        "shell_exec"
    }

    fn description(&self) -> &'static str {
        "Execute a shell command inside the workspace sandbox with timeout and output capture. Prefer list_dir, glob, grep, read_file, edit_file, and multi_edit for file inspection and editing."
    }

    fn concurrency(&self) -> ConcurrencySafety {
        ConcurrencySafety::MutatingSerial
    }

    fn capability(&self) -> CapabilityKind {
        CapabilityKind::ProcessExec
    }

    fn max_timeout(&self) -> Option<Duration> {
        // 允许单次命令最高运行至 MAX_TIMEOUT_SECS（600s），避免被运行时默认 120s 管线看门狗提前掐断
        Some(Duration::from_secs(
            MAX_TIMEOUT_SECS + PIPELINE_TIMEOUT_GRACE_SECS,
        ))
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
        // 使用 PathAccess::Write 强制 cwd 必须位于工作区根内（绝不允许切到 spill_dir 等工作区外只读根目录）
        let safe_cwd = ctx
            .sandbox
            .validate_path(Path::new(cwd_input), PathAccess::Write)
            .map_err(|err| map_sandbox_err(&err))?;

        let secs = args
            .timeout_secs
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS);
        let timeout = Duration::from_secs(secs);

        let forwarder = Arc::new(ShellProgressForwarder::new(
            ctx.progress.clone(),
            PROGRESS_EMIT_INTERVAL,
        ));
        let on_chunk: Arc<dyn Fn(bool, &str) + Send + Sync> = {
            let forwarder = Arc::clone(&forwarder);
            Arc::new(move |is_stderr, chunk| forwarder.push_chunk(is_stderr, chunk))
        };
        // 尾沿刷新看门狗：使用 RAII AbortOnDrop 守护，即使外层 Future 被取消 drop 也必定终止任务并释放通道
        let _flusher = AbortOnDrop({
            let forwarder = Arc::clone(&forwarder);
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(PROGRESS_EMIT_INTERVAL);
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    forwarder.flush_if_due();
                }
            })
        });

        let output = ctx
            .sandbox
            .exec_streaming(
                CommandSpec {
                    program: preferred_shell().to_owned(),
                    args: vec!["-c".to_owned(), args.command],
                    cwd: safe_cwd,
                    env: BTreeMap::new(),
                    timeout,
                    allow_network: args.allow_network.unwrap_or(false),
                },
                ctx.cancel,
                on_chunk,
            )
            .await
            .map_err(|err| map_sandbox_err(&err))?;

        if output.timed_out {
            // 超时后保留已捕获的部分 stdout/stderr 反馈给模型，帮助定位卡死点
            return Ok(ToolOutput::error(format_timeout_output(
                timeout,
                &output.stdout,
                &output.stderr,
            )));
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

fn format_timeout_output(timeout: Duration, stdout: &str, stderr: &str) -> String {
    let mut out = format!("command timed out after {}s\n", timeout.as_secs());
    if !stdout.is_empty() {
        let _ = writeln!(out, "--- stdout (partial) ---\n{}", stdout.trim_end());
    }
    if !stderr.is_empty() {
        let _ = writeln!(out, "--- stderr (partial) ---\n{}", stderr.trim_end());
    }
    out.trim_end().to_owned()
}

fn format_command_output(exit_code: Option<i32>, stdout: &str, stderr: &str) -> String {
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

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Debug, Default)]
struct ShellProgressState {
    stdout_buf: String,
    stderr_buf: String,
    pending_line: Option<String>,
    last_emit: Option<Instant>,
}

/// 将 `shell_exec` 实时流式输出按行清洗并节流转发到 [`ProgressSender`]。
struct ShellProgressForwarder {
    progress: ProgressSender,
    interval: Duration,
    state: Mutex<ShellProgressState>,
}

impl ShellProgressForwarder {
    fn new(progress: ProgressSender, interval: Duration) -> Self {
        Self {
            progress,
            interval,
            state: Mutex::new(ShellProgressState::default()),
        }
    }

    fn push_chunk(&self, is_stderr: bool, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        let now = Instant::now();
        let to_emit = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            let latest = {
                let buf = if is_stderr {
                    &mut st.stderr_buf
                } else {
                    &mut st.stdout_buf
                };
                extract_latest_progress_line(buf, chunk)
            };
            if let Some(line) = latest {
                st.pending_line = Some(line);
            }
            let due = st
                .last_emit
                .is_none_or(|prev| now.saturating_duration_since(prev) >= self.interval);
            if due {
                let msg = st.pending_line.take();
                if msg.is_some() {
                    st.last_emit = Some(now);
                }
                msg
            } else {
                None
            }
        };
        if let Some(line) = to_emit {
            self.progress.emit(line);
        }
    }
    fn flush_if_due(&self) {
        let now = Instant::now();
        let to_emit = {
            let Ok(mut st) = self.state.lock() else {
                return;
            };
            let due = st
                .last_emit
                .is_none_or(|prev| now.saturating_duration_since(prev) >= self.interval);
            if due {
                let msg = st.pending_line.take();
                if msg.is_some() {
                    st.last_emit = Some(now);
                }
                msg
            } else {
                None
            }
        };
        if let Some(line) = to_emit {
            self.progress.emit(line);
        }
    }
}

fn extract_latest_progress_line(buf: &mut String, chunk: &str) -> Option<String> {
    buf.push_str(chunk);
    let mut latest = None;

    // 逆向扫描最后一个完整换行，O(N) 一次 drain 避免高频小行下的 O(N²) memmove
    if let Some(last_nl) = buf.rfind('\n') {
        latest = buf[..last_nl].rsplit('\n').find_map(sanitize_progress_line);
        buf.drain(..=last_nl);
    }

    // 无论本块是否包含 `\n`，继续检查尾部未换行的 `\r` 覆盖型进度条（如 cargo/curl）
    if let Some(cr_pos) = buf.rfind('\r') {
        if let Some(cleaned) = sanitize_progress_line(&buf[..cr_pos]) {
            latest = Some(cleaned);
        }
        buf.drain(..=cr_pos);
    }

    if buf.len() > MAX_PARTIAL_BUF_BYTES {
        let mut cut = buf.len().saturating_sub(MAX_PARTIAL_BUF_BYTES);
        while cut < buf.len() && !buf.is_char_boundary(cut) {
            cut += 1;
        }
        buf.drain(..cut);
    }

    latest
}

fn sanitize_progress_line(raw: &str) -> Option<String> {
    // 先剥离 ANSI 转义序列再选取最后一个非空 `\r` 覆写片段，防止 `\r\x1b[K` 丢弃前段正文
    raw.rsplit('\r').find_map(strip_ansi_progress_segment)
}

fn strip_ansi_progress_segment(segment: &str) -> Option<String> {
    let ellipsis_bytes = '…'.len_utf8();
    let mut cleaned = String::with_capacity(segment.len().min(MAX_PROGRESS_LINE_BYTES));
    let mut chars = segment.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    let _ = chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    let _ = chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.peek() == Some(&'\\')) {
                            if c == '\x1b' {
                                let _ = chars.next();
                            }
                            break;
                        }
                    }
                }
                Some('(' | ')' | '*' | '+') => {
                    let _ = chars.next();
                    let _ = chars.next();
                }
                Some('0'..='~') => {
                    let _ = chars.next();
                }
                _ => {}
            }
            continue;
        }
        if ch.is_control()
            || matches!(
                ch,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{202A}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
        {
            if ch == '\t' {
                cleaned.push(' ');
            }
            continue;
        }
        if cleaned.len() + ch.len_utf8() + ellipsis_bytes > MAX_PROGRESS_LINE_BYTES {
            cleaned.push('…');
            break;
        }
        cleaned.push(ch);
    }
    let trimmed = cleaned.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::*;

    #[test]
    fn progress_forwarder_extracts_lines_handles_cr_ansi_and_throttles() {
        let (tx, mut rx) = mpsc::channel(16);
        let forwarder =
            ShellProgressForwarder::new(ProgressSender::new(tx), Duration::from_millis(20));

        // 首条完整行立即可见
        forwarder.push_chunk(false, "step 1\nstep 2\n");
        assert_eq!(rx.try_recv().ok().as_deref(), Some("step 2"));

        // 节流窗口内连续刷屏不会泛洪通道，但会保留最新待发项
        for i in 0..50 {
            forwarder.push_chunk(false, &format!("flood {i}\n"));
        }
        assert!(rx.try_recv().is_err());

        // 尾沿刷新在窗口到期后补发最新滞留行
        std::thread::sleep(Duration::from_millis(25));
        forwarder.flush_if_due();
        assert_eq!(rx.try_recv().ok().as_deref(), Some("flood 49"));

        // 同块内 `\n` 后紧跟的 `\r` 进度条优先展示更新进度
        let mut buf = String::new();
        assert_eq!(
            extract_latest_progress_line(&mut buf, "Starting...\nDownloading 45%\r"),
            Some("Downloading 45%".to_owned())
        );

        // `\r\x1b[K` 与非 CSI ESC 序列（如 `\x1b(B`）清洗准确且长度严格不超上限
        assert_eq!(
            sanitize_progress_line("10%\r50%\r\x1b[32m100% done\x1b[0m\r\x1b[K"),
            Some("100% done".to_owned())
        );
        assert_eq!(
            sanitize_progress_line("\x1b(B\x1b[mDone"),
            Some("Done".to_owned())
        );
        let long = "a".repeat(500);
        let truncated = sanitize_progress_line(&long).unwrap();
        assert!(truncated.len() <= MAX_PROGRESS_LINE_BYTES);
        assert!(truncated.ends_with('…'));
    }
}
