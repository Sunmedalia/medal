//! 有界、UTF-8 BOM 安全且支持 EOF Flush 的纯 Rust SSE（Server-Sent Events）流式解码器。
//!
//! # 设计动机
//! 替代已移除的上游 `eventsource-stream` 依赖，消除其已知安全与正确性缺陷：
//! - **UTF-8 BOM 安全**：流起始处的 `0xEF 0xBB 0xBF` 即使跨 TCP 分片拆分也会被无 panic 剥离；
//! - **非法 UTF-8 容错**：按原始字节缓冲至行边界后再以 `from_utf8_lossy` 解码，不破坏跨块合法多字节
//!   UTF-8，同时遇到非法字节序列时以 U+FFFD 替换而绝不死锁；
//! - **严格内存上界**：单帧/行缓冲总字节数受 `max_buffer_bytes` 限制，超限时返回确定性
//!   [`ProviderError::StreamCorrupted`]，杜绝恶意或损坏网关导致的 OOM；
//! - **EOF 自动 Flush**：连接在未发送尾部 `\n\n` 时正常关闭，仍会冲刷已完整接收的末尾事件；
//! - **区分保活注释帧与实质数据帧**：将 `: keepalive` 等注释行作为 [`SseFrame::Comment`] 独立上抛，
//!   使上层驱动仅在收到实质 [`SseFrame::Event`] 时重置空闲计时器，防止无限注释流绕过超时。

use std::borrow::Cow;

use medal_core::ProviderError;

/// 默认单个 SSE 事件/行缓冲上限（16 MiB），足以承载大型工具参数与加密推理块同时防止 OOM。
pub(crate) const DEFAULT_MAX_SSE_BUFFER_BYTES: usize = 16 * 1024 * 1024;
/// 可复用内部缓冲在遭遇超大单帧后的回缩阈值，防止常驻内存膨胀。
const REUSABLE_BUF_SHRINK_THRESHOLD: usize = 64 * 1024;

const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];

/// 解码后的一条实质 SSE 数据事件（至少包含一行 `data:` 字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SseEvent {
    /// 可选 `event:` 字段名（未指定时为空字符串 `""`）。
    pub(crate) event: String,
    /// 多行 `data:` 按 `\n` 拼接后的载荷内容。
    pub(crate) data: String,
    /// 最近一次有效的 `id:` 字段值。
    pub(crate) id: Option<String>,
}

/// SSE 解码器产出的帧类型：明确区分实质数据事件与保活注释行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SseFrame {
    /// 包含实际 `data:` 字段的 SSE 事件。
    Event(SseEvent),
    /// 以 `:` 开头的注释行（常用于网关/代理保活，如 `: OPENROUTER PROCESSING`）。
    Comment(String),
}

enum SseFrameRef<'a> {
    Event {
        event: &'a str,
        data: &'a str,
        id: Option<&'a str>,
    },
    Comment(&'a str),
}

/// 增量有界 SSE 字节流解码器（零 `unsafe`、无 panic）。
#[derive(Debug)]
pub(crate) struct SseDecoder {
    max_buffer_bytes: usize,
    bom_buf: [u8; 3],
    bom_len: usize,
    bom_checked: bool,
    pending_cr: bool,
    line_buf: Vec<u8>,
    event_type: String,
    data_buf: String,
    has_data: bool,
    last_event_id: Option<String>,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SSE_BUFFER_BYTES)
    }
}

impl SseDecoder {
    /// 构造指定最大缓冲字节上限的 SSE 解码器。
    pub(crate) fn new(max_buffer_bytes: usize) -> Self {
        Self {
            max_buffer_bytes: max_buffer_bytes.max(1),
            bom_buf: [0; 3],
            bom_len: 0,
            bom_checked: false,
            pending_cr: false,
            line_buf: Vec::new(),
            event_type: String::new(),
            data_buf: String::new(),
            has_data: false,
            last_event_id: None,
        }
    }

