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

pub(super) struct PipeReaderHandle {
    pub(super) task: JoinHandle<String>,
    buffer: Arc<Mutex<PipeBuffer>>,
}

impl PipeReaderHandle {
    pub(super) fn abort(&self) {
        self.task.abort();
    }

    pub(super) fn snapshot(&self) -> String {
        self.buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .render_snapshot()
    }

    pub(super) fn abort_and_snapshot(self) -> String {
        self.task.abort();
        self.snapshot()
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
pub(super) fn emit_utf8_stream_chunk(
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

pub(super) async fn collect_reader_bounded(mut reader: PipeReaderHandle, wait: Duration) -> String {
    // 进程组已清理后管道写端应迅速关闭；若超时仍未关闭，保留已缓冲的部分输出而非丢弃返回空串
    if let Ok(res) = tokio::time::timeout(wait, &mut reader.task).await {
        res.unwrap_or_else(|_| reader.snapshot())
    } else {
        reader.abort_and_snapshot()
    }
}
