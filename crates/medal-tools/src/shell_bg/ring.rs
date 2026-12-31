//! 后台 Shell 有界环形输出缓冲、条件等待循环、行过滤与轮询报告格式化。

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use medal_core::ToolError;
use regex::Regex;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub(super) const BG_STREAM_BUFFER_BYTES: usize = 256 * 1024;
/// `wait_for_pattern` 增量扫描时的前向重叠窗口，覆盖跨分块拆分的单行/多字符模式同时避免 O(N²) 整缓冲重扫。
pub(super) const PATTERN_SCAN_OVERLAP_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BgJobStatus {
    Running,
    Exited(Option<i32>),
    TimedOut,
    Stopped,
    Failed(String),
}

impl BgJobStatus {
    pub(super) const fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }

    pub(super) fn label(&self) -> String {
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
pub(super) struct StreamRing {
    /// 环形缓冲起始对应的全局单调字节偏移。
    base_offset: usize,
    /// 当前保存在缓冲中的有效字节（按 UTF-8 字符边界裁齐，严格有界于 `BG_STREAM_BUFFER_BYTES`）。
    buf: VecDeque<u8>,
    /// 消费者上次 `poll` 读取到的全局偏移。
    cursor: usize,
}

impl StreamRing {
    /// 直接将增量片段写入有界环形缓冲：若单次写入超过上限仅保留尾缀，杜绝临时大缓冲翻倍分配。
    pub(super) fn push(&mut self, text: &str) {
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
            self.buf.extend(&text.as_bytes()[keep_from..]);
            return;
        }

        let projected = self.buf.len().saturating_add(text.len());
        if projected > BG_STREAM_BUFFER_BYTES {
            let excess = projected - BG_STREAM_BUFFER_BYTES;
            let mut drop_at = excess.min(self.buf.len());
            while drop_at < self.buf.len() && !self.is_boundary(drop_at) {
                drop_at += 1;
            }
            self.buf.drain(..drop_at);
            self.base_offset = self.base_offset.saturating_add(drop_at);
        }
        self.buf.extend(text.as_bytes());
    }

    fn end_offset(&self) -> usize {
        self.base_offset.saturating_add(self.buf.len())
    }

    pub(super) fn has_unread(&self) -> bool {
        self.end_offset() > self.cursor
    }

    // 只写入合法 UTF-8。物理环尾可能位于字符内部，读出时先拼接两个字节片段再解码。
    fn is_boundary(&self, i: usize) -> bool {
        self.buf.get(i).is_none_or(|b| b & 0xc0 != 0x80)
    }

    fn copy_range(&self, start: usize, end: usize) -> String {
        let (a, b) = self.buf.as_slices();
        let mut bytes = Vec::with_capacity(end - start);
        bytes.extend_from_slice(&a[start.min(a.len())..end.min(a.len())]);
        bytes.extend_from_slice(&b[start.saturating_sub(a.len())..end.saturating_sub(a.len())]);
        String::from_utf8(bytes)
            .unwrap_or_else(|err| String::from_utf8_lossy(err.as_bytes()).into_owned())
    }

    fn suffix(&self, mut start: usize) -> String {
        while !self.is_boundary(start) {
            start += 1;
        }
        self.copy_range(start.min(self.buf.len()), self.buf.len())
    }

    fn tail_slice(&self, tail_bytes: usize) -> String {
        self.suffix(self.buf.len().saturating_sub(tail_bytes))
    }

    /// 拷贝待扫描的增量输出片段（带小幅前向重叠窗口以覆盖跨块拆分的模式），
    /// 并推进 `scan_pos`，使调用方可以在释放 `StdMutex` 后执行正则匹配，杜绝持锁 O(N²) 重扫。
    pub(super) fn extract_scan_slice(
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
            return self.tail_slice(tail);
        }
        let unread_start = self.cursor.max(self.base_offset);
        let global_start = match *scan_pos {
            Some(prev_end) => prev_end
                .saturating_sub(PATTERN_SCAN_OVERLAP_BYTES)
                .max(unread_start),
            None => unread_start,
        };
        *scan_pos = Some(end);
        self.suffix(global_start.saturating_sub(self.base_offset))
    }

    /// 读取输出：支持 `tail_bytes` 读尾缀与 `peek` 不推进游标，返回 `(text, dropped_bytes)`。
    pub(super) fn read_output(
        &mut self,
        max_bytes: usize,
        tail_bytes: Option<usize>,
        peek: bool,
    ) -> (String, usize) {
        if let Some(tail) = tail_bytes {
            let effective = tail.min(max_bytes);
            let chunk = self.tail_slice(effective);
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
        let mut take_end = (self.buf.len() - rel_start).min(max_bytes);
        while take_end > 0 && !self.is_boundary(rel_start + take_end) {
            take_end -= 1;
        }
        let chunk = self.copy_range(rel_start, rel_start + take_end);
        if !peek {
            self.cursor = effective_cursor.saturating_add(take_end);
        }
        (chunk, dropped)
    }
}

