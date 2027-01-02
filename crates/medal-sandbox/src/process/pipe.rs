//! 子进程管道有界首尾缓冲、流式增量 UTF-8 解码与限时排空回收。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::task::JoinHandle;

use super::OutputChunkCallback;

// 每条管道分别限制原始字节数，超过上限仍持续排空，避免子进程阻塞。
pub(super) const PIPE_LIMIT: usize = 1024 * 1024;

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
        let head_len = if self.dropped > 0 {
            trimmed_utf8_suffix_len(&self.head)
        } else {
            self.head.len()
        };
        let tail_skip = if self.dropped > 0 {
            self.tail
                .iter()
                .take_while(|&&b| (b & 0xC0) == 0x80)
                .count()
        } else {
            0
        };
        let tail_len = self.tail.len().saturating_sub(tail_skip);
        let notice = (self.dropped > 0)
            .then(|| format!("\n[pipe truncated: {} bytes omitted]\n", self.dropped));
        let notice_len = notice.as_ref().map_or(0, String::len);

        let mut out = Vec::with_capacity(head_len + notice_len + tail_len);
        out.extend_from_slice(&self.head[..head_len]);
        if let Some(ref msg) = notice {
            out.extend_from_slice(msg.as_bytes());
        }
        append_deque_from(&mut out, &self.tail, tail_skip);
        bytes_to_string_lossy_owned(out)
    }

    fn take_snapshot(&mut self) -> String {
        let mut head = std::mem::take(&mut self.head);
        let tail = std::mem::take(&mut self.tail);
        let dropped = std::mem::replace(&mut self.dropped, 0);

        if dropped == 0 && tail.is_empty() {
            return bytes_to_string_lossy_owned(head);
        }

        let tail_skip = if dropped > 0 {
            trim_incomplete_utf8_suffix(&mut head);
            tail.iter().take_while(|&&b| (b & 0xC0) == 0x80).count()
        } else {
            0
        };
        let tail_len = tail.len().saturating_sub(tail_skip);
        let notice =
            (dropped > 0).then(|| format!("\n[pipe truncated: {dropped} bytes omitted]\n"));
        let notice_len = notice.as_ref().map_or(0, String::len);
        head.reserve(notice_len + tail_len);
        if let Some(ref msg) = notice {
            head.extend_from_slice(msg.as_bytes());
        }
        append_deque_from(&mut head, &tail, tail_skip);
        bytes_to_string_lossy_owned(head)
    }
}

fn append_deque_from(out: &mut Vec<u8>, deque: &VecDeque<u8>, skip: usize) {
    let (a, b) = deque.as_slices();
    if skip < a.len() {
        out.extend_from_slice(&a[skip..]);
        out.extend_from_slice(b);
    } else {
        let b_skip = (skip - a.len()).min(b.len());
        out.extend_from_slice(&b[b_skip..]);
    }
}

fn bytes_to_string_lossy_owned(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(valid) => valid,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    }
}

enum PipeBufferState {
    Live(PipeBuffer),
    Finalized(String),
}

impl PipeBufferState {
    fn render_snapshot(&self) -> String {
        match self {
            Self::Live(buf) => buf.render_snapshot(),
            Self::Finalized(out) => out.clone(),
        }
    }

    fn take_or_snapshot(&mut self) -> String {
        match self {
            Self::Live(buf) => buf.render_snapshot(),
            Self::Finalized(out) => std::mem::take(out),
        }
    }
}

pub(super) struct PipeReaderHandle {
    pub(super) task: JoinHandle<()>,
    buffer: Arc<Mutex<PipeBufferState>>,
}

