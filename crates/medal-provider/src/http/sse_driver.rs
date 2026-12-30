use std::collections::VecDeque;
use std::pin::Pin;
use std::time::Duration;

use bytes::Bytes;
use futures::{Stream, StreamExt, stream};
use medal_core::{BoxStream, ModelStreamEvent, ProviderError};

use super::{DEFAULT_SSE_IDLE_TIMEOUT, map_reqwest_error};
use crate::sse::{DEFAULT_MAX_SSE_BUFFER_BYTES, SseDecoder, SseFrame};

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
    parse_fn: F,
    on_eof: E,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError> + Send + 'static,
    E: FnOnce(&mut S) -> Vec<ModelStreamEvent> + Send + 'static,
{
    let raw_bytes = response
        .bytes_stream()
        .map(|res| res.map_err(map_reqwest_error));
    drive_sse_bytes_stream(raw_bytes, state, idle_timeout, parse_fn, on_eof)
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
    queue: VecDeque<Result<ModelStreamEvent, ProviderError>>,
    emitted_any_content: bool,
    saw_done: bool,
    done: bool,
}

impl<S, F, E> SseDriverState<S, F, E>
where
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError>,
{
    fn record_events(&mut self, events: Vec<ModelStreamEvent>) {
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

    fn process_frames(&mut self, frames: Vec<SseFrame>) -> bool {
        for frame in frames {
            match frame {
                // 注释保活帧不重置实质数据截止时间，防止远端无限发 `: ping` 导致永久挂起。
                SseFrame::Comment(_) => {}
                SseFrame::Event(evt) => {
                    self.data_deadline = tokio::time::Instant::now() + self.idle_timeout;
                    match (self.parse_fn)(&mut self.parser_state, &evt.event, &evt.data) {
                        Ok(events) => self.record_events(events),
                        Err(err) => {
                            self.done = true;
                            self.queue.push_back(Err(err));
                            return false;
                        }
                    }
                }
            }
        }
        true
    }
}

pub(crate) fn drive_sse_bytes_stream<St, S, F, E>(
    byte_stream: St,
    state: S,
    idle_timeout: Duration,
    parse_fn: F,
    on_eof: E,
) -> BoxStream<'static, Result<ModelStreamEvent, ProviderError>>
where
    St: Stream<Item = Result<Bytes, ProviderError>> + Send + 'static,
    S: Send + 'static,
    F: FnMut(&mut S, &str, &str) -> Result<Vec<ModelStreamEvent>, ProviderError> + Send + 'static,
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
        queue: VecDeque::new(),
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
                Ok(Some(Ok(chunk))) => match drv.decoder.feed(&chunk) {
                    Ok(frames) => {
                        let _ = drv.process_frames(frames);
                    }
                    Err(err) => {
                        drv.done = true;
                        drv.queue.push_back(Err(err));
                    }
                },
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
                    drv.done = true;
                    let mut had_error = false;
                    match drv.decoder.finish() {
                        Ok(frames) => {
                            if !drv.process_frames(frames) {
                                had_error = true;
                            }
                        }
                        Err(err) => {
                            had_error = true;
                            drv.queue.push_back(Err(err));
                        }
                    }

                    if !had_error && let Some(cb) = drv.on_eof.take() {
                        let eof_events = cb(&mut drv.parser_state);
                        drv.record_events(eof_events);
                    }

                    if !had_error && !drv.saw_done {
                        if drv.emitted_any_content {
                            drv.queue.push_back(Err(ProviderError::StreamInterrupted {
                                message: "SSE stream ended prematurely before Done".to_owned(),
                            }));
                        } else {
                            drv.queue.push_back(Err(ProviderError::Transient {
                                status: None,
                                message: "SSE stream disconnected before receiving any content"
                                    .to_owned(),
                            }));
                        }
                    }

                    if drv.queue.is_empty() {
                        return None;
                    }
                }
            }
        }
    }))
}
