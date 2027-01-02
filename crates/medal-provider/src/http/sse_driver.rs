use std::collections::VecDeque;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures::{Stream, StreamExt, stream};
use medal_core::{BoxStream, ModelStreamEvent, ProviderError};

use super::{DEFAULT_SSE_IDLE_TIMEOUT, map_reqwest_error};
use crate::sse::{DEFAULT_MAX_SSE_BUFFER_BYTES, SseDecoder};

/// 驱动任意 SSE 字节流，按事件调用 `parse_fn` 产出一一对应的 [`ModelStreamEvent`] 流。
#[allow(dead_code)]
pub(crate) fn drive_sse_stream<S, F>(
    response: reqwest::Response,
    state: S,
    parse_fn: F,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError> + Send + 'static,
{
    drive_sse_stream_with_options(response, state, DEFAULT_SSE_IDLE_TIMEOUT, parse_fn, |_st| {
        Vec::new()
    })
}

/// 同 [`drive_sse_stream`]，支持自定义空闲超时与正常 EOF 收尾回调（如兼容网关省略 `[DONE]`）。
///
/// 设计意图：
/// - 使用自研有界、BOM 安全、EOF Flush 的 [`SseDecoder`]；
/// - 仅在收到实质 SSE 数据事件时重置空闲截止时间，防止纯 `: keepalive` 注释流无限续命挂死；
/// - 若在尚未产出任何实质内容增量前即发生传输断连或无 `Done` 早断流，映射为可重试的
///   [`ProviderError::Transient`]，允许上层安全无重放地自动重试。
pub(crate) fn drive_sse_stream_with_options<S, F, E>(
    response: reqwest::Response,
    state: S,
    idle_timeout: Duration,
    mut parse_fn: F,
    on_eof: E,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError> + Send + 'static,
    E: FnOnce(&mut S) -> Vec<ModelStreamEvent> + Send + 'static,
{
    drive_sse_stream_with_options_into(
        response,
        state,
        idle_timeout,
        move |st, evt, data, out| {
            let evts = parse_fn(st, evt, data)?;
            out.extend(evts);
            Ok(())
        },
        on_eof,
    )
}

/// 零中间 `Vec<ModelStreamEvent>` 分配的 SSE 流驱动入口：直接将解析出的事件追加到复用输出缓冲。
pub(crate) fn drive_sse_stream_with_options_into<S, F, E>(
    response: reqwest::Response,
    state: S,
    idle_timeout: Duration,
    parse_fn: F,
    on_eof: E,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str, &mut Vec<ModelStreamEvent>) -> Result<(), ProviderError>
        + Send
        + 'static,
    E: FnOnce(&mut S) -> Vec<ModelStreamEvent> + Send + 'static,
{
    let raw_bytes = response
        .bytes_stream()
        .map(|res| res.map_err(map_reqwest_error));
    drive_sse_bytes_stream_into(raw_bytes, state, idle_timeout, parse_fn, on_eof)
}

fn format_timeout_duration(dur: Duration) -> String {
    if dur.as_secs() > 0 {
        format!("{}s", dur.as_secs())
    } else {
        format!("{}ms", dur.as_millis().max(1))
    }
}

fn is_content_event(evt: &ModelStreamEvent) -> bool {
    matches!(
        evt,
        ModelStreamEvent::TextDelta(_)
            | ModelStreamEvent::ThinkingDelta(_)
            | ModelStreamEvent::ThinkingSignature(_)
            | ModelStreamEvent::RedactedThinking
            | ModelStreamEvent::ToolCallStart { .. }
            | ModelStreamEvent::ToolCallArgsDelta { .. }
            | ModelStreamEvent::ToolCallEnd { .. }
    )
}

struct SseDriverState<S, F, E> {
    bytes: Pin<Box<dyn Stream<Item = Result<Bytes, ProviderError>> + Send + 'static>>,
    decoder: SseDecoder,
    idle_timeout: Duration,
    data_deadline: tokio::time::Instant,
    parser_state: S,
    parse_fn: F,
    on_eof: Option<E>,
    parse_buf: Vec<ModelStreamEvent>,
    queue: VecDeque<Result<ModelStreamEvent, ProviderError>>,
    emitted_any_content: bool,
    saw_done: bool,
    done: bool,
}

impl<S, F, E> SseDriverState<S, F, E>
where
    F: FnMut(&mut S, &str, &str, &mut Vec<ModelStreamEvent>) -> Result<(), ProviderError>,
    E: FnOnce(&mut S) -> Vec<ModelStreamEvent>,
{
    fn record_events(&mut self, events: impl IntoIterator<Item = ModelStreamEvent>) {
        for ev in events {
            if is_content_event(&ev) {
                self.emitted_any_content = true;
            }
            if matches!(ev, ModelStreamEvent::Done { .. }) {
                self.saw_done = true;
            }
            self.queue.push_back(Ok(ev));
        }
    }

    fn feed_chunk(&mut self, chunk: &[u8]) {
        let mut saw_event = false;
        let Self {
            decoder,
            parser_state,
            parse_fn,
            parse_buf,
            queue,
            emitted_any_content,
            saw_done,
            done,
            ..
        } = self;

        let res = decoder.feed_events(chunk, |event, data| {
            saw_event = true;
            parse_buf.clear();
            parse_fn(parser_state, event, data, parse_buf)?;
            for ev in parse_buf.drain(..) {
                if is_content_event(&ev) {
                    *emitted_any_content = true;
                }
                if matches!(ev, ModelStreamEvent::Done { .. }) {
                    *saw_done = true;
                }
                queue.push_back(Ok(ev));
            }
            Ok(())
        });

        if saw_event {
            // 仅在收到实质 SSE 数据事件的分片上重置空闲截止时间（每分片一次时钟读取）
            self.data_deadline = tokio::time::Instant::now() + self.idle_timeout;
        }
        if let Err(err) = res {
            *done = true;
            queue.push_back(Err(err));
        }
    }

    fn finish_eof(&mut self) {
        self.done = true;
        let mut had_error = false;
        {
            let Self {
                decoder,
                parser_state,
                parse_fn,
                parse_buf,
                queue,
                emitted_any_content,
                saw_done,
                ..
            } = self;
            if let Err(err) = decoder.finish_events(|event, data| {
                parse_buf.clear();
                parse_fn(parser_state, event, data, parse_buf)?;
                for ev in parse_buf.drain(..) {
                    if is_content_event(&ev) {
                        *emitted_any_content = true;
                    }
                    if matches!(ev, ModelStreamEvent::Done { .. }) {
                        *saw_done = true;
                    }
                    queue.push_back(Ok(ev));
                }
                Ok(())
            }) {
                had_error = true;
                queue.push_back(Err(err));
            }
        }

        if !had_error && let Some(cb) = self.on_eof.take() {
            let eof_events = cb(&mut self.parser_state);
            self.record_events(eof_events);
        }

        if !had_error && !self.saw_done {
            if self.emitted_any_content {
                self.queue.push_back(Err(ProviderError::StreamInterrupted {
                    message: "SSE stream ended prematurely before Done".to_owned(),
                }));
            } else {
                self.queue.push_back(Err(ProviderError::Transient {
                    status: None,
                    message: "SSE stream disconnected before receiving any content".to_owned(),
                }));
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn drive_sse_bytes_stream<St, S, F, E>(
    byte_stream: St,
    state: S,
    idle_timeout: Duration,
    mut parse_fn: F,
    on_eof: E,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    St: Stream<Item = Result<Bytes, ProviderError>> + Send + 'static,
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError> + Send + 'static,
    E: FnOnce(&mut S) -> Vec<ModelStreamEvent> + Send + 'static,
{
    drive_sse_bytes_stream_into(
        byte_stream,
        state,
        idle_timeout,
        move |st, evt, data, out| {
            let evts = parse_fn(st, evt, data)?;
            out.extend(evts);
            Ok(())
        },
        on_eof,
    )
}

pub(crate) fn drive_sse_bytes_stream_into<St, S, F, E>(
    byte_stream: St,
    state: S,
    idle_timeout: Duration,
    parse_fn: F,
    on_eof: E,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    St: Stream<Item = Result<Bytes, ProviderError>> + Send + 'static,
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str, &mut Vec<ModelStreamEvent>) -> Result<(), ProviderError>
        + Send
        + 'static,
    E: FnOnce(&mut S) -> Vec<ModelStreamEvent> + Send + 'static,
{
    let driver = SseDriverState {
        bytes: Box::pin(byte_stream),
        decoder: SseDecoder::new(DEFAULT_MAX_SSE_BUFFER_BYTES),
        idle_timeout,
        data_deadline: tokio::time::Instant::now() + idle_timeout,
        parser_state: state,
        parse_fn,
        on_eof: Some(on_eof),
        parse_buf: Vec::with_capacity(4),
        queue: VecDeque::with_capacity(16),
        emitted_any_content: false,
        saw_done: false,
        done: false,
    };

    Box::pin(stream::unfold(driver, move |mut drv| async move {
        loop {
            if let Some(item) = drv.queue.pop_front() {
                return Some((item, drv));
            }
            if drv.done {
                return None;
            }

            match tokio::time::timeout_at(drv.data_deadline, drv.bytes.next()).await {
                Err(_) => {
                    drv.done = true;
                    drv.queue.push_back(Err(ProviderError::Transient {
                        status: None,
                        message: format!(
                            "SSE stream idle timeout after {} without data",
                            format_timeout_duration(drv.idle_timeout)
                        ),
                    }));
                }
                Ok(Some(Ok(chunk))) => drv.feed_chunk(&chunk),
                Ok(Some(Err(transport_err))) => {
                    drv.done = true;
                    let mapped = match transport_err {
                        // 在尚未产出任何实质内容增量前发生的传输/解码中断可安全自动重试为 Transient；
                        // 确定性 `StreamCorrupted` 绝不降级为可重试错误。
                        ProviderError::StreamInterrupted { message }
                            if !drv.emitted_any_content =>
                        {
                            ProviderError::Transient {
                                status: None,
                                message,
                            }
                        }
                        other => other,
                    };
                    drv.queue.push_back(Err(mapped));
                }
                Ok(None) => {
                    drv.finish_eof();
                    if drv.queue.is_empty() {
                        return None;
                    }
                }
            }
        }
    }))
}