impl PipeReaderHandle {
    pub(super) fn abort(&self) {
        self.task.abort();
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn snapshot(&self) -> String {
        self.buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .render_snapshot()
    }

    /// 消费已由读任务就地定稿的输出（零拷贝）；若任务未完成/已 panic 则回退渲染当前缓冲内容。
    pub(super) fn take_finalized(&mut self) -> String {
        self.buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_or_snapshot()
    }

    pub(super) fn abort_and_snapshot(self) -> String {
        self.task.abort();
        self.buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_or_snapshot()
    }

    #[cfg(test)]
    pub(super) async fn join(mut self) -> String {
        let _ = (&mut self.task).await;
        self.take_finalized()
    }
}

pub(super) fn spawn_pipe_reader<R>(
    maybe_pipe: Option<R>,
    is_stderr: bool,
    on_chunk: Option<OutputChunkCallback>,
) -> PipeReaderHandle
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let buffer = Arc::new(Mutex::new(PipeBufferState::Live(PipeBuffer::new())));
    let buf_clone = Arc::clone(&buffer);
    let task = tokio::spawn(async move {
        let Some(mut pipe) = maybe_pipe else {
            return;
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
            if let PipeBufferState::Live(buf) = &mut *guard {
                buf.push(&chunk[..n]);
            }
        }
        if let Some(cb) = &on_chunk
            && !pending_utf8.is_empty()
        {
            let flushed = String::from_utf8_lossy(&pending_utf8);
            cb(is_stderr, &flushed);
        }
        let mut guard = buf_clone
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let PipeBufferState::Live(buf) = &mut *guard {
            let finalized = buf.take_snapshot();
            *guard = PipeBufferState::Finalized(finalized);
        }
    });
    PipeReaderHandle { task, buffer }
}

const fn expected_utf8_char_len(lead: u8) -> usize {
    match lead {
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    }
}

fn drain_pending_utf8(pending: &mut Vec<u8>, is_stderr: bool, cb: &dyn Fn(bool, &str)) {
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
                    break;
                }
            }
        }
    }
    if offset > 0 {
        pending.drain(..offset);
    }
}

/// 将新读取字节增量解码并回调，缓存末尾不完整的 UTF-8 多字节尾缀避免跨块乱码。
pub(super) fn emit_utf8_stream_chunk(
    pending: &mut Vec<u8>,
    mut incoming: &[u8],
    is_stderr: bool,
    cb: &dyn Fn(bool, &str),
) {
    // 若上一分片留有 1..=3 字节不完整 UTF-8 前缀，仅补齐当前多字节字符后走零拷贝快路径
    while !pending.is_empty() && !incoming.is_empty() {
        let need = expected_utf8_char_len(pending[0])
            .saturating_sub(pending.len())
            .max(1)
            .min(incoming.len());
        pending.extend_from_slice(&incoming[..need]);
        incoming = &incoming[need..];
        drain_pending_utf8(pending, is_stderr, cb);
    }
    if incoming.is_empty() {
        return;
    }

    // 零拷贝快路径：直接在栈切片上校验 UTF-8 并回调，仅把末尾 1..=3 字节残片存入 `pending`
    let mut offset = 0;
    while offset < incoming.len() {
        match std::str::from_utf8(&incoming[offset..]) {
            Ok(valid) => {
                if !valid.is_empty() {
                    cb(is_stderr, valid);
                }
                return;
            }
            Err(err) => {
                let valid_len = err.valid_up_to();
                if valid_len > 0
                    && let Ok(valid) = std::str::from_utf8(&incoming[offset..offset + valid_len])
                {
                    cb(is_stderr, valid);
                }
                offset += valid_len;
                if let Some(bad_len) = err.error_len() {
                    cb(is_stderr, "\u{FFFD}");
                    offset += bad_len;
                } else {
                    pending.extend_from_slice(&incoming[offset..]);
                    return;
                }
            }
        }
    }
}

fn trimmed_utf8_suffix_len(buf: &[u8]) -> usize {
    if buf.is_empty() {
        return 0;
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
        return start;
    }
    buf.len()
}

/// 裁掉 `buf` 末尾不完整的 UTF-8 多字节序列前缀，避免截断拼接处引入 `\u{FFFD}`。
fn trim_incomplete_utf8_suffix(buf: &mut Vec<u8>) {
    let trimmed = trimmed_utf8_suffix_len(buf);
    buf.truncate(trimmed);
}

pub(super) async fn collect_reader_bounded(mut reader: PipeReaderHandle, wait: Duration) -> String {
    // 进程组已清理后管道写端应迅速关闭；若超时仍未关闭，保留已缓冲的部分输出而非丢弃返回空串
    if tokio::time::timeout(wait, &mut reader.task).await.is_ok() {
        reader.take_finalized()
    } else {
        reader.abort_and_snapshot()
    }
}

#[cfg(test)]
mod perf_tests {
    use std::time::Instant;

    use super::*;

