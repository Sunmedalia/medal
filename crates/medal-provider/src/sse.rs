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

use medal_core::ProviderError;

/// 默认单个 SSE 事件/行缓冲上限（16 MiB），足以承载大型工具参数与加密推理块同时防止 OOM。
pub(crate) const DEFAULT_MAX_SSE_BUFFER_BYTES: usize = 16 * 1024 * 1024;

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
    pub(crate) fn feed(&mut self, chunk: &[u8]) -> Result<Vec<SseFrame>, ProviderError> {
        let mut frames = Vec::new();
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
                        self.feed_body_bytes(&prefix[..prefix_len], &mut frames)?;
                    }
                }
            }
        }

        if idx < chunk.len() {
            self.feed_body_bytes(&chunk[idx..], &mut frames)?;
        }

        Ok(frames)
    }

    /// 在底层字节流正常 EOF 时调用：冲刷未以换行结尾的末行及未跟空行的末尾事件。
    pub(crate) fn finish(&mut self) -> Result<Vec<SseFrame>, ProviderError> {
        let mut frames = Vec::new();

        if !self.bom_checked && self.bom_len > 0 {
            self.bom_checked = true;
            let prefix = self.bom_buf;
            let prefix_len = self.bom_len;
            self.bom_len = 0;
            self.feed_body_bytes(&prefix[..prefix_len], &mut frames)?;
        }

        self.pending_cr = false;

        if !self.line_buf.is_empty() {
            self.process_completed_line(&mut frames)?;
        }

        if let Some(evt) = self.dispatch_pending_event() {
            frames.push(SseFrame::Event(evt));
        }

        Ok(frames)
    }

    fn feed_body_bytes(
        &mut self,
        bytes: &[u8],
        frames: &mut Vec<SseFrame>,
    ) -> Result<(), ProviderError> {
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
                self.push_line_bytes(line_part)?;
                self.process_completed_line(frames)?;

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

    fn process_completed_line(&mut self, frames: &mut Vec<SseFrame>) -> Result<(), ProviderError> {
        if self.line_buf.is_empty() {
            if let Some(evt) = self.dispatch_pending_event() {
                frames.push(SseFrame::Event(evt));
            }
            return Ok(());
        }

        let raw_line = std::mem::take(&mut self.line_buf);
        let decoded = String::from_utf8_lossy(&raw_line);
        let line = decoded.as_ref();

        if let Some(rest) = line.strip_prefix(':') {
            let comment = rest.strip_prefix(' ').unwrap_or(rest).to_owned();
            frames.push(SseFrame::Comment(comment));
            return Ok(());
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
                self.last_event_id = Some(value.to_owned());
            }
            _ => {}
        }

        Ok(())
    }

    fn dispatch_pending_event(&mut self) -> Option<SseEvent> {
        let event = std::mem::take(&mut self.event_type);
        let data = std::mem::take(&mut self.data_buf);
        let had_data = std::mem::replace(&mut self.has_data, false);
        if !had_data {
            return None;
        }
        Some(SseEvent {
            event,
            data,
            id: self.last_event_id.clone(),
        })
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
        assert!(
            decoder
                .feed(b"event: message_stop\ndata: {\"type\":\"message_stop\"}")
                .unwrap()
                .is_empty()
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
        assert!(decoder2.feed(b"data: [DONE]\n").unwrap().is_empty());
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
}