    /// 喂入一段原始网络字节分片，产出本分片内完成的全部 [`SseFrame`]。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn feed(&mut self, chunk: &[u8]) -> Result<Vec<SseFrame>, ProviderError> {
        let mut frames = Vec::new();
        self.feed_frames(chunk, |frame| {
            match frame {
                SseFrameRef::Event { event, data, id } => frames.push(SseFrame::Event(SseEvent {
                    event: event.to_owned(),
                    data: data.to_owned(),
                    id: id.map(str::to_owned),
                })),
                SseFrameRef::Comment(comment) => frames.push(SseFrame::Comment(comment.to_owned())),
            }
            Ok(())
        })?;
        Ok(frames)
    }

    /// 在底层字节流正常 EOF 时调用：冲刷未以换行结尾的末行及未跟空行的末尾事件。
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn finish(&mut self) -> Result<Vec<SseFrame>, ProviderError> {
        let mut frames = Vec::new();
        self.finish_frames(|frame| {
            match frame {
                SseFrameRef::Event { event, data, id } => frames.push(SseFrame::Event(SseEvent {
                    event: event.to_owned(),
                    data: data.to_owned(),
                    id: id.map(str::to_owned),
                })),
                SseFrameRef::Comment(comment) => frames.push(SseFrame::Comment(comment.to_owned())),
            }
            Ok(())
        })?;
        Ok(frames)
    }

    /// 零中间帧分配地消费本分片内完成的全部实质 SSE 事件（注释保活帧直接忽略且不分配）。
    pub(crate) fn feed_events<F>(
        &mut self,
        chunk: &[u8],
        mut on_event: F,
    ) -> Result<(), ProviderError>
    where
        F: FnMut(&str, &str) -> Result<(), ProviderError>,
    {
        self.feed_frames(chunk, |frame| match frame {
            SseFrameRef::Event { event, data, .. } => on_event(event, data),
            SseFrameRef::Comment(_) => Ok(()),
        })
    }

    /// 在正常 EOF 时零中间帧分配地冲刷末行及末尾未发事件。
    pub(crate) fn finish_events<F>(&mut self, mut on_event: F) -> Result<(), ProviderError>
    where
        F: FnMut(&str, &str) -> Result<(), ProviderError>,
    {
        self.finish_frames(|frame| match frame {
            SseFrameRef::Event { event, data, .. } => on_event(event, data),
            SseFrameRef::Comment(_) => Ok(()),
        })
    }

    fn feed_frames<F>(&mut self, chunk: &[u8], mut on_frame: F) -> Result<(), ProviderError>
    where
        F: FnMut(SseFrameRef<'_>) -> Result<(), ProviderError>,
    {
        let mut idx = 0;

        if !self.bom_checked {
            while idx < chunk.len() && !self.bom_checked {
                let byte = chunk[idx];
                if byte == UTF8_BOM[self.bom_len] {
                    self.bom_buf[self.bom_len] = byte;
                    self.bom_len += 1;
                    idx += 1;
                    if self.bom_len == UTF8_BOM.len() {
                        // 完整匹配 UTF-8 BOM：安全丢弃，绝不切片字符串。
                        self.bom_len = 0;
                        self.bom_checked = true;
                    }
                } else {
                    self.bom_checked = true;
                    if self.bom_len > 0 {
                        let prefix = self.bom_buf;
                        let prefix_len = self.bom_len;
                        self.bom_len = 0;
                        self.feed_body_bytes(&prefix[..prefix_len], &mut on_frame)?;
                    }
                }
            }
        }

        if idx < chunk.len() {
            self.feed_body_bytes(&chunk[idx..], &mut on_frame)?;
        }

        Ok(())
    }

    fn finish_frames<F>(&mut self, mut on_frame: F) -> Result<(), ProviderError>
    where
        F: FnMut(SseFrameRef<'_>) -> Result<(), ProviderError>,
    {
        if !self.bom_checked && self.bom_len > 0 {
            self.bom_checked = true;
            let prefix = self.bom_buf;
            let prefix_len = self.bom_len;
            self.bom_len = 0;
            self.feed_body_bytes(&prefix[..prefix_len], &mut on_frame)?;
        }

        self.pending_cr = false;

        if !self.line_buf.is_empty() {
            self.process_buffered_line(&mut on_frame)?;
        }

        self.dispatch_pending_event(&mut on_frame)
    }

    fn feed_body_bytes<F>(&mut self, bytes: &[u8], on_frame: &mut F) -> Result<(), ProviderError>
    where
        F: FnMut(SseFrameRef<'_>) -> Result<(), ProviderError>,
    {
        let mut pos = 0;
        if self.pending_cr {
            self.pending_cr = false;
            if bytes.first() == Some(&b'\n') {
                pos = 1;
            }
        }

        while pos < bytes.len() {
            let remaining = &bytes[pos..];
            if let Some(rel_end) = remaining.iter().position(|&b| b == b'\n' || b == b'\r') {
                let line_part = &remaining[..rel_end];
                if self.line_buf.is_empty() {
                    // 零拷贝快路径：完整行直接落在当前网络分片内，跳过 `line_buf` 拷贝与分配
                    if line_part.is_empty() {
                        self.dispatch_pending_event(on_frame)?;
                    } else {
                        self.ensure_capacity_for(line_part.len())?;
                        self.process_raw_line_slice(line_part, on_frame)?;
                    }
                } else {
                    self.push_line_bytes(line_part)?;
                    self.process_buffered_line(on_frame)?;
                }

                let delim = remaining[rel_end];
                pos += rel_end + 1;
                if delim == b'\r' {
                    if bytes.get(pos) == Some(&b'\n') {
                        pos += 1;
                    } else if pos == bytes.len() {
                        // CR 恰好落在分片末尾，若下一分片以 LF 开头则合并为单个 CRLF。
                        self.pending_cr = true;
                    }
                }
            } else {
                self.push_line_bytes(remaining)?;
                break;
            }
        }

        Ok(())
    }

    fn current_buffered_bytes(&self) -> usize {
        self.line_buf
            .len()
            .saturating_add(self.event_type.len())
            .saturating_add(self.data_buf.len())
            .saturating_add(self.last_event_id.as_ref().map_or(0, String::len))
    }

    fn ensure_capacity_for(&self, additional: usize) -> Result<(), ProviderError> {
        if self.current_buffered_bytes().saturating_add(additional) > self.max_buffer_bytes {
            return Err(ProviderError::StreamCorrupted {
                message: format!(
                    "SSE buffer exceeded maximum size of {} bytes",
                    self.max_buffer_bytes
                ),
            });
        }
        Ok(())
    }

    fn push_line_bytes(&mut self, slice: &[u8]) -> Result<(), ProviderError> {
        if slice.is_empty() {
            return Ok(());
        }
        self.ensure_capacity_for(slice.len())?;
        self.line_buf.extend_from_slice(slice);
        Ok(())
    }

    fn process_buffered_line<F>(&mut self, on_frame: &mut F) -> Result<(), ProviderError>
    where
        F: FnMut(SseFrameRef<'_>) -> Result<(), ProviderError>,
    {
        if self.line_buf.is_empty() {
            return self.dispatch_pending_event(on_frame);
        }

        // 临时移出后复用原堆容量（避免每行 free+malloc），遇超大单行后释放回缩
        let mut raw_line = std::mem::take(&mut self.line_buf);
        let res = self.process_raw_line_slice(&raw_line, on_frame);
        raw_line.clear();
        if raw_line.capacity() <= REUSABLE_BUF_SHRINK_THRESHOLD {
            self.line_buf = raw_line;
        }
        res
    }

    fn process_raw_line_slice<F>(
        &mut self,
        raw_line: &[u8],
        on_frame: &mut F,
    ) -> Result<(), ProviderError>
    where
        F: FnMut(SseFrameRef<'_>) -> Result<(), ProviderError>,
    {
        let decoded = match std::str::from_utf8(raw_line) {
            Ok(valid) => Cow::Borrowed(valid),
            Err(_) => String::from_utf8_lossy(raw_line),
        };
        let line = decoded.as_ref();

        if let Some(rest) = line.strip_prefix(':') {
            let comment = rest.strip_prefix(' ').unwrap_or(rest);
            return on_frame(SseFrameRef::Comment(comment));
        }

        let (field, value) = match line.split_once(':') {
            Some((name, val)) => (name, val.strip_prefix(' ').unwrap_or(val)),
            None => (line, ""),
        };

        match field {
            "event" => {
                let next_total = self
                    .current_buffered_bytes()
                    .saturating_sub(self.event_type.len())
                    .saturating_add(value.len());
                if next_total > self.max_buffer_bytes {
                    return Err(ProviderError::StreamCorrupted {
                        message: format!(
                            "SSE buffer exceeded maximum size of {} bytes",
                            self.max_buffer_bytes
                        ),
                    });
                }
                self.event_type.clear();
                self.event_type.push_str(value);
            }
            "data" => {
                let extra = value.len().saturating_add(usize::from(self.has_data));
                self.ensure_capacity_for(extra)?;
                if self.has_data {
                    self.data_buf.push('\n');
                }
                self.data_buf.push_str(value);
                self.has_data = true;
            }
            "id" if !value.contains('\0') => {
                let prev_len = self.last_event_id.as_ref().map_or(0, String::len);
                let next_total = self
                    .current_buffered_bytes()
                    .saturating_sub(prev_len)
                    .saturating_add(value.len());
                if next_total > self.max_buffer_bytes {
                    return Err(ProviderError::StreamCorrupted {
                        message: format!(
                            "SSE buffer exceeded maximum size of {} bytes",
                            self.max_buffer_bytes
                        ),
                    });
                }
                match &mut self.last_event_id {
                    Some(slot) => {
                        slot.clear();
                        slot.push_str(value);
                    }
                    None => self.last_event_id = Some(value.to_owned()),
                }
            }
            _ => {}
        }

        Ok(())
    }

    fn dispatch_pending_event<F>(&mut self, on_frame: &mut F) -> Result<(), ProviderError>
    where
        F: FnMut(SseFrameRef<'_>) -> Result<(), ProviderError>,
    {
        let had_data = std::mem::replace(&mut self.has_data, false);
        if !had_data {
            self.event_type.clear();
            self.data_buf.clear();
            return Ok(());
        }
        let res = on_frame(SseFrameRef::Event {
            event: &self.event_type,
            data: &self.data_buf,
            id: self.last_event_id.as_deref(),
        });
        self.event_type.clear();
        self.data_buf.clear();
        if self.data_buf.capacity() > REUSABLE_BUF_SHRINK_THRESHOLD {
            self.data_buf = String::new();
        }
        res
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_utf8_bom_safely_even_across_single_byte_chunks() {
        let mut decoder = SseDecoder::default();
        let mut payload = Vec::new();
        payload.extend_from_slice(&UTF8_BOM);
        payload.extend_from_slice(b"event: message_start\ndata: {\"ok\":true}\n\n");

        let mut frames = Vec::new();
        for b in payload {
            frames.extend(decoder.feed(&[b]).unwrap());
        }
        frames.extend(decoder.finish().unwrap());

        assert_eq!(
            frames,
            vec![SseFrame::Event(SseEvent {
                event: "message_start".to_owned(),
                data: r#"{"ok":true}"#.to_owned(),
                id: None,
            })]
        );
    }

    #[test]
    fn recovers_tolerantly_from_invalid_utf8_without_stalling() {
        let mut decoder = SseDecoder::default();
        let mut chunk = Vec::new();
        chunk.extend_from_slice(b"data: hello ");
        chunk.extend_from_slice(&[0xFF, 0xFE]);
        chunk.extend_from_slice(b" world\n\ndata: next\n\n");

        let frames = decoder.feed(&chunk).unwrap();
        assert_eq!(frames.len(), 2);
        match &frames[0] {
            SseFrame::Event(evt) => {
                assert!(evt.data.starts_with("hello "));
                assert!(evt.data.ends_with(" world"));
                assert!(evt.data.contains('\u{FFFD}'));
            }
            SseFrame::Comment(_) => panic!("expected data event"),
        }
        assert_eq!(
            frames[1],
            SseFrame::Event(SseEvent {
                event: String::new(),
                data: "next".to_owned(),
                id: None,
            })
        );
    }

    #[test]
    fn flushes_pending_event_at_eof_without_trailing_blank_line() {
        let mut decoder = SseDecoder::default();
        // 情况 1：完全没有尾部换行
        assert_eq!(
            decoder
                .feed(b"event: message_stop\ndata: {\"type\":\"message_stop\"}")
                .unwrap(),
            []
        );
        let flushed = decoder.finish().unwrap();
        assert_eq!(
            flushed,
            vec![SseFrame::Event(SseEvent {
                event: "message_stop".to_owned(),
                data: r#"{"type":"message_stop"}"#.to_owned(),
                id: None,
            })]
        );

        // 情况 2：仅有单个 \n 而缺少空行 \n\n
        let mut decoder2 = SseDecoder::default();
        assert_eq!(decoder2.feed(b"data: [DONE]\n").unwrap(), []);
        let flushed2 = decoder2.finish().unwrap();
        assert_eq!(
            flushed2,
            vec![SseFrame::Event(SseEvent {
                event: String::new(),
                data: "[DONE]".to_owned(),
                id: None,
            })]
        );
    }

    #[test]
    fn enforces_max_buffer_bound_and_returns_stream_corrupted() {
        let mut decoder = SseDecoder::new(64);
        let oversized = format!("data: {}\n\n", "x".repeat(128));
        let err = decoder.feed(oversized.as_bytes()).unwrap_err();
        assert!(matches!(
            err,
            ProviderError::StreamCorrupted { ref message } if message.contains("maximum size")
        ));

        // 多行累加超限同样拦截
        let mut decoder2 = SseDecoder::new(32);
        decoder2.feed(b"data: 12345678901234567890\n").unwrap();
        let err2 = decoder2
            .feed(b"data: 12345678901234567890\n\n")
            .unwrap_err();
        assert!(matches!(err2, ProviderError::StreamCorrupted { .. }));
    }

    #[test]
    fn distinguishes_comments_from_events_and_handles_split_crlf() {
        let mut decoder = SseDecoder::default();
        let mut frames = Vec::new();
        frames.extend(decoder.feed(b": keepalive\r").unwrap());
        frames.extend(decoder.feed(b"\ndata: line1\r").unwrap());
        frames.extend(decoder.feed(b"\ndata: line2\r\n\r\n").unwrap());

        assert_eq!(
            frames,
            vec![
                SseFrame::Comment("keepalive".to_owned()),
                SseFrame::Event(SseEvent {
                    event: String::new(),
                    data: "line1\nline2".to_owned(),
                    id: None,
                }),
            ]
        );
    }

    #[test]
    fn handles_partial_bom_prefix_that_turns_out_not_to_be_bom() {
        // 起始字节 0xEF 后紧跟非 0xBB 字节，不得丢失该字节
        let mut decoder = SseDecoder::default();
        let mut frames = Vec::new();
        frames.extend(decoder.feed(&[0xEF]).unwrap());
        frames.extend(decoder.feed(b"data: ok\n\n").unwrap());
        // 第一行是 "\u{FFFD}data: ok"（不是合法 data 字段），后续真实事件仍可解析
        frames.extend(decoder.feed(b"data: real\n\n").unwrap());
        assert_eq!(
            frames,
            vec![SseFrame::Event(SseEvent {
                event: String::new(),
                data: "real".to_owned(),
                id: None,
            })]
        );
    }

    #[tokio::test]
    #[ignore = "micro-benchmark for SSE stream pipeline and request body encoding"]
    #[allow(clippy::too_many_lines)]
    async fn bench_sse_pipeline_and_request_encoding() {
        use std::fmt::Write as _;
        use std::time::{Duration, Instant};

        use bytes::Bytes;
        use futures::{StreamExt, stream};
        use medal_core::{CacheTtl, ModelRequest, ReasoningEffort, ThinkingConfig};
        use medal_protocol::{
            CapabilityKind, ConcurrencySafety, ContentBlock, Message, ToolCallId, ToolSpec,
        };
        use serde_json::json;

        let median_ms = |mut samples: Vec<f64>| -> f64 {
            samples.sort_by(f64::total_cmp);
            samples[samples.len() / 2]
        };

        // 1. SSE streams: 10,000 events each fed in 512-byte chunks
        let mut ant_raw = String::with_capacity(1_200_000);
        ant_raw.push_str("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"usage\":{\"input_tokens\":5000,\"output_tokens\":1}}}\n\n");
        ant_raw.push_str("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n");
        for i in 0..10_000 {
            let _ = writeln!(
                ant_raw,
                "event: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"token_{i} \"}}}}\n"
            );
        }
        ant_raw.push_str(
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        );
        ant_raw.push_str("event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":10000}}\n\n");
        ant_raw.push_str("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
        let ant_chunks: Vec<Bytes> = ant_raw
            .as_bytes()
            .chunks(512)
            .map(Bytes::copy_from_slice)
            .collect();

        let mut oai_raw = String::with_capacity(2_200_000);
        for i in 0..10_000 {
            let _ = writeln!(
                oai_raw,
                "data: {{\"id\":\"chatcmpl-bench\",\"object\":\"chat.completion.chunk\",\"created\":1730000000,\"model\":\"gpt-4o\",\"system_fingerprint\":\"fp_123456\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"token_{i} \"}},\"logprobs\":null,\"finish_reason\":null}}]}}\n"
            );
        }
        oai_raw.push_str("data: {\"id\":\"chatcmpl-bench\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5000,\"completion_tokens\":10000,\"prompt_tokens_details\":{\"cached_tokens\":4000}}}\n\ndata: [DONE]\n\n");
        let oai_chunks: Vec<Bytes> = oai_raw
            .as_bytes()
            .chunks(512)
            .map(Bytes::copy_from_slice)
            .collect();

        let mut resp_raw = String::with_capacity(2_000_000);
        resp_raw.push_str("event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\"}}\n\n");
        for i in 0..10_000 {
            let _ = writeln!(
                resp_raw,
                "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"sequence_number\":{i},\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"delta\":\"token_{i} \",\"logprobs\":[]}}\n"
            );
        }
        resp_raw.push_str("event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"status\":\"completed\",\"content\":[]}}\n\n");
        resp_raw.push_str("event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":5000,\"output_tokens\":10000,\"input_tokens_details\":{\"cached_tokens\":4000}}}}\n\n");
        let resp_chunks: Vec<Bytes> = resp_raw
            .as_bytes()
            .chunks(512)
            .map(Bytes::copy_from_slice)
            .collect();

        let mut ant_sse_ms = Vec::new();
        let mut oai_sse_ms = Vec::new();
        let mut resp_sse_ms = Vec::new();

        for _ in 0..9 {
            let t = Instant::now();
            let mut s = crate::http::drive_sse_bytes_stream_into(
                stream::iter(ant_chunks.clone().into_iter().map(Ok)),
                crate::anthropic::AnthropicSseParser::default(),
                Duration::from_secs(60),
                crate::anthropic::AnthropicSseParser::feed_into,
                crate::anthropic::AnthropicSseParser::finish_on_eof,
            );
            let mut count = 0usize;
            while let Some(ev) = s.next().await {
                assert!(ev.is_ok());
                count += 1;
            }
            assert!(count > 10_000);
            ant_sse_ms.push(t.elapsed().as_secs_f64() * 1000.0);

            let t = Instant::now();
            let mut s = crate::http::drive_sse_bytes_stream_into(
                stream::iter(oai_chunks.clone().into_iter().map(Ok)),
                crate::openai::OpenAiSseParser::default(),
                Duration::from_secs(60),
                |parser, _evt, data, out| parser.feed_into(data, out),
                crate::openai::OpenAiSseParser::finish_on_eof,
            );
            let mut count = 0usize;
            while let Some(ev) = s.next().await {
                assert!(ev.is_ok());
                count += 1;
            }
            assert!(count > 10_000);
            oai_sse_ms.push(t.elapsed().as_secs_f64() * 1000.0);

            let t = Instant::now();
            let mut s = crate::http::drive_sse_bytes_stream_into(
                stream::iter(resp_chunks.clone().into_iter().map(Ok)),
                crate::openai_responses::OpenAiResponsesSseParser::default(),
                Duration::from_secs(60),
                crate::openai_responses::OpenAiResponsesSseParser::feed_into,
                crate::openai_responses::OpenAiResponsesSseParser::finish_on_eof,
            );
            let mut count = 0usize;
            while let Some(ev) = s.next().await {
                assert!(ev.is_ok());
                count += 1;
            }
            assert!(count > 10_000);
            resp_sse_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        // 2. Request encoding: 200-message session + 20 tool specs (~500 KiB JSON), 100 iterations
        let mut messages = Vec::with_capacity(200);
        for i in 0..50 {
            messages.push(Message::user_text(format!(
                "User turn {i}: inspect and optimize module crates/pkg_{i}/src/lib.rs with full details. {}",
                "context_padding ".repeat(20)
            )));
            let cid = ToolCallId::new(format!("call_{i:04}")).unwrap();
            messages.push(Message::assistant(vec![
                ContentBlock::Thinking {
                    text: "analyzing module structure and hot paths ".repeat(12),
                    signature: Some("sig_encrypted_blob_0123456789abcdef".repeat(4)),
                    redacted: false,
                },
                ContentBlock::text(format!("Reading target file for step {i}.")),
                ContentBlock::ToolUse {
                    id: cid.clone(),
                    name: "read_file".to_owned(),
                    input: json!({
                        "path": format!("crates/pkg_{i}/src/lib.rs"),
                        "start_line": 1,
                        "max_lines": 250
                    }),
                },
            ]));
            messages.push(Message::tool_results(vec![ContentBlock::tool_result_text(
                cid,
                "pub fn sample_line(x: usize) -> usize { x + 1 }\n".repeat(120),
                false,
            )]));
            messages.push(Message::assistant(vec![ContentBlock::text(
                "Summary of findings and proposed edits for this file. ".repeat(10),
            )]));
        }
        let tools: Vec<ToolSpec> = (0..20)
            .map(|i| ToolSpec {
                name: format!("tool_{i:02}"),
                description: format!("Detailed tool description for tool_{i:02} with usage instructions and constraints."),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Workspace relative path" },
                        "pattern": { "type": "string", "description": "Regex or glob pattern" },
                        "max_results": { "type": "integer", "minimum": 1, "maximum": 2000 },
                        "flags": { "type": "array", "items": { "type": "string" } }
                    },
                    "required": ["path"]
                }),
                capability: CapabilityKind::FsRead,
                concurrency: ConcurrencySafety::ReadOnlyParallel,
            })
            .collect();
        let req = ModelRequest {
            model: "claude-sonnet-5-6".to_owned(),
            system_prompt: "You are a helpful coding assistant.\n".repeat(100),
            messages,
            tools,
            max_tokens: 16_384,
            temperature: Some(0.2),
            thinking: ThinkingConfig::adaptive(ReasoningEffort::High),
            enable_prompt_cache: true,
            cache_ttl: CacheTtl::Extended,
            cache_key: Some("session-bench-key".to_owned()),
        };

        let ant_cfg = crate::anthropic::AnthropicConfig::new("sk-ant-bench");
        let oai_cfg = crate::openai::OpenAiConfig::deepseek("sk-ds-bench");
        let resp_cfg = crate::openai_responses::OpenAiResponsesConfig::new("sk-oai-bench");

        let mut ant_enc_ms = Vec::new();
        let mut oai_enc_ms = Vec::new();
        let mut resp_enc_ms = Vec::new();

        for _ in 0..7 {
            let t = Instant::now();
            let mut total = 0usize;
            for _ in 0..100 {
                let bytes = crate::anthropic::encode_request_body(&req, &ant_cfg).unwrap();
                total += bytes.len();
            }
            std::hint::black_box(total);
            ant_enc_ms.push(t.elapsed().as_secs_f64() * 1000.0);

            let t = Instant::now();
            let mut total = 0usize;
            for _ in 0..100 {
                let bytes = crate::openai::encode_request_body(&req, &oai_cfg).unwrap();
                total += bytes.len();
            }
            std::hint::black_box(total);
            oai_enc_ms.push(t.elapsed().as_secs_f64() * 1000.0);

            let t = Instant::now();
            let mut total = 0usize;
            for _ in 0..100 {
                let bytes = crate::openai_responses::encode_request_body(&req, &resp_cfg).unwrap();
                total += bytes.len();
            }
            std::hint::black_box(total);
            resp_enc_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        }

        println!(
            "BENCH_PROVIDER sse_ant_10k_ms={:.3} sse_oai_10k_ms={:.3} sse_resp_10k_ms={:.3} enc_ant_100x_ms={:.3} enc_oai_100x_ms={:.3} enc_resp_100x_ms={:.3}",
            median_ms(ant_sse_ms),
            median_ms(oai_sse_ms),
            median_ms(resp_sse_ms),
            median_ms(ant_enc_ms),
            median_ms(oai_enc_ms),
            median_ms(resp_enc_ms),
        );
    }

    #[test]
    fn typed_sse_parsers_handle_escaped_strings_and_non_standard_json_types() {
        // Escaped strings & non-object/non-string field values must not crash or lose data
        let mut ant = crate::anthropic::AnthropicSseParser::default();
        let evs = ant
            .feed(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"line1\n\"quoted\""}}"#,
            )
            .unwrap();
        assert_eq!(evs.len(), 1);
        // Non-object delta ignored gracefully
        assert_eq!(
            ant.feed(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":["unexpected"]}"#
            )
            .unwrap(),
            [] as [medal_core::ModelStreamEvent; 0]
        );

        let mut oai = crate::openai::OpenAiSseParser::default();
        let evs = oai
            .feed(r#"{"choices":[{"index":0,"delta":{"content":"hi\n\"there\"","tool_calls":null}}]}"#)
            .unwrap();
        assert_eq!(evs.len(), 1);
        // Non-array tool_calls tolerated like Value::as_array()
        let evs = oai
            .feed(r#"{"choices":[{"index":0,"delta":{"content":"ok","tool_calls":{"unexpected":true}}}]}"#)
            .unwrap();
        assert_eq!(evs.len(), 1);
        // Numeric error code handled like string code
        let err = oai
            .feed(r#"{"error":{"message":"rate limit","code":429,"type":"rate_limit_error"}}"#)
            .unwrap_err();
        assert!(matches!(err, ProviderError::RateLimited { .. }));

        let mut resp = crate::openai_responses::OpenAiResponsesSseParser::default();
        let evs = resp
            .feed(
                "response.output_text.delta",
                r#"{"type":"response.output_text.delta","delta":"hello\nworld"}"#,
            )
            .unwrap();
        assert_eq!(evs.len(), 1);
        // Non-string delta ignored gracefully
        assert_eq!(
            resp.feed(
                "response.output_text.delta",
                r#"{"type":"response.output_text.delta","delta":{"nested":true}}"#
            )
            .unwrap(),
            [] as [medal_core::ModelStreamEvent; 0]
        );
        // Non-array summary & content tolerated like Value::as_array()
        assert_eq!(
            resp.feed(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","status":"completed","summary":"plain-text-quirk"}}"#
            )
            .unwrap(),
            [] as [medal_core::ModelStreamEvent; 0]
        );
        assert_eq!(
            resp.feed(
                "response.output_item.done",
                r#"{"type":"response.output_item.done","output_index":1,"item":{"type":"message","status":"completed","content":"plain-text-quirk"}}"#
            )
            .unwrap(),
            [] as [medal_core::ModelStreamEvent; 0]
        );
    }
}