    #[test]
    fn into_snapshot_matches_render_snapshot_and_utf8_streaming_handles_invalid_and_split() {
        // 1. Both below and above PIPE_LIMIT, render_snapshot and into_snapshot match identically
        for repeats in [10, 60_000] {
            let sample = "alpha-中文-🚀-omega\n".repeat(repeats);
            let mut pb = PipeBuffer::new();
            for chunk in sample.as_bytes().chunks(4093) {
                pb.push(chunk);
            }
            let rendered = pb.render_snapshot();
            let consumed = pb.take_snapshot();
            assert_eq!(rendered, consumed);
        }

        // 2. Split multibyte + invalid bytes across tiny and large chunks
        let mut raw = Vec::new();
        raw.extend_from_slice("你好".as_bytes());
        raw.extend_from_slice(&[0xFF, 0xFE]);
        raw.extend_from_slice("世界".as_bytes());
        raw.extend_from_slice(&[0xE4, 0xB8]); // invalid truncated 3-byte followed by ASCII
        raw.extend_from_slice(b"ABC");
        raw.extend_from_slice("🎉".as_bytes());
        let expected = String::from_utf8_lossy(&raw).into_owned();

        for chunk_size in [1, 2, 3, 5, 13, 64] {
            let out = std::cell::RefCell::new(String::new());
            let mut pending = Vec::new();
            for piece in raw.chunks(chunk_size) {
                emit_utf8_stream_chunk(&mut pending, piece, false, &|_, s| {
                    out.borrow_mut().push_str(s);
                });
            }
            if !pending.is_empty() {
                out.borrow_mut()
                    .push_str(&String::from_utf8_lossy(&pending));
            }
            assert_eq!(out.into_inner(), expected, "chunk_size={chunk_size}");
        }
    }

    #[tokio::test]
    #[ignore = "micro-benchmark for PipeBuffer snapshot and UTF-8 chunk streaming"]
    async fn bench_pipe_buffer_and_utf8_stream() {
        let line = "Compiling medal-sandbox v0.0.9 (/Volumes/l/medal/crates/medal-sandbox) — 构建进度 OK\n";
        let mut payload = Vec::with_capacity(2 * 1024 * 1024 + 128);
        while payload.len() < 2 * 1024 * 1024 {
            payload.extend_from_slice(line.as_bytes());
        }

        let median_ms = |mut samples: Vec<f64>| -> f64 {
            samples.sort_by(f64::total_cmp);
            samples[samples.len() / 2]
        };

        let mut reader_samples = Vec::new();
        let mut snapshot_samples = Vec::new();
        let mut emit_samples = Vec::new();

        for _ in 0..7 {
            let t = Instant::now();
            let mut acc = 0usize;
            for _ in 0..50 {
                let out = spawn_pipe_reader(
                    Some(std::io::Cursor::new(payload.clone())),
                    false,
                    Some(Arc::new(|_, s| {
                        std::hint::black_box(s.len());
                    })),
                )
                .join()
                .await;
                acc = acc.wrapping_add(out.len());
            }
            std::hint::black_box(acc);
            reader_samples.push(t.elapsed().as_secs_f64() * 1000.0);

            let mut pb = PipeBuffer::new();
            for chunk in payload.chunks(8192) {
                pb.push(chunk);
            }
            let t = Instant::now();
            let mut acc = 0usize;
            for _ in 0..200 {
                let s = pb.render_snapshot();
                acc = acc.wrapping_add(s.len());
            }
            std::hint::black_box(acc);
            snapshot_samples.push(t.elapsed().as_secs_f64() * 1000.0);

            let t = Instant::now();
            let acc = std::cell::Cell::new(0usize);
            let mut pending = Vec::new();
            for _ in 0..100 {
                pending.clear();
                for chunk in payload.chunks(8192) {
                    emit_utf8_stream_chunk(&mut pending, chunk, false, &|_, s| {
                        acc.set(acc.get().wrapping_add(s.len()));
                    });
                }
            }
            std::hint::black_box(acc.get());
            emit_samples.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        println!(
            "BENCH_PIPE reader_2mb_50x_ms={:.3} snapshot_1mb_200x_ms={:.3} emit_utf8_2mb_100x_ms={:.3}",
            median_ms(reader_samples),
            median_ms(snapshot_samples),
            median_ms(emit_samples),
        );
    }
}