#[derive(Debug)]
pub(super) struct BgJobBuffer {
    pub(super) stdout: StreamRing,
    pub(super) stderr: StreamRing,
    pub(super) status: BgJobStatus,
    pub(super) finished_at: Option<Instant>,
}

impl BgJobBuffer {
    pub(super) fn mark_finished(&mut self, status: BgJobStatus) {
        self.status = status;
        if !self.status.is_running() && self.finished_at.is_none() {
            self.finished_at = Some(Instant::now());
        }
    }

    pub(super) fn elapsed_since(&self, started_at: Instant) -> Duration {
        self.finished_at.map_or_else(
            || started_at.elapsed(),
            |done| done.saturating_duration_since(started_at),
        )
    }
}

pub(super) struct PollRequest<'a> {
    pub(super) job_id: Option<&'a str>,
    pub(super) wait_duration: Duration,
    pub(super) max_bytes: usize,
    pub(super) tail_bytes: Option<usize>,
    pub(super) peek: bool,
    pub(super) filter: Option<Regex>,
    pub(super) wait_for_pattern: Option<Regex>,
    pub(super) wait_for_exit: bool,
}

/// 按统一截止时间等待：支持普通增量等待、`wait_for_pattern`、`wait_for_exit` 并全程响应 `cancel`。
///
/// 必须在加锁检查条件前 `enable()` 注册 waiter 以杜绝 lost-wakeup 竞态；
/// 对 `wait_for_pattern` 仅拷贝增量片段出锁后再运行正则，避免持 `StdMutex` 发生 O(N²) 重扫。
pub(super) async fn wait_for_poll_condition(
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

pub(super) fn duration_to_ms(dur: Duration) -> u64 {
    u64::try_from(dur.as_millis()).unwrap_or(u64::MAX)
}

/// 编译行过滤/等待模式：优先按正则解析，若非合法正则语法则退回字面量精确子串匹配。
pub(super) fn compile_regex_or_substring(raw: &str) -> Result<Regex, ToolError> {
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

pub(super) fn apply_line_filter(text: &str, filter: Option<&Regex>) -> String {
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

pub(super) struct PollReportData<'a> {
    pub(super) job_id: &'a str,
    pub(super) status: &'a BgJobStatus,
    pub(super) elapsed: Duration,
    pub(super) command: &'a str,
    pub(super) stdout: &'a str,
    pub(super) stdout_dropped: usize,
    pub(super) stderr: &'a str,
    pub(super) stderr_dropped: usize,
    pub(super) peek: bool,
    pub(super) tail_mode: bool,
    pub(super) filtered: bool,
    pub(super) pattern_matched: Option<bool>,
}

pub(super) fn format_poll_report(data: &PollReportData<'_>) -> String {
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
